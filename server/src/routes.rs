//! HTTP handlers and shared application state.
//!
//! The guild reads are now gated on a Discord login: every `/api/guilds/...`
//! request must carry a valid session, and the requested guild must be one the
//! signed-in user actually belongs to (and, by default, manages). That check is
//! what makes the proxy safe to expose publicly — a visitor can only read
//! servers that are genuinely theirs, not enumerate every guild the bot is in.
//!
//! Authorization data (the user's guild list) is cached per-user for the same
//! short TTL as the guild reads, so the hot path is a couple of map lookups
//! rather than a Discord round trip.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum_extra::extract::cookie::{Key, PrivateCookieJar};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cache::DataCache;
use crate::config::Config;
use crate::discord::{AppLookup, Discord};
use crate::error::AppError;
use crate::session::{Session, SESSION_COOKIE};
use crate::shortlink::ShortLinkStore;
use crate::singleflight::SingleFlight;

/// Client for the interactions dispatcher's internal /permanent API — the
/// service that owns the per-guild permanent-component slots the dashboard
/// manages. Present only when both DISPATCHER_URL and DISPATCHER_API_TOKEN
/// are configured.
pub struct DispatcherApi {
    pub base: String,
    pub token: String,
    pub http: reqwest::Client,
}

/// How long a dispatcher request keeps re-dialing an address that refuses it,
/// and the pause between dials.
///
/// The proxy reaches the dispatcher directly over the compose network, so the
/// Caddy `upstream_retry` that rides out a container restart for every public
/// request never sees this hop — and every deploy recreates the dispatcher. On
/// 2026-10-22 the old container left at 21:04:29.2 and the new one was
/// listening at 21:04:31.2; a dashboard read landing in that gap answered a
/// 502 in 12 ms and paged as an outage. The window covers a restart with room
/// to spare; a dispatcher that is really down still fails (and pages) once it
/// runs out. Only a failed *dial* is retried: nothing reached the dispatcher,
/// so even a POST can't be applied twice (the dispatcher hop's own forward
/// retry rests on the same rule).
const DISPATCHER_DIAL_WINDOW: Duration = Duration::from_secs(4);
const DISPATCHER_DIAL_DELAY: Duration = Duration::from_millis(250);
/// One dial's own deadline. A refused dial is instant on the compose network,
/// so this only bounds a black-holed one, leaving the window time to re-dial.
pub(crate) const DISPATCHER_CONNECT_TIMEOUT: Duration = Duration::from_millis(750);

const _: () = assert!(
    DISPATCHER_CONNECT_TIMEOUT.as_millis() + DISPATCHER_DIAL_DELAY.as_millis()
        < DISPATCHER_DIAL_WINDOW.as_millis(),
    "a black-holed dial must leave the window room for another attempt"
);

/// Send a request built from [`DispatcherApi::http`], re-dialing while the
/// dispatcher refuses connections (see [`DISPATCHER_DIAL_WINDOW`]). Every
/// request to the dispatcher goes through here.
pub(crate) async fn dispatcher_send(
    req: reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    send_redialing(req, DISPATCHER_DIAL_WINDOW, DISPATCHER_DIAL_DELAY).await
}

async fn send_redialing(
    mut req: reqwest::RequestBuilder,
    window: Duration,
    delay: Duration,
) -> reqwest::Result<reqwest::Response> {
    let started = std::time::Instant::now();
    let mut redials = 0u32;
    loop {
        // Only a streaming body can't be cloned, and no dispatcher call sends
        // one; such a request just gets its single attempt.
        let Some(next) = req.try_clone() else {
            return req.send().await;
        };
        match req.send().await {
            Err(e) if e.is_connect() && started.elapsed() + delay < window => {
                redials += 1;
                tokio::time::sleep(delay).await;
                req = next;
            }
            result => {
                if redials > 0 && result.is_ok() {
                    tracing::info!(
                        redials,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "dispatcher answered after refusing connections (restart)"
                    );
                }
                return result;
            }
        }
    }
}

/// A dispatcher request that failed outright, as the paging 502 it is: the
/// dispatcher is our own service. The cause is flattened without reqwest's
/// ` for url (…)` suffix, which repeated the address and hid the reason.
pub(crate) fn dispatcher_unreachable(e: reqwest::Error) -> AppError {
    AppError::BadGateway(format!(
        "couldn't reach the dispatcher: {}",
        crate::discord::describe(e)
    ))
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub discord: Arc<Discord>,
    pub cache: Arc<DataCache>,
    /// Collapses concurrent identical cache-miss fetches into one Discord call
    /// (see `singleflight`) — the guard against a cold-cache request burst, on a
    /// reload or right after login, hammering Discord's rate limit.
    pub flight: Arc<SingleFlight>,
    /// The last good answer for which servers the bot is in, served while a
    /// fresh walk runs in the background (see `bot_guilds.rs`).
    pub bot_guilds: Arc<crate::bot_guilds::BotGuilds>,
    pub dispatcher: Option<Arc<DispatcherApi>>,
    /// Short-link store (see `shortlink.rs`); None when the feature is off.
    pub shortlinks: Option<Arc<ShortLinkStore>>,
    /// Uploaded webhook avatars (see `avatar.rs`); None when the feature is off.
    pub avatars: Option<Arc<crate::avatar::AvatarStore>>,
    /// First-party product ratings (see `rating.rs`) — the evidence behind the
    /// `aggregateRating` the generated pages publish. None when the feature is
    /// off, which is the default.
    pub ratings: Option<Arc<crate::rating::RatingStore>>,
    /// Scheduled-post store (see `schedule.rs`); None when the feature is off.
    pub schedules: Option<Arc<crate::schedule::ScheduleStore>>,
    /// Live collaboration rooms for the embedded Activity (see `activity.rs`).
    /// Ephemeral + in-memory, so it's always present (cheap when unused).
    pub activity_rooms: Arc<crate::activity::ActivityRooms>,
    /// Single-use WebSocket room tickets (see `activity.rs`): minted over an
    /// authenticated POST so the room socket's URL never carries the Discord
    /// access token. Ephemeral + in-memory, like the rooms.
    pub activity_tickets: Arc<crate::activity::ActivityTickets>,
    /// Persisted Activity collaboration drafts (see `activity_draft.rs`), so a
    /// room resumes where it was left off. None when Activities are disabled.
    pub activity_drafts: Option<Arc<crate::activity_draft::ActivityDraftStore>>,
    /// Bounds the only request path that can retain tens of MiB: multipart
    /// Activity post/edit uploads. Small JSON sends never consume a permit.
    pub activity_uploads: Arc<tokio::sync::Semaphore>,
    /// Per-server message library (see `library.rs`); None when the feature is
    /// off.
    pub library: Option<Arc<crate::library::LibraryStore>>,
    /// Plan entitlement reader (see `entitlement.rs`) — resolves a user's tier
    /// from DWEEB's own Stripe mirror and answers the per-tier quota for each
    /// gate. Always present (inert when unconfigured, so the gates fall back to
    /// store defaults).
    pub entitlements: Arc<crate::entitlement::Entitlement>,
    /// DWEEB's own Stripe billing (mirror + client; see `stripe.rs`). None when
    /// Stripe isn't configured — the plan system is then inert.
    pub stripe: Option<Arc<crate::stripe::StripeState>>,
    /// Built-in AI relay runtime (see `ai.rs`): Groq client, usage ledger, and
    /// concurrency lanes. None when `GROQ_API_KEY` isn't configured — the
    /// `/api/ai` endpoints then answer 501 and the FE hides the provider.
    pub ai: Option<Arc<crate::ai::AiRuntime>>,
    /// Remote MCP endpoint state: registered OAuth clients, authorization
    /// codes, and access tokens (see `mcp/store.rs`). None when `MCP_ENABLED`
    /// is off, which is the default — `/mcp` and the OAuth endpoints then
    /// answer 501 and nothing about this deployment is internet-authorizable.
    pub mcp: Option<Arc<crate::mcp::store::McpStore>>,
    /// Which build the public shell is serving right now (see `live_build.rs`).
    /// Read only by the crash-beacon handler, and only to decide whether a
    /// chunk-load crash came from the deploy visitors are receiving or from a
    /// tab that outlived it. `None` when no reader could be built, which leaves
    /// that decision exactly where it was before this existed.
    pub live_build: Option<Arc<crate::live_build::LiveBuild>>,
    /// Master key for encrypting/decrypting cookies.
    pub key: Key,
}

// Lets `PrivateCookieJar` be extracted from handlers that hold `AppState`.
impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Self {
        state.key.clone()
    }
}

/// Query options for the cached guild reads. `?fresh=true` bypasses the cache
/// read (forcing a live Discord round-trip) while still re-warming the cache, so
/// a user's manual "Refresh" gets current data without disabling caching for
/// everyone else. Absent/empty query → `fresh` defaults to false.
#[derive(Debug, Default, Deserialize)]
pub struct ReadQuery {
    #[serde(default)]
    pub fresh: bool,
}

/// A guild the signed-in user may use, trimmed for the FE server picker.
#[derive(Serialize, Deserialize, Clone)]
pub struct UsableGuild {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    /// Whether the user holds Manage Webhooks (or Administrator/owner) here —
    /// the gate for the Send/Restore webhook picker. `#[serde(default)]` so
    /// entries cached before this field existed still decode (they default to
    /// false, and a data refresh re-resolves them).
    #[serde(default)]
    pub can_manage_webhooks: bool,
    /// Whether the user owns or holds Manage Server here — the gate for the
    /// writes only a server's managers may make, whatever `REQUIRE_MANAGE_GUILD`
    /// says about reads (see [`authorize_manager_session`]). Defaults to false
    /// for entries cached before it existed.
    #[serde(default)]
    pub can_manage: bool,
    /// Owner or Administrator, whom no channel overwrite can restrict — so
    /// the per-channel check in [`ensure_may_add_webhook_here`] is skipped
    /// for them. Defaults to false for entries cached before it existed, which
    /// only means they are asked about (once per webhook created).
    #[serde(default)]
    pub overrides_channel_overwrites: bool,
}

/// Liveness probe — no auth, no upstream calls.
pub async fn health() -> impl IntoResponse {
    axum::Json(json!({ "status": "ok" }))
}

/// Public, non-sensitive runtime feature flags. The frontend uses this instead
/// of assuming every optional server integration is enabled just because the
/// proxy itself is reachable.
pub async fn capabilities(State(st): State<AppState>) -> impl IntoResponse {
    axum::Json(json!({
        "feedback": st.config.feedback_webhook_url.is_some(),
        // Built-in AI relay (server-held Groq key). The FE surfaces the
        // no-key "DWEEB AI" provider only when this is on.
        "ai": st.ai.is_some(),
        // Uploaded webhook avatars. Off ⇒ the builder shows only the
        // paste-a-URL field rather than an upload control that would 501.
        "avatarUploads": st.avatars.is_some(),
        // First-party product ratings. Off ⇒ the post-send rating prompt never
        // arms, rather than asking for a score the server would 501 on.
        "ratings": st.ratings.is_some(),
        // Remote MCP endpoint. Nothing in the web app reads this — it is here so
        // an operator can confirm from outside whether `/mcp` is live, without
        // having to complete an OAuth flow to find out.
        "mcp": st.mcp.is_some(),
    }))
}

/// Readiness probe — unlike `/health` (bare liveness), this proves each present
/// SQLite store is open and answering, so an orchestrator or uptime monitor
/// (Gatus) can tell "process alive" apart from "a data volume is wedged /
/// the store's pool is stuck". Each probe is a trivial `SELECT 1`
/// run off the async path via `spawn_blocking` — deliberately, since the very
/// failure this catches (a jammed store `Mutex`) would otherwise block the
/// executor thread if we locked inline. Absent stores (feature off) are skipped,
/// not failed. Returns 503 with the list of unready components if any probe
/// fails, so a monitor can see *which* store is down. This is a responsiveness
/// check, not a proof that the volume is writable. No auth: it exposes only
/// up/down, never data.
pub async fn ready(State(st): State<AppState>) -> Response {
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    let mut failed: Vec<&'static str> = Vec::new();

    // Probe an optional store by cloning its `Arc` into a blocking task. Each
    // store exposes an inherent `ping()` (a `SELECT 1` on its shared
    // connection). A join error (the blocking task panicked) counts as unready.
    macro_rules! probe {
        ($opt:expr, $name:literal) => {
            if let Some(store) = $opt.clone() {
                let task = tokio::task::spawn_blocking(move || store.ping());
                let outcome = match tokio::time::timeout(PROBE_TIMEOUT, task).await {
                    Ok(joined) => joined
                        .map_err(|e| format!("probe task failed: {e}"))
                        .and_then(|r| r),
                    Err(_) => Err("probe timed out".to_string()),
                };
                if let Err(e) = outcome {
                    tracing::warn!(store = $name, error = %e, "readiness probe failed");
                    failed.push($name);
                }
            }
        };
    }

    probe!(st.shortlinks, "shortlinks");
    probe!(st.avatars, "avatars");
    probe!(st.ratings, "ratings");
    probe!(st.schedules, "schedules");
    probe!(st.activity_drafts, "activity_drafts");
    probe!(st.library, "library");
    probe!(st.mcp, "mcp");
    // The AI usage ledger lives inside `AiRuntime`, so pluck the store out.
    probe!(st.ai.as_ref().map(|ai| Arc::clone(&ai.store)), "ai_usage");

    // Stripe's mirror store lives inside `StripeState`, so it's probed directly.
    if let Some(stripe) = st.stripe.clone() {
        let task = tokio::task::spawn_blocking(move || stripe.store.ping());
        let outcome = match tokio::time::timeout(PROBE_TIMEOUT, task).await {
            Ok(joined) => joined
                .map_err(|e| format!("probe task failed: {e}"))
                .and_then(|r| r),
            Err(_) => Err("probe timed out".to_string()),
        };
        if let Err(e) = outcome {
            tracing::warn!(store = "stripe", error = %e, "readiness probe failed");
            failed.push("stripe");
        }
    }

    if failed.is_empty() {
        (StatusCode::OK, Json(json!({ "status": "ready" }))).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unready", "failed": failed })),
        )
            .into_response()
    }
}

// ── Guild reads (login + membership gated) ─────────────────────────────────

pub async fn roles(
    State(st): State<AppState>,
    Query(q): Query<ReadQuery>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    authorize_member(&st, &jar, &guild).await?;
    let value = fetch_roles(&st, &guild, q.fresh).await?;
    Ok(value_response(&value))
}

pub async fn channels(
    State(st): State<AppState>,
    Query(q): Query<ReadQuery>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    authorize_member(&st, &jar, &guild).await?;
    let value = fetch_channels(&st, &guild, q.fresh).await?;
    Ok(value_response(&value))
}

/// Channel types a thread can live under: text, announcement, forum, media —
/// the same set that can host a webhook.
const THREAD_PARENT_TYPES: [i64; 4] = [0, 5, 15, 16];
/// Thread types a webhook post can target: announcement threads and public
/// threads (forum/media posts are public threads). Private threads (12) are
/// left out: their names are only for the members added to them, and listing
/// them to everyone who manages webhooks would leak that.
const POSTABLE_THREAD_TYPES: [i64; 2] = [10, 11];
/// How many recently archived threads one listing asks Discord for.
const ARCHIVED_THREAD_PAGE: u32 = 50;
/// Channel flag `PINNED` — a forum's pinned post.
const CHANNEL_FLAG_PINNED: u64 = 1 << 1;

/// A channel's archived public threads as cached: `listed` is false when the
/// bot can't read them there (see `Discord::archived_public_threads`).
#[derive(Serialize, Deserialize, Default)]
struct ArchivedThreads {
    threads: Vec<crate::discord::Thread>,
    has_more: bool,
    listed: bool,
}

/// One row of the Send panel's thread picker.
#[derive(Serialize, Debug, PartialEq)]
struct ThreadItem {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: i64,
    archived: bool,
    locked: bool,
    pinned: bool,
}

/// `GET /api/guilds/:id/channels/:channel_id/threads` — the threads and forum
/// posts a webhook in this channel can post into, for the Send panel's thread
/// picker: the open ones (pinned first, then most recently active), followed by
/// the most recently archived ones. Manage-Webhooks gated like the rest of the
/// Send picker's reads, since it only matters to someone posting through one.
///
/// Either credential: the web app's cookie, or the embedded Activity's bearer —
/// its channel picker lists threads too, and a cookie-only route silently 401s
/// inside the Activity iframe. Each path takes its own posting gate (the same
/// one its post route applies).
pub async fn channel_threads(
    State(st): State<AppState>,
    Query(q): Query<ReadQuery>,
    jar: PrivateCookieJar,
    headers: axum::http::HeaderMap,
    Path((guild, channel_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let via_cookie = current_session(&jar).is_some();
    let session = crate::activity::resolve_identity(&st, &jar, &headers).await?;
    if via_cookie {
        authorize_webhooks_session(&st, session, &guild).await?;
    } else {
        authorize_activity_webhooks(&st, session, &guild).await?;
    }
    if !is_snowflake(&channel_id) {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "That doesn't look like a channel ID.",
        ));
    }
    let Some(kind) = channel_type_in_guild(&st, &guild, &channel_id).await? else {
        return Err(client_error(
            StatusCode::NOT_FOUND,
            "That channel isn't in this server, or DWEEB's bot can't see it.",
        ));
    };
    if !THREAD_PARENT_TYPES.contains(&kind) {
        return Ok(value_response(&json!({
            "threads": [],
            "more_archived": false,
            "archived_listed": true,
            "channel_type": kind,
        })));
    }

    let (active, archived) = tokio::join!(
        fetch_active_threads(&st, &guild, q.fresh),
        fetch_archived_threads(&st, &channel_id, q.fresh),
    );
    let active = active?;
    let active = Vec::<crate::discord::Thread>::deserialize(active.as_ref()).unwrap_or_default();
    // Archived threads are the extra, not the point: a failed read (Discord
    // busy, rate limited) still shows the open threads, and says the closed
    // ones couldn't be listed.
    let archived = archived
        .ok()
        .and_then(|v| ArchivedThreads::deserialize(v.as_ref()).ok())
        .unwrap_or_default();

    let items = channel_thread_items(&active, &archived.threads, &channel_id);
    Ok(value_response(&json!({
        "threads": items,
        "more_archived": archived.listed && archived.has_more,
        "archived_listed": archived.listed,
        "channel_type": kind,
    })))
}

/// Every active thread in the guild (Discord only lists them guild-wide),
/// cached under one key so picking several channels costs one read.
async fn fetch_active_threads(
    st: &AppState,
    guild: &str,
    fresh: bool,
) -> Result<Arc<Value>, AppError> {
    let key = format!("threads:active:{guild}");
    cached_or_fetch(st, &key, fresh, || st.discord.active_threads(guild)).await
}

async fn fetch_archived_threads(
    st: &AppState,
    channel: &str,
    fresh: bool,
) -> Result<Arc<Value>, AppError> {
    let key = format!("threads:archived:{channel}");
    cached_or_fetch(st, &key, fresh, || async {
        Ok::<_, AppError>(
            match st
                .discord
                .archived_public_threads(channel, ARCHIVED_THREAD_PAGE)
                .await?
            {
                Some(list) => ArchivedThreads {
                    threads: list.threads,
                    has_more: list.has_more,
                    listed: true,
                },
                None => ArchivedThreads::default(),
            },
        )
    })
    .await
}

/// The picker's rows for `channel`: its postable open threads — pinned first,
/// then newest activity first — followed by its archived ones in Discord's
/// order (most recently archived first). A thread in both lists (archived or
/// reopened between the two reads) appears once, as its active self.
fn channel_thread_items(
    active: &[crate::discord::Thread],
    archived: &[crate::discord::Thread],
    channel: &str,
) -> Vec<ThreadItem> {
    let belongs = |t: &&crate::discord::Thread| {
        t.parent_id.as_deref() == Some(channel) && POSTABLE_THREAD_TYPES.contains(&t.kind)
    };
    let activity = |t: &crate::discord::Thread| -> u64 {
        t.last_message_id
            .as_deref()
            .unwrap_or(&t.id)
            .parse()
            .unwrap_or(0)
    };
    let item = |t: &crate::discord::Thread, archived: bool| {
        let meta = t.thread_metadata.clone().unwrap_or_default();
        ThreadItem {
            id: t.id.clone(),
            name: t.name.clone().unwrap_or_default(),
            kind: t.kind,
            archived: archived || meta.archived,
            locked: meta.locked,
            pinned: t.flags.unwrap_or(0) & CHANNEL_FLAG_PINNED != 0,
        }
    };

    let mut open: Vec<&crate::discord::Thread> = active.iter().filter(belongs).collect();
    open.sort_by(|a, b| {
        let pinned = |t: &crate::discord::Thread| t.flags.unwrap_or(0) & CHANNEL_FLAG_PINNED != 0;
        pinned(b)
            .cmp(&pinned(a))
            .then_with(|| activity(b).cmp(&activity(a)))
    });
    let mut seen: HashSet<&str> = HashSet::new();
    let mut items = Vec::with_capacity(open.len() + archived.len());
    for t in open {
        if seen.insert(t.id.as_str()) {
            items.push(item(t, false));
        }
    }
    for t in archived.iter().filter(belongs) {
        if seen.insert(t.id.as_str()) {
            items.push(item(t, true));
        }
    }
    items
}

pub async fn emojis(
    State(st): State<AppState>,
    Query(q): Query<ReadQuery>,
    jar: PrivateCookieJar,
    headers: axum::http::HeaderMap,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    // The embedded Activity authenticates with a bearer token (its third-party
    // iframe gets no session cookie). The emoji picker pulls custom emoji from
    // every server the user shares with the bot, so this read — like `bootstrap`
    // and `list_guilds` — must accept either credential, or the Activity 401s on
    // each cross-server fetch and the picker mistakes it for an expired session.
    authorize_member_either(&st, &jar, &headers, &guild).await?;
    let value = fetch_emojis(&st, &guild, q.fresh).await?;
    Ok(value_response(&value))
}

/// Roles + channels + emojis in one response, so the builder can hydrate every
/// picker with a single request.
pub async fn bootstrap(
    State(st): State<AppState>,
    Query(q): Query<ReadQuery>,
    jar: PrivateCookieJar,
    headers: axum::http::HeaderMap,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    // The embedded Activity authenticates with a bearer token (its third-party
    // iframe gets no session cookie), so this — the one read the Activity's
    // preview needs to resolve mentions — accepts either credential.
    authorize_member_either(&st, &jar, &headers, &guild).await?;
    // The three reads are independent — on a cold cache they'd otherwise be
    // three sequential Discord round-trips. Fire them concurrently (each still
    // coalesced + cached by key, and the bot semaphore caps total in-flight
    // calls), so bootstrap costs one round-trip's latency, not three.
    let (roles, channels, emojis) = tokio::join!(
        fetch_roles(&st, &guild, q.fresh),
        fetch_channels(&st, &guild, q.fresh),
        fetch_emojis(&st, &guild, q.fresh),
    );
    let (roles, channels, emojis) = (roles?, channels?, emojis?);

    // Stitch the three cached `Arc<Value>` trees straight into the response
    // bytes. Serialising each in place avoids deep-cloning every role, channel,
    // and emoji into an intermediate Map (these arrays can run to hundreds of
    // entries) on every bootstrap — including cache hits.
    Ok(bootstrap_response(&roles, &channels, &emojis))
}

/// Assemble `{ "roles": …, "channels": …, "emojis": … }` by writing each
/// already-serialised value directly, with no intermediate clone or `Map`.
fn bootstrap_response(roles: &Value, channels: &Value, emojis: &Value) -> Response {
    let mut buf = Vec::with_capacity(4096);
    buf.extend_from_slice(b"{\"roles\":");
    let _ = serde_json::to_writer(&mut buf, roles);
    buf.extend_from_slice(b",\"channels\":");
    let _ = serde_json::to_writer(&mut buf, channels);
    buf.extend_from_slice(b",\"emojis\":");
    let _ = serde_json::to_writer(&mut buf, emojis);
    buf.push(b'}');
    ([(header::CONTENT_TYPE, "application/json")], buf).into_response()
}

/// The signed-in user's usable servers, each flagged with whether the DWEEB bot
/// is already a member — drives the FE picker + "add the bot" prompts.
pub async fn list_guilds(
    State(st): State<AppState>,
    Query(q): Query<ReadQuery>,
    jar: PrivateCookieJar,
    headers: axum::http::HeaderMap,
) -> Result<Response, AppError> {
    // The embedded Activity authenticates with a bearer token (its third-party
    // iframe gets no session cookie). A DM-launched Activity has no guild of its
    // own, so it lists the user's servers here to pick a publish destination —
    // hence this accepts either credential, like the guild reads.
    let via_cookie = current_session(&jar).is_some();
    let session = crate::activity::resolve_identity(&st, &jar, &headers).await?;
    // The user's guild list (a Discord call under the user token) and the bot's
    // guild set (a paginated call under the bot token) are independent — run
    // them concurrently so the picker's cold-cache load is one round-trip's
    // latency, not two. Each is still cached + coalesced internally.
    //
    // Web (cookie) keeps the `REQUIRE_MANAGE_GUILD` picker policy; the Activity
    // (bearer) lists the user's FULL membership, so a DM-launch destination can be
    // any server where they hold Manage Webhooks — not only ones they also manage.
    let guilds_fut = async {
        if via_cookie {
            usable_guilds(&st, &session, q.fresh).await
        } else {
            member_guilds(&st, &session, q.fresh).await
        }
    };
    let (guilds, bot) = tokio::join!(guilds_fut, bot_guild_set(&st, q.fresh));
    let guilds = guilds?;

    let items: Vec<Value> = guilds
        .iter()
        .map(|g| {
            json!({
                "id": g.id,
                "name": g.name,
                "icon": g.icon,
                "bot_present": bot.contains(&g.id),
                "can_manage_webhooks": g.can_manage_webhooks,
            })
        })
        .collect();
    Ok(value_response(&json!({ "guilds": items })))
}

// ── Permanent component slots (login + Manage Server gated) ────────────────
//
// The dashboard's "keep this message's buttons alive" feature. The slots
// themselves live in the interactions dispatcher (which enforces the expiry);
// these handlers add the user-facing authorization — a valid session and a
// guild the user manages — then relay to the dispatcher's token-gated API.

/// Discord snowflakes are 17–20 digits today; accept a small range with slack.
pub(crate) fn is_snowflake(s: &str) -> bool {
    (15..=25).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Deserialize)]
pub struct PermanentAddBody {
    pub message_id: String,
    pub channel_id: String,
}

/// `GET /api/guilds/:id/permanent` — slot usage + current permanent messages.
pub async fn permanent_list(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    authorize_member(&st, &jar, &guild).await?;
    let api = dispatcher_api(&st)?;
    let cap = st.entitlements.permanent_cap(&guild).await;
    let req = api
        .http
        .get(dispatcher_url_with_cap(
            format!("{}/permanent/{guild}", api.base),
            cap,
        ))
        .bearer_auth(&api.token);
    relay_dispatcher(req).await
}

/// `POST /api/guilds/:id/permanent` `{ message_id, channel_id }` — spend a
/// slot on a message. 409 with the current slots when the guild is full.
pub async fn permanent_add(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
    Json(body): Json<PermanentAddBody>,
) -> Result<Response, AppError> {
    let session = authorize_manager(&st, &jar, &guild).await?;
    if !is_snowflake(&body.message_id) || !is_snowflake(&body.channel_id) {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "message_id and channel_id must be Discord ids".into(),
            retry_after: None,
        });
    }
    let api = dispatcher_api(&st)?;
    let cap = st.entitlements.permanent_cap(&guild).await;
    let req = api
        .http
        .post(dispatcher_url_with_cap(
            format!("{}/permanent/{guild}", api.base),
            cap,
        ))
        .bearer_auth(&api.token)
        .json(&json!({
            "message_id": body.message_id,
            "channel_id": body.channel_id,
            // Recorded for audit; the session is the source of truth for who.
            "added_by": session.uid,
        }));
    let resp = relay_dispatcher(req).await?;
    // Now permanent: revive anything the TTL gate disabled while the message was
    // expiring (the same favour the Discord-side "Never expire" button gets, see
    // `permanent_reenable`). Off the response path and best-effort — a failure
    // only means the buttons stay greyed until the message is re-posted.
    if resp.status() == StatusCode::OK {
        spawn_revive(
            &st,
            guild.clone(),
            body.channel_id.clone(),
            body.message_id.clone(),
        );
    }
    Ok(resp)
}

/// `DELETE /api/guilds/:id/permanent/:message_id` — give the slot back.
pub async fn permanent_remove(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((guild, message_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    authorize_manager(&st, &jar, &guild).await?;
    if !is_snowflake(&message_id) {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "message_id must be a Discord id".into(),
            retry_after: None,
        });
    }
    let api = dispatcher_api(&st)?;
    let cap = st.entitlements.permanent_cap(&guild).await;
    let req = api
        .http
        .delete(dispatcher_url_with_cap(
            format!("{}/permanent/{guild}/{message_id}", api.base),
            cap,
        ))
        .bearer_auth(&api.token);
    relay_dispatcher(req).await
}

// ── Custom bots (login + Manage Server gated) ──────────────────────────────
//
// A guild may register its OWN Discord application(s) so the interactions
// dispatcher serves them too — components on messages sent by *their* bot
// then work through DWEEB's plugins. The registry (and the per-guild quota,
// default 1, plan-extensible later) lives in the dispatcher; these handlers
// add the user-facing authorization and relay, exactly like the permanent
// slots above.

#[derive(Deserialize)]
pub struct CustomAppAddBody {
    pub application_id: String,
    pub public_key: String,
    /// The app's OAuth client secret, asked for at registration so "create a
    /// webhook from this bot" is one click later. Sealed (AES-GCM under the
    /// proxy's key) before it leaves this process; the dispatcher stores only
    /// ciphertext and the browser never sees it again.
    #[serde(default)]
    pub client_secret: Option<String>,
}

/// `GET /api/guilds/:id/custom-apps` — quota usage + registered apps.
pub async fn custom_apps_list(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    authorize_member(&st, &jar, &guild).await?;
    let api = dispatcher_api(&st)?;
    let cap = st.entitlements.custom_bots_cap(&guild).await;
    let req = api
        .http
        .get(dispatcher_url_with_cap(
            format!("{}/custom-apps/{guild}", api.base),
            cap,
        ))
        .bearer_auth(&api.token);
    relay_dispatcher(req).await
}

/// `POST /api/guilds/:id/custom-apps` `{ application_id, public_key,
/// client_secret? }` — register the guild's own app. The display name is not
/// part of the request: it's resolved from Discord here, so it's the app's
/// real name. 409 with `error: quota_full | app_taken` when it can't be
/// granted.
pub async fn custom_apps_add(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
    Json(body): Json<CustomAppAddBody>,
) -> Result<Response, AppError> {
    let session = authorize_manager(&st, &jar, &guild).await?;
    let application_id = body.application_id.trim().to_string();
    let public_key = body.public_key.trim().to_lowercase();
    if !is_snowflake(&application_id) {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "application_id must be a Discord application id.".into(),
            retry_after: None,
        });
    }
    if application_id == st.config.client_id {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "That's the DWEEB app itself — it's already wired up.".into(),
            retry_after: None,
        });
    }
    // Shape check here; the dispatcher additionally validates it's a real
    // Ed25519 point and not this deployment's own key.
    if public_key.len() != 64 || !public_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "public_key must be the app's 64-character hex Public Key.".into(),
            retry_after: None,
        });
    }
    // Seal the client secret before it leaves this process. Optional at the
    // API level — without it the app still gets its interactions served, but
    // the dashboard can't offer one-click webhook creation for it.
    let client_secret = body
        .client_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let client_secret_enc = match client_secret {
        None => String::new(),
        Some(secret) => {
            if secret.len() < 16
                || secret.len() > 128
                || !secret.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(AppError::Status {
                    status: StatusCode::BAD_REQUEST,
                    message: "client_secret doesn't look like a Discord client secret.".into(),
                    retry_after: None,
                });
            }
            crate::seal::seal(&st.key, secret)
                .ok_or_else(|| AppError::Internal("couldn't seal the client secret".into()))?
        }
    };
    let api = dispatcher_api(&st)?;
    // Bind the key to the application before anything is registered. The
    // dispatcher forwards every interaction a registered key verifies as
    // genuine — and every plugin then acts on the guild, member, roles and
    // permissions the payload names. So a key that isn't the app's own is
    // not a typo to tolerate: it is a keypair whose private half someone
    // else holds, and they could sign interactions for any server. Discord
    // publishes each app's `verify_key`; only that key may be registered.
    // The public lookup covers nearly every app; the few that 404 there get
    // a second chance through the just-provided client secret, whose grant
    // only succeeds for this very app. The display name rides along.
    let mut lookup = st.discord.application_identity(&application_id).await;
    if lookup.verify_key().is_none() {
        if let Some(secret) = client_secret {
            let via_secret = st
                .discord
                .application_identity_via_secret(&application_id, secret)
                .await;
            lookup = prefer_lookup(lookup, via_secret);
        }
    }
    check_custom_app_key(&public_key, &lookup)?;
    let name = match lookup {
        AppLookup::Found(identity) => identity.name.unwrap_or_default(),
        _ => String::new(),
    };
    let cap = st.entitlements.custom_bots_cap(&guild).await;
    let req = api
        .http
        .post(dispatcher_url_with_cap(
            format!("{}/custom-apps/{guild}", api.base),
            cap,
        ))
        .bearer_auth(&api.token)
        .json(&json!({
            "application_id": application_id,
            "public_key": public_key,
            "name": name,
            "client_secret_enc": client_secret_enc,
            // Recorded for audit; the session is the source of truth for who.
            "added_by": session.uid,
        }));
    let resp = relay_dispatcher(req).await?;
    // Registered — give the app's bot the same command set the main app
    // carries (the right-click menus the dispatcher answers inline). Done
    // with the just-provided secret via a client-credentials grant, off the
    // request path and best-effort: a failure only means that server lacks
    // the menus, and re-registering retries it.
    if resp.status() == StatusCode::OK {
        if let Some(secret) = client_secret.map(str::to_string) {
            let discord = st.discord.clone();
            let app_id = application_id.clone();
            tokio::spawn(async move {
                match discord.install_commands_via_secret(&app_id, &secret).await {
                    Ok(()) => {
                        tracing::info!(application_id = %app_id, "installed command set on custom app")
                    }
                    Err(reason) => tracing::warn!(
                        application_id = %app_id,
                        %reason,
                        "couldn't install commands on custom app (best-effort, skipped)"
                    ),
                }
            });
        }
    }
    Ok(resp)
}

/// Combine the public lookup with the client-secret one: whichever produced a
/// key wins; otherwise "Discord didn't answer" beats "Discord had nothing",
/// since only the former is worth retrying.
fn prefer_lookup(public: AppLookup, via_secret: AppLookup) -> AppLookup {
    match (public, via_secret) {
        (_, second) if second.verify_key().is_some() => second,
        (first, _) if first.verify_key().is_some() => first,
        (AppLookup::Unavailable, _) | (_, AppLookup::Unavailable) => AppLookup::Unavailable,
        (first, _) => first,
    }
}

/// A custom app may only be registered under the key Discord itself signs its
/// interactions with. Pure, so the rule is pinned without a network.
fn check_custom_app_key(public_key: &str, lookup: &AppLookup) -> Result<(), AppError> {
    match lookup.verify_key() {
        Some(verify_key) if verify_key == public_key => Ok(()),
        Some(_) => Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "That Public Key doesn't belong to this application. Copy it from the \
                      app's General Information page in the Discord Developer Portal."
                .into(),
            retry_after: None,
        }),
        // Discord not answering is not the user's mistake — and not ours either.
        None if matches!(lookup, AppLookup::Unavailable) => Err(AppError::upstream(
            "Discord didn't answer while confirming the app's Public Key — try again in a moment.",
        )),
        None => Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "Discord couldn't confirm this app's Public Key. Check the Application \
                      ID, or add the app's Client Secret and try again."
                .into(),
            retry_after: None,
        }),
    }
}

/// `DELETE /api/guilds/:id/custom-apps/:application_id` — unregister.
pub async fn custom_apps_remove(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((guild, application_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    authorize_manager(&st, &jar, &guild).await?;
    if !is_snowflake(&application_id) {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "application_id must be a Discord application id.".into(),
            retry_after: None,
        });
    }
    let api = dispatcher_api(&st)?;
    // Read the sealed secret before the row disappears — it's what lets us
    // clear the app's commands after unregistering. Best-effort throughout:
    // no secret (or an unopenable one after a SESSION_SECRET rotation) just
    // means the owner's old context menus dangle until they clear them.
    let secret = match dispatcher_send(
        api.http
            .get(format!(
                "{}/custom-apps/{guild}/{application_id}/secret",
                api.base
            ))
            .bearer_auth(&api.token),
    )
    .await
    {
        Ok(resp) if resp.status().is_success() => resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| {
                v.get("client_secret_enc")
                    .and_then(|s| s.as_str())
                    .map(String::from)
            })
            .filter(|sealed| !sealed.is_empty())
            .and_then(|sealed| crate::seal::open(&st.key, &sealed)),
        _ => None,
    };
    let cap = st.entitlements.custom_bots_cap(&guild).await;
    let req = api
        .http
        .delete(dispatcher_url_with_cap(
            format!("{}/custom-apps/{guild}/{application_id}", api.base),
            cap,
        ))
        .bearer_auth(&api.token);
    let resp = relay_dispatcher(req).await?;
    if resp.status() == StatusCode::OK {
        if let Some(secret) = secret {
            let discord = st.discord.clone();
            let app_id = application_id.clone();
            tokio::spawn(async move {
                match discord.clear_commands_via_secret(&app_id, &secret).await {
                    Ok(()) => {
                        tracing::info!(application_id = %app_id, "cleared command set on unregistered app")
                    }
                    Err(reason) => tracing::warn!(
                        application_id = %app_id,
                        %reason,
                        "couldn't clear commands on unregistered app (best-effort, skipped)"
                    ),
                }
            });
        }
    }
    Ok(resp)
}

/// The dispatcher client, or a clear "not enabled here" for deployments that
/// don't run the dispatcher (e.g. proxy-only setups).
pub(crate) fn dispatcher_api(st: &AppState) -> Result<&Arc<DispatcherApi>, AppError> {
    st.dispatcher.as_ref().ok_or_else(|| AppError::Status {
        status: StatusCode::NOT_IMPLEMENTED,
        message: "This feature isn't enabled on this deployment.".into(),
        retry_after: None,
    })
}

/// Append `?cap=N` to a dispatcher URL when the proxy has a plan-derived cap to
/// impose (the acting user's tier). `None` ⇒ leave the URL as-is so the
/// dispatcher uses its own env default — the standalone / plan-disabled case.
/// The dispatcher reads `cap` off the query on every `/permanent` and
/// `/custom-apps` route and uses it for both enforcement and the `cap` it
/// echoes back to the FE.
pub(crate) fn dispatcher_url_with_cap(base: String, cap: Option<u32>) -> String {
    match cap {
        Some(c) => format!("{base}?cap={c}"),
        None => base,
    }
}

/// Send a prepared dispatcher request and pass its answer through. The
/// statuses the FE acts on (200, 400, 404 not-found, 409 full/taken) relay
/// verbatim; anything else means *our* deployment is misconfigured or down,
/// which is a gateway error, not the caller's.
pub(crate) async fn relay_dispatcher(req: reqwest::RequestBuilder) -> Result<Response, AppError> {
    let resp = dispatcher_send(req).await.map_err(dispatcher_unreachable)?;
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap_or_default();
    match status.as_u16() {
        200 | 400 | 404 | 409 => Ok((
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK),
            [(header::CONTENT_TYPE, "application/json")],
            bytes,
        )
            .into_response()),
        other => {
            tracing::error!(status = other, "dispatcher permanent API error");
            Err(AppError::BadGateway(
                "The permanent-slot service answered unexpectedly — check the dispatcher logs."
                    .into(),
            ))
        }
    }
}

// ── Component revival (dispatcher → proxy, service-to-service) ──────────────
//
// When a message is made never-expire — from the dashboard (`permanent_add`)
// or the Discord-side "Message Info → Never expire" button — its components may
// already carry the `disabled: true` the interactions dispatcher's TTL gate
// stamped on each post-expiry click. The dispatcher can't undo that itself: the
// grant click lands on an ephemeral reply, not the posted message, and it holds
// no webhook token. So it asks us — we hold the webhook tokens — to PATCH the
// message back to life via the webhook that authored it (no bot token; the same
// credential DWEEB posts with). The dashboard path calls `spawn_revive`
// directly; the Discord-button path comes through `permanent_reenable` below.

#[derive(Deserialize)]
pub struct ReenableBody {
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: String,
}

/// `POST /internal/permanent/reenable` — called by the interactions dispatcher
/// (service-to-service) after its "Never expire" button grants a slot. Re-enables
/// any component the TTL gate disabled on the posted message. Authenticated by
/// the shared dispatcher token (the same secret the dashboard relay presents, in
/// the reverse direction) — there is no user session here. Answers `202` at once
/// and does the Discord work in the background, so the dispatcher's call (racing
/// Discord's 3s interaction deadline) never waits on it.
pub async fn permanent_reenable(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ReenableBody>,
) -> Result<Response, AppError> {
    // The shared dispatcher token gates this, constant-time compared. Without one
    // configured the feature is off (so is the dashboard relay that pairs with it).
    let Some(expected) = st.config.dispatcher_token.as_deref() else {
        return Err(client_error(
            StatusCode::NOT_IMPLEMENTED,
            "This feature isn't enabled on this deployment.",
        ));
    };
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(AppError::Unauthorized("bad dispatcher token".into()));
    }
    if !is_snowflake(&body.guild_id)
        || !is_snowflake(&body.channel_id)
        || !is_snowflake(&body.message_id)
    {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "guild_id, channel_id and message_id must be Discord ids",
        ));
    }
    spawn_revive(&st, body.guild_id, body.channel_id, body.message_id);
    Ok((StatusCode::ACCEPTED, Json(json!({ "status": "accepted" }))).into_response())
}

/// Discord's epoch, in Unix milliseconds: the zero point of a snowflake.
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// Could the expiry gate have disabled anything on this message yet?
///
/// A click only dies once the message's send time *and* its last use are both
/// older than the TTL (see the dispatcher), so nothing younger than the TTL has
/// been touched by it — and with a TTL of 0 nothing ever is. A `disabled` on such
/// a message arrived in what was posted, and [`clear_disabled`] can't tell it
/// from one the gate set. Never Expire is the default on every send, so this used
/// to run seconds after each post and clear whatever it found (17 messages in
/// October, all under an hour old): an author's disabled button came back on.
/// The other way that flag gets posted is an expired message restored and sent
/// again, which the editor now offers to fix on load (`core/guild/expiredComponents`).
///
/// An id that can't be read as a snowflake says nothing about age, so it keeps
/// the old behaviour.
fn could_have_expired(message_id: &str, now_ms: u64, ttl_days: u64) -> bool {
    if ttl_days == 0 {
        return false;
    }
    let Ok(snowflake) = message_id.parse::<u64>() else {
        return true;
    };
    let sent_ms = (snowflake >> 22).saturating_add(DISCORD_EPOCH_MS);
    now_ms.saturating_sub(sent_ms) >= ttl_days.saturating_mul(86_400_000)
}

/// Run [`revive_message_components`] off the request path, logging the outcome.
/// Shared by every never-expire entry point (dashboard, Discord button, and the
/// embedded Activity's gallery); a few Discord round-trips must never make a
/// Discord interaction handler (or the dashboard click) wait. A message too
/// young to have expired needs none of it: see [`could_have_expired`].
pub(crate) fn spawn_revive(st: &AppState, guild: String, channel_id: String, message_id: String) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    if !could_have_expired(&message_id, now_ms, st.config.component_ttl_days) {
        return;
    }
    let st = st.clone();
    tokio::spawn(async move {
        match revive_message_components(&st, &guild, &channel_id, &message_id).await {
            Ok(Revived::Patched) => {
                tracing::info!(%message_id, "re-enabled expired components after never-expire grant")
            }
            Ok(Revived::NothingToDo) => {
                tracing::debug!(%message_id, "never-expire grant: nothing disabled to revive")
            }
            Ok(Revived::WebhookGone) => tracing::warn!(
                %message_id,
                %channel_id,
                "never-expire grant: no DWEEB webhook found to revive the message (deleted, or posted by a third party)"
            ),
            Err(err) => tracing::warn!(%err, %message_id, "never-expire grant: re-enable failed"),
        }
    });
}

/// Outcome of a revive attempt — purely for the log line.
enum Revived {
    /// The message had disabled components; they were cleared and PATCHed.
    Patched,
    /// The authoring webhook was found, but nothing was disabled (the common,
    /// healthy case) — no PATCH issued.
    NothingToDo,
    /// No webhook in the channel could claim the message (all 404'd).
    WebhookGone,
}

/// Find the DWEEB webhook that posted `message_id` in `channel_id` of `guild`,
/// and clear any TTL-disabled components on it via that webhook's token. Tries
/// each incoming webhook the channel has (usually a single DWEEB hook): only the
/// authoring webhook's token can GET/PATCH the message, so a 404 just means "not
/// this one, try the next". The strip is a no-op unless something was actually
/// disabled, so a healthy message costs only the GET.
async fn revive_message_components(
    st: &AppState,
    guild: &str,
    channel_id: &str,
    message_id: &str,
) -> Result<Revived, AppError> {
    let hooks = st.discord.guild_webhooks(guild).await?;
    // Incoming (type-1) webhooks in this channel that handed us a usable token.
    let candidates = hooks.iter().filter(|w| {
        w.kind == 1
            && w.channel_id.as_deref() == Some(channel_id)
            && w.token.as_deref().is_some_and(|t| !t.is_empty())
    });
    for w in candidates {
        let token = w.token.as_deref().unwrap_or_default();
        // No thread id here — the permanent-slot record only carries the parent
        // channel, so a message living in a thread (e.g. a forum post) can't be
        // revived this way. Best-effort by contract: its buttons stay greyed.
        let Some(message) = st
            .discord
            .webhook_message(&w.id, token, message_id, None)
            .await?
        else {
            continue; // 404 — a different webhook authored this message
        };
        let Some(mut components) = message.get("components").cloned() else {
            return Ok(Revived::NothingToDo); // owns it, but carries no components
        };
        if !clear_disabled(&mut components) {
            return Ok(Revived::NothingToDo);
        }
        // The tree is Discord's own echo, resolved media fields and all, and the
        // edit endpoint refuses those — which would leave the buttons greyed
        // forever behind a "revived" grant. Same cleaning as the dispatcher's
        // expired-click update and the web app's re-post of a restored message.
        sanitize_echoed_media(&mut components);
        let mut body = json!({ "components": components });
        // A Components-V2 message must keep its IS_COMPONENTS_V2 flag for the
        // edit to validate the V2 component types (text displays, containers).
        // Restate the message's exact flags so that bit — and any
        // suppress-notification/embed bits — survive unchanged; non-V2 messages
        // are left without a `flags` field so their classic rows validate.
        const FLAG_IS_COMPONENTS_V2: u64 = 1 << 15;
        if let Some(flags) = message.get("flags").and_then(Value::as_u64) {
            if flags & FLAG_IS_COMPONENTS_V2 != 0 {
                body["flags"] = json!(flags);
            }
        }
        st.discord
            .edit_webhook_message(&w.id, token, message_id, body)
            .await?;
        return Ok(Revived::Patched);
    }
    Ok(Revived::WebhookGone)
}

/// Fields Discord stamps onto every media item it returns. All output-only:
/// the execute/edit endpoints refuse a message that sends any of them back.
/// Mirrors `RESOLVED_MEDIA_FIELDS` in src/core/serialization/attachments.ts and
/// the dispatcher's copy.
const RESOLVED_MEDIA_FIELDS: [&str; 10] = [
    "proxy_url",
    "height",
    "width",
    "content_type",
    "loading_state",
    "id",
    "placeholder",
    "placeholder_version",
    "content_scan_metadata",
    "flags",
];

/// Make a component tree Discord returned safe to send back in an edit — the
/// web app's `cleanMedia`: every media item (a Thumbnail's `media`, a File's
/// `file`, each gallery item's `media`) loses the resolved fields and keeps
/// exactly one reference, the concrete `url` when there is one (Discord
/// re-resolves it), else the `attachment_id`.
fn sanitize_echoed_media(node: &mut Value) {
    fn clean(media: &mut Value) {
        let Value::Object(map) = media else {
            return;
        };
        for field in RESOLVED_MEDIA_FIELDS {
            map.remove(field);
        }
        let has = |map: &serde_json::Map<String, Value>, key: &str| {
            map.get(key)
                .and_then(Value::as_str)
                .is_some_and(|v| !v.is_empty())
        };
        if has(map, "url") {
            map.remove("attachment_id");
        } else {
            map.remove("url");
            if !has(map, "attachment_id") {
                map.remove("attachment_id");
            }
        }
    }
    match node {
        Value::Array(items) => items.iter_mut().for_each(sanitize_echoed_media),
        Value::Object(map) => {
            match map.get("type").and_then(Value::as_u64) {
                Some(13) => map.get_mut("file").into_iter().for_each(clean),
                Some(11) => map.get_mut("media").into_iter().for_each(clean),
                Some(12) => {
                    if let Some(Value::Array(items)) = map.get_mut("items") {
                        for item in items {
                            if let Some(media) = item.get_mut("media") {
                                clean(media);
                            }
                        }
                    }
                }
                _ => {}
            }
            if let Some(children) = map.get_mut("components") {
                sanitize_echoed_media(children);
            }
            if let Some(accessory) = map.get_mut("accessory") {
                sanitize_echoed_media(accessory);
            }
        }
        _ => {}
    }
}

/// Clear the `disabled` flag from every *interactive* component (one carrying a
/// `custom_id`) in a Discord component tree, returning whether anything changed.
/// This precisely reverses the dispatcher's TTL gate, which disables a component
/// by its `custom_id` (plugins/dispatcher/src/main.rs `disable_component`), and
/// walks the same Components-V2 nesting: children under `components`, a section's
/// button under `accessory`. Link/premium buttons (no `custom_id`) are left
/// alone — only what could have been TTL-disabled is touched.
///
/// The flag doesn't record who set it, so this also clears a button its author
/// disabled. [`could_have_expired`] keeps it away from messages where that is
/// the only explanation; past the TTL the two can't be told apart.
fn clear_disabled(node: &mut Value) -> bool {
    match node {
        Value::Array(items) => items.iter_mut().fold(false, |c, i| clear_disabled(i) | c),
        Value::Object(map) => {
            let interactive = map.get("custom_id").and_then(Value::as_str).is_some();
            let mut changed = false;
            if interactive && map.get("disabled").and_then(Value::as_bool) == Some(true) {
                map.insert("disabled".into(), Value::Bool(false));
                changed = true;
            }
            if let Some(children) = map.get_mut("components") {
                changed |= clear_disabled(children);
            }
            if let Some(accessory) = map.get_mut("accessory") {
                changed |= clear_disabled(accessory);
            }
            changed
        }
        _ => false,
    }
}

/// Byte-wise comparison that doesn't leak the match length through timing — the
/// same shape the dispatcher uses on the other end of this shared token.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ── Webhook management (login + Manage Webhooks gated) ─────────────────────
//
// Powers the Send/Restore webhook picker. Enumerating a guild's webhooks is the
// only Discord call that hard-requires the BOT to hold MANAGE_WEBHOOKS, and the
// response carries each incoming webhook's token + creator — so the builder can
// recover an existing webhook's URL, create a fresh one in a channel, or
// rename / re-avatar / move / delete one inline (incl. bulk "purge duplicates"),
// without the user ever pasting a token. Every handler is gated on the USER also
// holding Manage Webhooks (`authorize_webhooks`), mirroring Discord, and every
// webhook or channel a write touches is verified to belong to THIS guild first —
// so a guessed id from another server can't be reached through our shared bot
// token. Webhook tokens are sensitive, so these reads are never cached (the
// existing roles/channels cache holds only non-secret data).

#[derive(Deserialize)]
pub struct WebhookCreateBody {
    pub name: String,
    /// Optional image data URI (`data:image/png;base64,…`); omitted = Discord's
    /// default avatar.
    #[serde(default)]
    pub avatar: Option<String>,
}

/// `GET /api/guilds/:id/webhooks` — every webhook in the server, with each
/// incoming webhook's recover URL and creator. Manage-Webhooks gated.
pub async fn webhooks_list(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
) -> Result<Response, AppError> {
    authorize_webhooks(&st, &jar, &guild).await?;
    let hooks = st.discord.guild_webhooks(&guild).await?;
    let items: Vec<Value> = hooks.iter().map(webhook_json).collect();
    Ok(value_response(&json!({
        "webhooks": items,
        // So the FE can tell DWEEB-owned webhooks from third-party ones without
        // trusting its own build-time env to match this deployment.
        "dweeb_application_id": st.config.client_id,
    })))
}

/// `POST /api/guilds/:id/channels/:channel_id/webhooks` `{ name, avatar? }` —
/// create an incoming webhook in a channel of this guild.
pub async fn webhook_create(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((guild, channel_id)): Path<(String, String)>,
    Json(body): Json<WebhookCreateBody>,
) -> Result<Response, AppError> {
    let session = authorize_webhooks(&st, &jar, &guild).await?;
    if !is_snowflake(&channel_id) {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "channel_id must be a Discord id.",
        ));
    }
    let name = body.name.trim();
    validate_webhook_name(name)?;
    let avatar = match body
        .avatar
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(a) if valid_data_uri(a) => Some(a.to_string()),
        Some(_) => {
            return Err(client_error(
                StatusCode::BAD_REQUEST,
                "avatar must be a data: image URI.",
            ))
        }
        None => None,
    };
    ensure_channel_in_guild(&st, &guild, &channel_id).await?;
    ensure_may_add_webhook_here(&st, &session, &guild, &channel_id).await?;
    let reason = format!("Created via DWEEB by {}", session.uid);
    let w = st
        .discord
        .create_webhook(&channel_id, name, avatar.as_deref(), Some(&reason))
        .await?;
    Ok(value_response(&webhook_json(&w)))
}

/// `PATCH /api/guilds/:id/webhooks/:webhook_id` `{ name?, avatar?, channel_id? }`
/// — rename, re-avatar (string sets, `null` clears), and/or move the webhook.
/// The raw `Value` body lets `avatar: null` (clear) read differently from an
/// absent `avatar` (leave) — a distinction `Option<String>` would collapse.
pub async fn webhook_modify(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((guild, webhook_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, AppError> {
    let session = authorize_webhooks(&st, &jar, &guild).await?;
    if !is_snowflake(&webhook_id) {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "webhook_id must be a Discord id.",
        ));
    }
    let obj = body
        .as_object()
        .ok_or_else(|| client_error(StatusCode::BAD_REQUEST, "Body must be a JSON object."))?;

    let name = match obj.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            validate_webhook_name(t)?;
            Some(t.to_string())
        }
        Some(_) => {
            return Err(client_error(
                StatusCode::BAD_REQUEST,
                "name must be a string.",
            ))
        }
    };
    let avatar: Option<Value> = match obj.get("avatar") {
        None => None,
        Some(Value::Null) => Some(Value::Null),
        Some(Value::String(s)) if valid_data_uri(s) => Some(Value::String(s.clone())),
        Some(_) => {
            return Err(client_error(
                StatusCode::BAD_REQUEST,
                "avatar must be a data: image URI, or null to clear it.",
            ))
        }
    };
    let move_to = match obj.get("channel_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if !is_snowflake(t) {
                return Err(client_error(
                    StatusCode::BAD_REQUEST,
                    "channel_id must be a Discord id.",
                ));
            }
            Some(t.to_string())
        }
        Some(_) => {
            return Err(client_error(
                StatusCode::BAD_REQUEST,
                "channel_id must be a string.",
            ))
        }
    };
    if name.is_none() && avatar.is_none() && move_to.is_none() {
        return Err(client_error(StatusCode::BAD_REQUEST, "Nothing to change."));
    }

    ensure_webhook_in_guild(&st, &guild, &webhook_id).await?;
    if let Some(c) = &move_to {
        ensure_channel_in_guild(&st, &guild, c).await?;
        ensure_may_add_webhook_here(&st, &session, &guild, c).await?;
    }
    let reason = format!("Edited via DWEEB by {}", session.uid);
    let w = st
        .discord
        .modify_webhook(
            &webhook_id,
            name.as_deref(),
            avatar,
            move_to.as_deref(),
            Some(&reason),
        )
        .await?;
    Ok(value_response(&webhook_json(&w)))
}

/// `DELETE /api/guilds/:id/webhooks/:webhook_id` — delete a webhook in this guild.
pub async fn webhook_delete(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path((guild, webhook_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let session = authorize_webhooks(&st, &jar, &guild).await?;
    if !is_snowflake(&webhook_id) {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "webhook_id must be a Discord id.",
        ));
    }
    ensure_webhook_in_guild(&st, &guild, &webhook_id).await?;
    let reason = format!("Deleted via DWEEB by {}", session.uid);
    st.discord
        .delete_webhook(&webhook_id, Some(&reason))
        .await?;
    Ok(value_response(&json!({ "ok": true })))
}

// ── Collaboration links (POST /api/guilds/:id/activity-invite) ───────────────

/// How long a collaboration invite stays valid, in seconds. Discord caps `max_age`
/// at 7 days; we use the max so a link shared ahead of a session survives, while
/// still expiring rather than leaving a permanent join link to the channel.
const ACTIVITY_INVITE_MAX_AGE: u32 = 604_800;

#[derive(Deserialize)]
pub struct ActivityInviteBody {
    #[serde(default)]
    channel_id: String,
}

/// `POST /api/guilds/:id/activity-invite` `{ channel_id }` — mint a Discord
/// **Activity invite** for a channel, so `discord.gg/{code}` drops whoever opens
/// it into that channel with DWEEB launched. That shared instance is what makes
/// real-time co-editing possible (a bare `discord.com/activities/{id}` launch
/// strands a lone user in a solo call) — it backs the web app's "Collaborate in
/// Discord". Discord accepts these invites in both text and voice channels
/// (verified against the live API), so we do NOT hard-restrict the channel type
/// here — we confirm the channel belongs to the guild and let Discord be the
/// authority on what it will and won't launch an activity in (an unsupported kind
/// comes back as its own 400, surfaced verbatim).
///
/// Gated on plain membership ([`authorize_member`]): creating a collaboration
/// link is the entry point to co-editing, not a privileged action, so any member
/// who can load the server may make one. The bot performs the call and needs
/// Create Instant Invite in the channel (part of the shared invite union); a
/// server that hasn't re-added the bot gets a clear re-invite prompt from
/// [`Discord::create_activity_invite`].
pub async fn guild_activity_invite(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(guild): Path<String>,
    Json(body): Json<ActivityInviteBody>,
) -> Result<Response, AppError> {
    authorize_member(&st, &jar, &guild).await?;
    let channel_id = body.channel_id.trim().to_string();
    if !is_snowflake(&channel_id) {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "channel_id must be a Discord id.",
        ));
    }
    // Confirm the channel belongs to *this* guild before we point the bot token at
    // it (cache, then a live read for a just-created channel); Discord decides
    // whether an activity invite is allowed in that channel kind.
    ensure_channel_in_guild(&st, &guild, &channel_id).await?;
    let invite = st
        .discord
        .create_activity_invite(
            &channel_id,
            &st.config.client_id,
            ACTIVITY_INVITE_MAX_AGE,
            Some("DWEEB collaboration link"),
        )
        .await?;
    Ok(value_response(&json!({
        "code": invite.code,
        "url": format!("https://discord.gg/{}", invite.code),
        "expires_at": invite.expires_at,
    })))
}

// ── Webhook handler helpers ────────────────────────────────────────────────

/// Build a small client-error response without repeating the struct each time.
fn client_error(status: StatusCode, message: impl Into<String>) -> AppError {
    AppError::Status {
        status,
        message: message.into(),
        retry_after: None,
    }
}

/// Shape one webhook for the browser: forward the safe fields, fold the token
/// into a ready-to-use execute `url` (incoming webhooks only — never sent on its
/// own), and trim the creator to id + display name + avatar.
fn webhook_json(w: &crate::discord::Webhook) -> Value {
    let url = match (w.kind, w.token.as_deref()) {
        (1, Some(t)) if !t.is_empty() => {
            Some(format!("https://discord.com/api/webhooks/{}/{}", w.id, t))
        }
        _ => None,
    };
    let creator = w.user.as_ref().map(|u| {
        let name = u
            .global_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| u.username.clone())
            .unwrap_or_default();
        json!({ "id": u.id, "name": name, "avatar": u.avatar })
    });
    json!({
        "id": w.id,
        "type": w.kind,
        "name": w.name,
        "avatar": w.avatar,
        "channel_id": w.channel_id,
        "guild_id": w.guild_id,
        "application_id": w.application_id,
        "url": url,
        "creator": creator,
    })
}

/// Discord rejects webhook names over 80 chars, empty names, and any name
/// containing "clyde"/"discord" (case-insensitive). Catch those here so the user
/// gets a clear message instead of a raw Discord 400.
fn validate_webhook_name(name: &str) -> Result<(), AppError> {
    let len = name.chars().count();
    if len == 0 || len > 80 {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "Webhook name must be 1–80 characters.",
        ));
    }
    let lower = name.to_lowercase();
    if lower.contains("clyde") || lower.contains("discord") {
        return Err(client_error(
            StatusCode::BAD_REQUEST,
            "Discord doesn't allow webhook names containing “clyde” or “discord”.",
        ));
    }
    Ok(())
}

/// Loose check that a string is an image data URI within a sane size, before we
/// hand it to Discord. Not a decode — just enough to reject obvious junk and cap
/// the payload (~1MB of base64).
fn valid_data_uri(s: &str) -> bool {
    s.starts_with("data:image/") && s.contains(";base64,") && s.len() <= 1_500_000
}

/// The set of channel ids in a guild's cached channel list value.
fn ids_from_array(v: &Value) -> HashSet<String> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("id").and_then(|i| i.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Ensure `channel_id` is a channel of `guild` before we point the bot token at
/// it. Tries the cache first, then a live read (so a just-created channel isn't
/// a false negative); only then does it refuse.
pub(crate) async fn ensure_channel_in_guild(
    st: &AppState,
    guild: &str,
    channel_id: &str,
) -> Result<(), AppError> {
    let cached = fetch_channels(st, guild, false).await?;
    if ids_from_array(&cached).contains(channel_id) {
        return Ok(());
    }
    let fresh = fetch_channels(st, guild, true).await?;
    if ids_from_array(&fresh).contains(channel_id) {
        return Ok(());
    }
    Err(client_error(
        StatusCode::NOT_FOUND,
        "That channel isn't in this server, or DWEEB's bot can't see it.",
    ))
}

/// Discord's own gate for *creating* a webhook in a channel, or moving one
/// into it, is Manage Webhooks **in that channel** — a channel overwrite can
/// deny it to someone who holds it server-wide. DWEEB's bot makes those calls
/// with its own, broader permissions, so the user's server-wide bit (all the
/// `authorize_*webhooks*` gates can see) isn't enough: ask Discord what this
/// member holds in this channel (2026-10-30 endpoint) before the bot acts.
/// Owners and Administrators skip the read, since nothing restricts them.
///
/// Only creation and moves are checked. Posting through a webhook that
/// already exists stays a server-wide decision, like Discord's own server
/// settings, which show every webhook's URL to whoever manages webhooks.
pub(crate) async fn ensure_may_add_webhook_here(
    st: &AppState,
    session: &Session,
    guild: &str,
    channel_id: &str,
) -> Result<(), AppError> {
    let entry = find_guild(st, session, GuildLens::Member, guild).await?;
    if entry
        .as_ref()
        .is_some_and(|g| g.overrides_channel_overwrites)
    {
        return Ok(());
    }
    let verdict = st
        .discord
        .channel_member_permissions(channel_id, &session.uid)
        .await?;
    match webhook_add_refusal(&verdict) {
        None => Ok(()),
        Some((status, message)) => Err(client_error(status, message)),
    }
}

/// Why a member may not add a webhook to a channel, given Discord's answer —
/// or `None` when they may.
fn webhook_add_refusal(
    verdict: &crate::discord::ChannelPermissions,
) -> Option<(StatusCode, &'static str)> {
    use crate::discord::{ChannelPermissions, ADMINISTRATOR, MANAGE_WEBHOOKS};
    match verdict {
        ChannelPermissions::Bits(bits) if bits & (ADMINISTRATOR | MANAGE_WEBHOOKS) != 0 => None,
        ChannelPermissions::Bits(_) => Some((
            StatusCode::FORBIDDEN,
            "You don't have Manage Webhooks in that channel, so DWEEB won't add a webhook there \
             for you. Pick another channel, or ask an admin to allow it in the channel's permissions.",
        )),
        ChannelPermissions::NotMember => Some((
            StatusCode::FORBIDDEN,
            "You're not a member of this server any more — sign in again to refresh your servers.",
        )),
        ChannelPermissions::Unreachable => Some((
            StatusCode::NOT_FOUND,
            "That channel isn't in this server, or DWEEB's bot can't see it. Give the DWEEB role \
             View Channel and Manage Webhooks there, then try again.",
        )),
    }
}

/// A channel's Discord `type` from the guild's channel list — cached first,
/// then fresh, the same two-step [`ensure_channel_in_guild`] takes so a
/// just-created channel still resolves. `None` when the channel isn't in the
/// guild at all. Lets callers gate on channel *kind* (the Activity's post path
/// requires a post title — `thread_name` — for forum/media channels).
pub(crate) async fn channel_type_in_guild(
    st: &AppState,
    guild: &str,
    channel_id: &str,
) -> Result<Option<i64>, AppError> {
    let cached = fetch_channels(st, guild, false).await?;
    if let Some(t) = channel_type_from(&cached, channel_id) {
        return Ok(Some(t));
    }
    let fresh = fetch_channels(st, guild, true).await?;
    Ok(channel_type_from(&fresh, channel_id))
}

/// Find `channel_id` in a channels-list JSON array and read its `type`.
fn channel_type_from(channels: &Value, channel_id: &str) -> Option<i64> {
    let ch = channels
        .as_array()?
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(channel_id))?;
    ch.get("type").and_then(Value::as_i64)
}

/// Ensure `webhook_id` belongs to `guild` before a write touches it — the bot
/// token can otherwise act on any webhook id, in any server it's in.
async fn ensure_webhook_in_guild(
    st: &AppState,
    guild: &str,
    webhook_id: &str,
) -> Result<(), AppError> {
    let hooks = st.discord.guild_webhooks(guild).await?;
    if hooks.iter().any(|w| w.id == webhook_id) {
        Ok(())
    } else {
        Err(client_error(
            StatusCode::NOT_FOUND,
            "That webhook isn't in this server.",
        ))
    }
}

// ── Authorization ──────────────────────────────────────────────────────────

/// Decode a valid, unexpired session or reject with 401.
fn require_session(jar: &PrivateCookieJar) -> Result<Session, AppError> {
    current_session(jar)
        .ok_or_else(|| AppError::Unauthorized("Sign in with Discord to load server data.".into()))
}

/// Read + validate the session cookie (decrypted by the private jar).
pub fn current_session(jar: &PrivateCookieJar) -> Option<Session> {
    let cookie = jar.get(SESSION_COOKIE)?;
    let session: Session = serde_json::from_str(cookie.value()).ok()?;
    if session.is_expired() {
        return None;
    }
    Some(session)
}

/// Ensure the caller is signed in and the requested guild is one they may use.
/// Returns the session so writes can record who acted.
pub(crate) async fn authorize_member(
    st: &AppState,
    jar: &PrivateCookieJar,
    guild: &str,
) -> Result<Session, AppError> {
    let session = require_session(jar)?;
    authorize_member_session(st, session, guild).await
}

/// Membership gate for an already-resolved session — shared by the cookie path
/// ([`authorize_member`]) and the embedded Activity's bearer path
/// (`activity::resolve_identity` builds the same `Session` from a Discord access
/// token). Always serves the user's guild list from cache: membership is a gate,
/// not user-facing data, so a forced data refresh shouldn't also force an extra
/// `current_user_guilds` round-trip on every guild read.
pub(crate) async fn authorize_member_session(
    st: &AppState,
    session: Session,
    guild: &str,
) -> Result<Session, AppError> {
    if find_guild(st, &session, GuildLens::Usable, guild)
        .await?
        .is_some()
    {
        Ok(session)
    } else {
        Err(AppError::Forbidden(
            "You can only load servers you manage. If you just added the bot, sign in again to refresh your server list.".into(),
        ))
    }
}

/// The gate for the writes only a server's managers may make — spending or
/// releasing never-expire slots, registering custom bots, buying or moving a
/// plan. `REQUIRE_MANAGE_GUILD` is a *read* policy: switched off, it lets any
/// member load a server, and these writes used to ride the same membership
/// gate, so any member could spend a server's paid slots or move its plan.
pub(crate) async fn authorize_manager(
    st: &AppState,
    jar: &PrivateCookieJar,
    guild: &str,
) -> Result<Session, AppError> {
    let session = require_session(jar)?;
    authorize_manager_session(st, session, guild).await
}

/// [`authorize_manager`] for an already-resolved session.
pub(crate) async fn authorize_manager_session(
    st: &AppState,
    session: Session,
    guild: &str,
) -> Result<Session, AppError> {
    let entry = find_guild(st, &session, GuildLens::Usable, guild).await?;
    if may_manage(st.config.require_manage_guild, entry.as_ref()) {
        Ok(session)
    } else {
        Err(AppError::Forbidden(
            "Only someone who manages this server (Manage Server) can change that.".into(),
        ))
    }
}

/// The verdict behind [`authorize_manager_session`], given the user's entry in
/// the usable list. With the read gate on, that list holds managed servers only
/// — including entries cached before `can_manage` existed, which decode it as
/// false and must still pass.
fn may_manage(require_manage_guild: bool, entry: Option<&UsableGuild>) -> bool {
    match entry {
        Some(_) if require_manage_guild => true,
        Some(g) => g.can_manage,
        None => false,
    }
}

/// Resolve identity (cookie OR bearer) and apply the membership gate that fits the
/// surface: the web app's `REQUIRE_MANAGE_GUILD` policy for a cookie session, or the
/// embedded Activity's plain-membership gate for a bearer — there the guild is
/// trusted SDK launch context, so any member may load it. Used by the reads both
/// surfaces share (`bootstrap`, `emojis`).
pub(crate) async fn authorize_member_either(
    st: &AppState,
    jar: &PrivateCookieJar,
    headers: &axum::http::HeaderMap,
    guild: &str,
) -> Result<Session, AppError> {
    // A valid cookie means the web app; otherwise `resolve_identity` falls through
    // to the bearer, which only the Activity sends.
    let via_cookie = current_session(jar).is_some();
    let session = crate::activity::resolve_identity(st, jar, headers).await?;
    if via_cookie {
        authorize_member_session(st, session, guild).await
    } else {
        authorize_activity_member(st, session, guild).await
    }
}

/// Membership gate for the embedded Activity (bearer path). The Activity's guild
/// comes from Discord's SDK launch context, so the gate is plain MEMBERSHIP —
/// `REQUIRE_MANAGE_GUILD` (a web-app picker policy) is deliberately NOT applied, so
/// any member can load the guild's data and collaborate. Privileged actions stay
/// gated by [`authorize_activity_webhooks`].
pub(crate) async fn authorize_activity_member(
    st: &AppState,
    session: Session,
    guild: &str,
) -> Result<Session, AppError> {
    if find_guild(st, &session, GuildLens::Member, guild)
        .await?
        .is_some()
    {
        Ok(session)
    } else {
        Err(AppError::Forbidden(
            "You're not a member of this server — or your session is stale. Relaunch DWEEB to refresh."
                .into(),
        ))
    }
}

/// Manage-Webhooks gate for the embedded Activity (bearer path) — posting, editing
/// and restoring. Finds the guild by plain membership (not `REQUIRE_MANAGE_GUILD`,
/// like [`authorize_activity_member`]), then requires Manage Webhooks there
/// (Administrator/owner included) — the same permission Discord gates webhook
/// management on, and independent of Manage Server.
pub(crate) async fn authorize_activity_webhooks(
    st: &AppState,
    session: Session,
    guild: &str,
) -> Result<Session, AppError> {
    match find_guild(st, &session, GuildLens::Member, guild).await? {
        Some(g) if g.can_manage_webhooks => Ok(session),
        Some(_) => Err(AppError::Forbidden(
            "Posting here needs the Manage Webhooks permission in this server (or Administrator). \
             You can still edit together — ask someone who has it to post."
                .into(),
        )),
        None => Err(AppError::Forbidden(
            "You're not a member of this server — or your session is stale. Relaunch DWEEB to refresh."
                .into(),
        )),
    }
}

/// Stricter gate for the webhook picker (list + create): a member of the guild
/// (as above) who *additionally* holds Manage Webhooks (or Administrator/owner)
/// there. The bot is what performs the calls, but we mirror Discord's own gating
/// so a guild's webhook tokens are only ever revealed to someone who could
/// already see them in Server Settings. Returns the session so a create can
/// record who acted.
pub(crate) async fn authorize_webhooks(
    st: &AppState,
    jar: &PrivateCookieJar,
    guild: &str,
) -> Result<Session, AppError> {
    let session = require_session(jar)?;
    authorize_webhooks_session(st, session, guild).await
}

/// Manage-Webhooks gate for an already-resolved session — the bearer-path twin
/// of [`authorize_webhooks`], used by the embedded Activity's publish handler so
/// posting into a channel needs the same permission the web builder's webhook
/// features do.
pub(crate) async fn authorize_webhooks_session(
    st: &AppState,
    session: Session,
    guild: &str,
) -> Result<Session, AppError> {
    match find_guild(st, &session, GuildLens::Usable, guild).await? {
        Some(g) if g.can_manage_webhooks => Ok(session),
        Some(_) => Err(AppError::Forbidden(
            "Managing webhooks needs the Manage Webhooks permission in this server (or Administrator). Ask an admin, or have your role granted it.".into(),
        )),
        None => Err(AppError::Forbidden(
            "You can only manage servers you belong to. If your permissions just changed, sign in again to refresh.".into(),
        )),
    }
}

/// Which per-user guild list a read wants. The two lenses are views of **one**
/// Discord response and stay under separate cache keys, so the web app's
/// filtered picker list never mixes with the Activity's full-membership list.
/// They are fetched together: see [`guilds_gate_key`].
#[derive(Clone, Copy)]
enum GuildLens {
    /// Guilds the user may *use* in the web app: owner or `MANAGE_GUILD`,
    /// unless that gate is off (`REQUIRE_MANAGE_GUILD`).
    Usable,
    /// The user's FULL membership — every server they belong to — mapped with
    /// the Manage-Webhooks bit. Unlike [`GuildLens::Usable`] this does NOT
    /// apply `REQUIRE_MANAGE_GUILD`: it backs the embedded Activity's
    /// authorization, where the launching guild is trusted SDK context and
    /// *any* member may load it and collaborate (posting stays separately
    /// gated on Manage Webhooks).
    Member,
}

impl GuildLens {
    /// Per-user cache key. The literal prefixes predate this enum — keep them
    /// stable so a deploy doesn't cold-start every session's authorization.
    fn key(self, uid: &str) -> String {
        match self {
            GuildLens::Usable => format!("uguilds:{uid}"),
            GuildLens::Member => format!("mguilds:{uid}"),
        }
    }
}

/// The single-flight key for a user's guild list. Per **user**, not per lens:
/// both lenses are `GET /users/@me/guilds` under the same token, and Discord
/// holds that route to about one call a second per token. A key per lens let a
/// web boot race itself — `/library/origin` gates through [`GuildLens::Member`]
/// while `/plan`, `/permanent` and `/api/guilds` gate through
/// [`GuildLens::Usable`] — so one of the two calls took a 429 and sat out
/// `Retry-After`. That was ~38 stalls of a second or more a day, on the routes a
/// page load waits for.
fn guilds_gate_key(uid: &str) -> String {
    format!("guilds:{uid}")
}

/// The user's guilds through `lens`, cached per-user so repeat reads don't
/// re-hit Discord. This materializes the whole list — it backs the listing
/// endpoints; the per-request authorization gates use [`find_guild`], which
/// reads the same cache entry without building a `Vec`.
async fn guild_list(
    st: &AppState,
    session: &Session,
    lens: GuildLens,
    fresh: bool,
) -> Result<Vec<UsableGuild>, AppError> {
    let key = lens.key(&session.uid);
    if !fresh {
        if let Some(v) = st.cache.get(&key).await {
            // Deserialize by reference — cloning the whole cached JSON tree
            // first would double the allocation cost of every hit.
            if let Ok(list) = Vec::<UsableGuild>::deserialize(v.as_ref()) {
                return Ok(list);
            }
        }
    }
    // This is `GET /users/@me/guilds` — a tight Discord route — and it runs on
    // every guild read's authorization. Coalesce concurrent misses (a reload
    // firing bootstrap + webhooks + the picker at once) so one call serves them
    // all, re-checking the cache once the gate is held.
    let _gate = st.flight.acquire(&guilds_gate_key(&session.uid)).await;
    if !fresh {
        if let Some(v) = st.cache.get(&key).await {
            if let Ok(list) = Vec::<UsableGuild>::deserialize(v.as_ref()) {
                return Ok(list);
            }
        }
    }
    fetch_guilds(st, session, lens).await
}

/// One `/users/@me/guilds` round-trip, cached under both lenses, answered
/// through `lens`. Both callers ([`guild_list`] and [`find_guild`]) reach this
/// holding the user's single-flight gate, so a cold-cache burst costs one
/// Discord call whichever mix of lenses it asks for.
async fn fetch_guilds(
    st: &AppState,
    session: &Session,
    lens: GuildLens,
) -> Result<Vec<UsableGuild>, AppError> {
    let raw = st.discord.current_user_guilds(&session.token).await?;
    let (usable, member) = cache_user_guilds(st, &session.uid, raw).await;
    Ok(match lens {
        GuildLens::Usable => usable,
        GuildLens::Member => member,
    })
}

/// Fill both lenses' cache entries from one Discord response, best-effort, and
/// hand both back as `(usable, member)`. The login callback calls this too, so
/// the first reads after sign-in hit the cache whichever lens they use.
pub(crate) async fn cache_user_guilds(
    st: &AppState,
    uid: &str,
    raw: Vec<crate::discord::UserGuild>,
) -> (Vec<UsableGuild>, Vec<UsableGuild>) {
    let (usable, member) = guild_lenses(raw, st.config.require_manage_guild);
    for (lens, list) in [(GuildLens::Usable, &usable), (GuildLens::Member, &member)] {
        if let Ok(val) = serde_json::to_value(list) {
            st.cache.put(lens.key(uid), Arc::new(val)).await;
        }
    }
    (usable, member)
}

/// Split one guild list into the `(usable, member)` lenses.
fn guild_lenses(
    raw: Vec<crate::discord::UserGuild>,
    require_manage_guild: bool,
) -> (Vec<UsableGuild>, Vec<UsableGuild>) {
    let member: Vec<UsableGuild> = raw
        .into_iter()
        .map(|g| UsableGuild {
            can_manage_webhooks: g.can_manage_webhooks(),
            can_manage: g.can_manage(),
            overrides_channel_overwrites: g.overrides_channel_overwrites(),
            id: g.id,
            name: g.name,
            icon: g.icon,
        })
        .collect();
    let usable = member
        .iter()
        .filter(|g| !require_manage_guild || g.can_manage)
        .cloned()
        .collect();
    (usable, member)
}

/// The user's usable guilds (see [`GuildLens::Usable`]) as a full list — for
/// the server-picker listing endpoint.
async fn usable_guilds(
    st: &AppState,
    session: &Session,
    fresh: bool,
) -> Result<Vec<UsableGuild>, AppError> {
    guild_list(st, session, GuildLens::Usable, fresh).await
}

/// The user's full membership (see [`GuildLens::Member`]) as a full list — for
/// the Activity's DM-launch destination picker.
pub(crate) async fn member_guilds(
    st: &AppState,
    session: &Session,
    fresh: bool,
) -> Result<Vec<UsableGuild>, AppError> {
    guild_list(st, session, GuildLens::Member, fresh).await
}

/// Look up ONE guild in the user's cached list through `lens` — the shape every
/// authorization gate needs (`Some`/`None` decides membership; the entry's
/// `can_manage_webhooks` decides the stricter gates). The gates run on every
/// guild-scoped request, so a cache hit must stay cheap: scan the cached JSON
/// in place and materialize only the matching entry, instead of deep-cloning
/// and deserializing the user's entire guild list per request.
async fn find_guild(
    st: &AppState,
    session: &Session,
    lens: GuildLens,
    guild: &str,
) -> Result<Option<UsableGuild>, AppError> {
    let key = lens.key(&session.uid);
    if let Some(v) = st.cache.get(&key).await {
        if let Some(found) = scan_cached_guilds(&v, guild) {
            return Ok(found);
        }
    }
    // Cache miss (or an unusable entry): same single-flight coalescing as
    // `guild_list`, then one Discord fetch fills the cache for both paths.
    let _gate = st.flight.acquire(&guilds_gate_key(&session.uid)).await;
    if let Some(v) = st.cache.get(&key).await {
        if let Some(found) = scan_cached_guilds(&v, guild) {
            return Ok(found);
        }
    }
    let list = fetch_guilds(st, session, lens).await?;
    Ok(list.into_iter().find(|g| g.id == guild))
}

/// Search a cached guild-list value for `guild` without materializing the list.
///
///  - `None` — the entry is unusable (not an array, or the matching element
///    doesn't decode): fall through to a refetch, exactly like a failed
///    whole-list parse used to.
///  - `Some(None)` — a valid list that doesn't contain the guild. The cache is
///    authoritative for its TTL, so this is a definitive "not a member".
///  - `Some(Some(g))` — the guild's entry.
///
/// A malformed element that *isn't* the one searched for is skipped rather than
/// invalidating the lookup: it can't change whether the matching entry exists.
fn scan_cached_guilds(value: &Value, guild: &str) -> Option<Option<UsableGuild>> {
    let list = value.as_array()?;
    let entry = list
        .iter()
        .find(|e| e.get("id").and_then(Value::as_str) == Some(guild));
    match entry {
        Some(e) => UsableGuild::deserialize(e).ok().map(Some),
        None => Some(None),
    }
}

/// Cache key of the bot's server list, and the single-flight gate around its walk.
const BOT_GUILDS_KEY: &str = "botguilds";

async fn cached_bot_guilds(st: &AppState) -> Option<HashSet<String>> {
    let v = st.cache.get(BOT_GUILDS_KEY).await?;
    Vec::<String>::deserialize(v.as_ref())
        .ok()
        .map(|ids| ids.into_iter().collect())
}

/// The set of guild ids the bot is in (cached). Best-effort: an error here only
/// costs the picker its "bot already added" annotation, never a failed request.
///
/// A read that misses the short cache is answered from the last walk when that
/// is recent, and a fresh walk runs in the background (`bot_guilds.rs`); only a
/// cold process or `fresh` waits for one.
pub(crate) async fn bot_guild_set(st: &AppState, fresh: bool) -> HashSet<String> {
    if !fresh {
        if let Some(ids) = cached_bot_guilds(st).await {
            return ids;
        }
        let recent = st.bot_guilds.recent(
            std::time::Instant::now(),
            crate::bot_guilds::SERVE_STALE_FOR,
        );
        if let Some(ids) = recent {
            if let Some(claim) = st.bot_guilds.begin_refresh() {
                let st = st.clone();
                tokio::spawn(async move {
                    let _claim = claim;
                    if let Err(e) = refresh_bot_guilds(&st, true).await {
                        tracing::info!(error = %e, "background refresh of the bot's servers failed");
                    }
                });
            }
            return (*ids).clone();
        }
    }
    match refresh_bot_guilds(st, !fresh).await {
        Ok(ids) => ids,
        Err(_) => st
            .bot_guilds
            .recent(std::time::Instant::now(), crate::bot_guilds::FALLBACK_FOR)
            .map(|ids| (*ids).clone())
            .unwrap_or_default(),
    }
}

/// Walk the bot's server list now, and keep the answer (shared cache + the
/// in-process snapshot). `use_cache` lets a caller that queued behind another
/// walk take that walk's answer instead of starting its own; the Top.gg count
/// and an explicit refresh pass `false`. A failure is returned, never folded
/// into an empty set: the count is published, and absence reads as "not here".
pub(crate) async fn refresh_bot_guilds(
    st: &AppState,
    use_cache: bool,
) -> Result<HashSet<String>, AppError> {
    // A *single global* key paginating the tight `/users/@me/guilds` bot route:
    // without coalescing, every user whose `botguilds` cache lapsed at once
    // re-paginates it in parallel — the classic shared-key stampede. The gate
    // makes the whole fleet of misses share one pagination, and keeps the
    // Top.gg poster's walk from running beside a picker's.
    let _gate = st.flight.acquire(BOT_GUILDS_KEY).await;
    if use_cache {
        if let Some(ids) = cached_bot_guilds(st).await {
            return Ok(ids);
        }
    }
    let ids = st.discord.bot_guild_ids().await?;
    if let Ok(val) = serde_json::to_value(&ids) {
        st.cache
            .put(BOT_GUILDS_KEY.to_string(), Arc::new(val))
            .await;
    }
    let ids: HashSet<String> = ids.into_iter().collect();
    st.bot_guilds
        .store(Arc::new(ids.clone()), std::time::Instant::now());
    Ok(ids)
}

// ── Cached guild reads ─────────────────────────────────────────────────────

async fn fetch_roles(st: &AppState, guild: &str, fresh: bool) -> Result<Arc<Value>, AppError> {
    let key = format!("roles:{guild}");
    cached_or_fetch(st, &key, fresh, || st.discord.roles(guild)).await
}

pub(crate) async fn fetch_channels(
    st: &AppState,
    guild: &str,
    fresh: bool,
) -> Result<Arc<Value>, AppError> {
    let key = format!("channels:{guild}");
    cached_or_fetch(st, &key, fresh, || st.discord.channels(guild)).await
}

async fn fetch_emojis(st: &AppState, guild: &str, fresh: bool) -> Result<Arc<Value>, AppError> {
    let key = format!("emojis:{guild}");
    cached_or_fetch(st, &key, fresh, || st.discord.emojis(guild)).await
}

/// Serve `key` from cache, or fetch it from Discord once and cache the result —
/// with the fetch coalesced so a cold-cache burst (a reload, or many users right
/// after login) makes one Discord call, not one per caller. Flow: cache read
/// (unless `fresh`) → acquire the per-key gate → re-read the cache (a concurrent
/// leader may have just filled it) → fetch + cache. `fresh` skips both cache
/// reads so the manual "Refresh" still pulls live data, while concurrent passive
/// loads waiting on the same gate get that fresh value for free.
async fn cached_or_fetch<T, Fut>(
    st: &AppState,
    key: &str,
    fresh: bool,
    fetch: impl FnOnce() -> Fut,
) -> Result<Arc<Value>, AppError>
where
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T, AppError>>,
{
    if !fresh {
        if let Some(v) = st.cache.get(key).await {
            return Ok(v);
        }
    }
    let _gate = st.flight.acquire(key).await;
    if !fresh {
        if let Some(v) = st.cache.get(key).await {
            return Ok(v);
        }
    }
    let value = Arc::new(to_value(fetch().await?)?);
    st.cache.put(key.to_string(), Arc::clone(&value)).await;
    Ok(value)
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, AppError> {
    serde_json::to_value(v).map_err(|e| AppError::Internal(e.to_string()))
}

/// Serialise a `Value` directly to bytes for the response body.
fn value_response(value: &Value) -> Response {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::AppIdentity;

    // ── webhook creation gate ─────────────────────────────────────────────────

    /// Creating (or moving) a webhook needs Manage Webhooks *in the channel*,
    /// which an overwrite can take from someone holding it server-wide.
    #[test]
    fn a_webhook_is_added_only_where_the_member_may_manage_webhooks() {
        use crate::discord::{ChannelPermissions, ADMINISTRATOR, MANAGE_WEBHOOKS};
        const VIEW_CHANNEL: u64 = 1 << 10;
        const SEND_MESSAGES: u64 = 1 << 11;

        assert_eq!(
            webhook_add_refusal(&ChannelPermissions::Bits(MANAGE_WEBHOOKS | VIEW_CHANNEL)),
            None
        );
        assert_eq!(
            webhook_add_refusal(&ChannelPermissions::Bits(ADMINISTRATOR)),
            None
        );

        // Denied in this channel, or a channel they can't even see (implicit
        // masking turns that into no permissions at all).
        for bits in [VIEW_CHANNEL | SEND_MESSAGES, 0] {
            let (status, message) = webhook_add_refusal(&ChannelPermissions::Bits(bits)).unwrap();
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(
                message.contains("Manage Webhooks in that channel"),
                "{message}"
            );
        }
        let (status, _) = webhook_add_refusal(&ChannelPermissions::NotMember).unwrap();
        assert_eq!(status, StatusCode::FORBIDDEN);
        // The bot can't see the channel: a 4xx naming the fix, never a 5xx
        // (5xx is the paging channel, and this is the server's setup).
        let (status, message) = webhook_add_refusal(&ChannelPermissions::Unreachable).unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(message.contains("can't see it"), "{message}");
    }

    // ── thread picker ─────────────────────────────────────────────────────────

    fn thread(
        id: &str,
        parent: &str,
        kind: i64,
        last: Option<&str>,
        flags: u64,
    ) -> crate::discord::Thread {
        crate::discord::Thread {
            id: id.into(),
            name: Some(format!("t{id}")),
            kind,
            parent_id: Some(parent.into()),
            last_message_id: last.map(str::to_string),
            flags: Some(flags),
            thread_metadata: None,
        }
    }

    fn ids(items: &[ThreadItem]) -> Vec<&str> {
        items.iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn threads_are_this_channels_postable_ones_pinned_then_newest() {
        let active = [
            thread("100", "1", 11, Some("500"), 0),
            thread("101", "1", 11, Some("900"), 0),
            thread("102", "1", 11, Some("200"), CHANNEL_FLAG_PINNED),
            // Another channel's thread, a private thread, and a thread with no
            // messages yet (ordered by its own id).
            thread("103", "2", 11, Some("999"), 0),
            thread("104", "1", 12, Some("999"), 0),
            thread("700", "1", 10, None, 0),
        ];
        let items = channel_thread_items(&active, &[], "1");
        assert_eq!(ids(&items), ["102", "101", "700", "100"]);
        assert!(items[0].pinned);
        assert!(items.iter().all(|t| !t.archived));
    }

    #[test]
    fn archived_threads_follow_the_open_ones_once_each() {
        let active = [thread("100", "1", 11, Some("500"), 0)];
        let archived = [
            thread("90", "1", 11, Some("95"), 0),
            // Reopened between the two reads: shown once, as open.
            thread("100", "1", 11, Some("500"), 0),
            thread("80", "2", 11, Some("85"), 0),
        ];
        let items = channel_thread_items(&active, &archived, "1");
        assert_eq!(ids(&items), ["100", "90"]);
        assert!(!items[0].archived);
        assert!(items[1].archived);
    }

    // ── custom-app key binding ────────────────────────────────────────────────

    const APP_KEY: &str = "0be33a2dea127e2aa4c7f86b581b4bc1758bd80623f7f2a5f4f22ae33b9e0330";

    fn found(key: Option<&str>) -> AppLookup {
        AppLookup::Found(AppIdentity {
            name: Some("Their Bot".into()),
            verify_key: key.map(str::to_string),
        })
    }

    fn status_of(result: Result<(), AppError>) -> u16 {
        match result {
            Ok(()) => 200,
            Err(e) => e.into_response().status().as_u16(),
        }
    }

    #[test]
    fn only_the_key_discord_publishes_for_the_app_may_be_registered() {
        // The app's own key (Discord may send it in any case) is accepted…
        let upper = found(Some(&APP_KEY.to_ascii_uppercase()));
        assert_eq!(status_of(check_custom_app_key(APP_KEY, &upper)), 200);
        // …while a self-generated keypair's public half — the forgery: its
        // holder could sign interactions naming any server — is refused, as
        // is the identity point that verifies every signature.
        let forged = "1".repeat(64);
        assert_eq!(
            status_of(check_custom_app_key(&forged, &found(Some(APP_KEY)))),
            400
        );
        let identity = format!("01{}", "0".repeat(62));
        assert_eq!(
            status_of(check_custom_app_key(&identity, &found(Some(APP_KEY)))),
            400
        );
    }

    #[test]
    fn an_unconfirmable_key_is_refused_and_an_outage_never_pages() {
        // Nothing to compare against: refuse — never register on faith.
        assert_eq!(
            status_of(check_custom_app_key(APP_KEY, &AppLookup::Missing)),
            400
        );
        assert_eq!(status_of(check_custom_app_key(APP_KEY, &found(None))), 400);
        // Discord not answering is a 502 marked as Discord's, which logs at
        // warn instead of paging.
        let resp = check_custom_app_key(APP_KEY, &AppLookup::Unavailable)
            .unwrap_err()
            .into_response();
        assert_eq!(resp.status().as_u16(), 502);
        assert_eq!(
            resp.extensions().get::<crate::error::Fault>(),
            Some(&crate::error::Fault::Upstream)
        );
    }

    #[test]
    fn the_secret_lookup_only_fills_in_what_the_public_one_lacked() {
        let key = |l: AppLookup| l.verify_key();
        assert_eq!(
            key(prefer_lookup(AppLookup::Missing, found(Some(APP_KEY)))),
            Some(APP_KEY.into())
        );
        assert_eq!(
            key(prefer_lookup(found(Some(APP_KEY)), AppLookup::Missing)),
            Some(APP_KEY.into())
        );
        assert!(matches!(
            prefer_lookup(AppLookup::Missing, AppLookup::Unavailable),
            AppLookup::Unavailable
        ));
        assert!(matches!(
            prefer_lookup(AppLookup::Missing, AppLookup::Missing),
            AppLookup::Missing
        ));
    }

    // ── sanitize_echoed_media (component revival) ─────────────────────────────

    #[test]
    fn a_revived_tree_sends_back_no_resolved_media_fields() {
        let mut tree = json!([{ "type": 17, "components": [
            { "type": 9, "components": [{ "type": 10, "content": "hi" }],
              "accessory": { "type": 11, "media": {
                  "url": "https://cdn.discordapp.com/a.png", "proxy_url": "p",
                  "width": 10, "height": 10, "content_type": "image/png",
                  "attachment_id": "1", "placeholder": "x", "flags": 0, "id": "9" } } },
            { "type": 12, "items": [{ "media": { "url": "", "attachment_id": "2",
                  "loading_state": 2 } }] },
            { "type": 13, "file": { "url": "attachment://a.txt", "id": "3" } },
            { "type": 1, "components": [{ "type": 2, "custom_id": "b", "disabled": true }] }
        ]}]);
        sanitize_echoed_media(&mut tree);
        let section = &tree[0]["components"][0]["accessory"]["media"];
        assert_eq!(
            section,
            &json!({ "url": "https://cdn.discordapp.com/a.png" })
        );
        // No usable url: the upload reference is what's kept.
        let item = &tree[0]["components"][1]["items"][0]["media"];
        assert_eq!(item, &json!({ "attachment_id": "2" }));
        let file = &tree[0]["components"][2]["file"];
        assert_eq!(file, &json!({ "url": "attachment://a.txt" }));
        // Non-media components are untouched.
        assert_eq!(
            tree[0]["components"][3]["components"][0]["disabled"],
            json!(true)
        );
    }

    // ── guild lenses ──────────────────────────────────────────────────────────

    fn user_guild(id: &str, owner: bool, permissions: &str) -> crate::discord::UserGuild {
        crate::discord::UserGuild {
            id: id.into(),
            name: format!("g{id}"),
            icon: None,
            owner,
            permissions: permissions.into(),
        }
    }

    fn guild_ids(list: &[UsableGuild]) -> Vec<&str> {
        list.iter().map(|g| g.id.as_str()).collect()
    }

    /// The race this exists to end: a web boot mixes reads of both lenses, and a
    /// gate per lens sent two concurrent `/users/@me/guilds` under one token, so
    /// Discord 429'd whichever arrived second.
    #[test]
    fn both_lenses_of_a_user_share_one_gate() {
        assert_eq!(guilds_gate_key("42"), guilds_gate_key("42"));
        assert_ne!(guilds_gate_key("42"), guilds_gate_key("43"));
        // Under a key neither lens's cache entry uses, and which a guild-scoped
        // read's gate can't collide with.
        assert_ne!(guilds_gate_key("42"), GuildLens::Usable.key("42"));
        assert_ne!(guilds_gate_key("42"), GuildLens::Member.key("42"));
    }

    #[test]
    fn one_response_fills_both_lenses() {
        // 32 = Manage Server. Member keeps everything; Usable keeps what the
        // user may manage, while the read gate is on.
        let raw = vec![
            user_guild("1", true, "0"),
            user_guild("2", false, "32"),
            user_guild("3", false, "0"),
        ];
        let (usable, member) = guild_lenses(raw, true);
        assert_eq!(guild_ids(&usable), ["1", "2"]);
        assert_eq!(guild_ids(&member), ["1", "2", "3"]);
    }

    #[test]
    fn with_the_read_gate_off_the_lenses_are_the_same_list() {
        let raw = vec![user_guild("1", false, "0"), user_guild("2", true, "0")];
        let (usable, member) = guild_lenses(raw, false);
        assert_eq!(guild_ids(&usable), guild_ids(&member));
    }

    // ── could_have_expired (component revival gate) ──────────────────────────

    const DAY_MS: u64 = 86_400_000;

    /// A message id minted at `sent_ms` (Unix milliseconds).
    fn id_sent_at(sent_ms: u64) -> String {
        ((sent_ms - DISCORD_EPOCH_MS) << 22).to_string()
    }

    #[test]
    fn a_fresh_post_cannot_have_expired() {
        let now = 1_793_000_000_000;
        // The real case: Never Expire claimed seconds after the send, on a
        // message whose author disabled a button.
        assert!(!could_have_expired(&id_sent_at(now - 3_000), now, 7));
        assert!(!could_have_expired(
            &id_sent_at(now - 7 * DAY_MS + 1),
            now,
            7
        ));
    }

    #[test]
    fn a_message_past_the_ttl_may_have_expired() {
        let now = 1_793_000_000_000;
        assert!(could_have_expired(&id_sent_at(now - 7 * DAY_MS), now, 7));
        assert!(could_have_expired(&id_sent_at(now - 30 * DAY_MS), now, 7));
        // The window follows the deployment's TTL, not a constant.
        assert!(could_have_expired(&id_sent_at(now - 2 * DAY_MS), now, 1));
    }

    #[test]
    fn nothing_expires_on_a_deployment_with_no_ttl() {
        let now = 1_793_000_000_000;
        assert!(!could_have_expired(&id_sent_at(now - 400 * DAY_MS), now, 0));
    }

    #[test]
    fn an_unreadable_id_keeps_the_revive() {
        assert!(could_have_expired("not-a-snowflake", 1_793_000_000_000, 7));
    }

    // ── clear_disabled (component revival) ───────────────────────────────────

    #[test]
    fn clear_disabled_reenables_a_nested_v2_button() {
        // A Components-V2 tree: a container holding a text display + an action
        // row whose button the TTL gate disabled. The text display must survive.
        let mut tree = json!([
            { "type": 17, "components": [
                { "type": 10, "content": "Pick one" },
                { "type": 1, "components": [
                    { "type": 2, "style": 1, "label": "Go", "custom_id": "p:go", "disabled": true }
                ]}
            ]}
        ]);
        assert!(clear_disabled(&mut tree), "a disabled button is a change");
        assert_eq!(tree[0]["components"][0]["content"], "Pick one");
        let btn = &tree[0]["components"][1]["components"][0];
        assert_eq!(btn["disabled"], false);
        assert_eq!(btn["custom_id"], "p:go");
    }

    #[test]
    fn clear_disabled_handles_section_accessory_and_selects() {
        // A section's button lives under `accessory`, not `components`; a select
        // menu is interactive too (it carries a custom_id).
        let mut tree = json!([
            { "type": 9, "components": [{ "type": 10, "content": "row" }],
              "accessory": { "type": 2, "style": 2, "label": "x", "custom_id": "p:a", "disabled": true } },
            { "type": 1, "components": [
                { "type": 3, "custom_id": "p:sel", "disabled": true, "options": [] }
            ]}
        ]);
        assert!(clear_disabled(&mut tree));
        assert_eq!(tree[0]["accessory"]["disabled"], false);
        assert_eq!(tree[1]["components"][0]["disabled"], false);
    }

    #[test]
    fn clear_disabled_leaves_link_buttons_and_intentional_gaps_untouched() {
        // A link button has no custom_id, so it's never something the TTL gate
        // disabled — leave its (here absent) state alone. And a tree with nothing
        // disabled reports no change, so the caller skips the PATCH entirely.
        let mut tree = json!([
            { "type": 1, "components": [
                { "type": 2, "style": 5, "label": "Docs", "url": "https://x", "disabled": true },
                { "type": 2, "style": 1, "label": "Live", "custom_id": "p:live" }
            ]}
        ]);
        assert!(
            !clear_disabled(&mut tree),
            "no interactive disabled component"
        );
        // The link button keeps its (author-set) disabled; the live one is intact.
        assert_eq!(tree[0]["components"][0]["disabled"], true);
        assert_eq!(tree[0]["components"][1]["custom_id"], "p:live");
    }

    // ── constant_time_eq ─────────────────────────────────────────────────────

    #[test]
    fn constant_time_eq_matches_only_identical_bytes() {
        assert!(constant_time_eq(b"s3cret", b"s3cret"));
        assert!(!constant_time_eq(b"s3cret", b"s3creT"));
        assert!(!constant_time_eq(b"s3cret", b"s3cre")); // length differs
        assert!(constant_time_eq(b"", b""));
    }

    // ── scan_cached_guilds (per-request authorization lookup) ────────────────

    #[test]
    fn scan_finds_a_guild_and_decodes_only_that_entry() {
        let cached = json!([
            { "id": "1", "name": "Alpha", "icon": null, "can_manage_webhooks": false },
            { "id": "2", "name": "Beta", "icon": "h", "can_manage_webhooks": true },
        ]);
        let found = scan_cached_guilds(&cached, "2")
            .expect("valid list")
            .expect("guild present");
        assert_eq!(found.id, "2");
        assert_eq!(found.name, "Beta");
        assert_eq!(found.icon.as_deref(), Some("h"));
        assert!(found.can_manage_webhooks);
    }

    #[test]
    fn only_a_manager_may_make_manager_writes_whatever_the_read_policy() {
        let member = scan_cached_guilds(&json!([{ "id": "1", "name": "A", "icon": null }]), "1")
            .flatten()
            .expect("entry");
        // Cached before `can_manage` existed: decodes as not-a-manager…
        assert!(!member.can_manage);
        // …which, with the read gate on, the list itself already vouches for.
        assert!(may_manage(true, Some(&member)));
        // With the read gate off, any member is on the list: only a real
        // manager passes.
        assert!(!may_manage(false, Some(&member)));
        let manager = UsableGuild {
            can_manage: true,
            ..member
        };
        assert!(may_manage(false, Some(&manager)));
        assert!(!may_manage(true, None));
        assert!(!may_manage(false, None));
    }

    #[test]
    fn scan_treats_a_valid_list_without_the_guild_as_definitive() {
        // The cache is authoritative for its TTL: a present, well-formed list
        // that lacks the guild must deny without a Discord refetch.
        let cached = json!([{ "id": "1", "name": "Alpha", "icon": null }]);
        assert_eq!(
            scan_cached_guilds(&cached, "999").map(|g| g.is_none()),
            Some(true)
        );
    }

    #[test]
    fn scan_falls_through_on_unusable_cache_shapes() {
        // Not a list at all → refetch (mirrors the old whole-list parse failure).
        assert!(scan_cached_guilds(&json!({ "id": "1" }), "1").is_none());
        // The *matching* entry doesn't decode → refetch rather than mis-authorize.
        let broken = json!([{ "id": "1", "name": 42 }]);
        assert!(scan_cached_guilds(&broken, "1").is_none());
    }

    #[test]
    fn scan_skips_malformed_entries_it_is_not_looking_for() {
        // A foreign malformed element can't change whether the match exists.
        let cached = json!([
            "garbage",
            { "name": "no id" },
            { "id": "2", "name": "Beta", "icon": null },
        ]);
        let found = scan_cached_guilds(&cached, "2")
            .expect("valid enough")
            .expect("guild present");
        assert_eq!(found.name, "Beta");
    }

    #[test]
    fn scan_decodes_entries_cached_before_the_webhooks_bit_existed() {
        // `can_manage_webhooks` is `#[serde(default)]` so pre-field cache
        // entries still authorize plain membership (the bit defaults to false).
        let cached = json!([{ "id": "1", "name": "Alpha", "icon": null }]);
        let found = scan_cached_guilds(&cached, "1")
            .expect("valid list")
            .expect("guild present");
        assert!(!found.can_manage_webhooks);
    }

    // ── dispatcher re-dial ────────────────────────────────────────────────────

    /// Read one request (headers, then a `Content-Length` body) off a fake
    /// server's socket and return it. A fake must consume the request before
    /// answering: closing with unread bytes sends an RST, and the client then
    /// drops the response it already had (Windows, notably).
    fn read_request(sock: &mut std::net::TcpStream) -> String {
        use std::io::Read as _;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if sock.read(&mut byte).unwrap() == 0 {
                return String::from_utf8_lossy(&buf).into_owned();
            }
            buf.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&buf).to_lowercase();
        let len = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body).unwrap();
        buf.extend_from_slice(&body);
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// An address that refuses connections for as long as the socket is held:
    /// bound, not listening. A port that was merely let go can be handed to a
    /// parallel test's server, which then answers the dial.
    fn refusing_socket() -> (tokio::net::TcpSocket, std::net::SocketAddr) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }

    fn dispatcher_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(DISPATCHER_CONNECT_TIMEOUT)
            .build()
            .unwrap()
    }

    /// The 2026-10-22 page: a read landing while a deploy recreated the
    /// dispatcher was refused and answered 502. The same request must now wait
    /// out the restart — body intact, since a POST takes this path too.
    #[tokio::test]
    async fn a_dispatcher_restart_is_redialed_instead_of_failing() {
        use std::io::Write as _;
        let (socket, addr) = refusing_socket();
        let (tx, rx) = std::sync::mpsc::channel();
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            let l = {
                let _entered = runtime.enter();
                socket.listen(16).unwrap().into_std().unwrap()
            };
            l.set_nonblocking(false).unwrap();
            let (mut sock, _) = l.accept().unwrap();
            tx.send(read_request(&mut sock)).unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
            sock.shutdown(std::net::Shutdown::Both).ok();
        });
        let req = dispatcher_client()
            .post(format!("http://{addr}/permanent/1"))
            .json(&json!({ "message_id": "42" }));
        let resp = send_redialing(req, Duration::from_secs(4), Duration::from_millis(100))
            .await
            .expect("the restarted dispatcher answers");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let seen = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(seen.starts_with("POST /permanent/1 "), "{seen}");
        assert!(seen.ends_with(r#"{"message_id":"42"}"#), "{seen}");
    }

    /// A dispatcher that stays down still fails once the window closes — it is
    /// our own service, so that failure must keep paging, and say what failed
    /// without repeating the address.
    #[tokio::test]
    async fn a_dispatcher_that_stays_down_fails_when_the_window_closes() {
        let (_socket, addr) = refusing_socket();
        let started = std::time::Instant::now();
        let req = dispatcher_client().get(format!("http://{addr}/permanent/1"));
        let e = send_redialing(req, Duration::from_millis(600), Duration::from_millis(100))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(e.is_connect(), "{e}");
        // It kept dialing for (most of) the window, then gave up.
        assert!(elapsed >= Duration::from_millis(500), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        let err = dispatcher_unreachable(e);
        assert_eq!(err.fault(), crate::error::Fault::Ours);
        let msg = err.to_string();
        assert!(msg.contains("couldn't reach the dispatcher"), "{msg}");
        assert!(msg.to_lowercase().contains("connect"), "{msg}");
        assert!(
            !msg.contains("for url") && !msg.contains("127.0.0.1"),
            "{msg}"
        );
    }

    /// Only a dial is re-sent. A connection that died after the request was
    /// written may already have been acted on, so it fails on the first try.
    #[tokio::test]
    async fn a_request_that_reached_the_dispatcher_is_never_resent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for sock in l.incoming() {
                let mut sock = sock.unwrap();
                seen.fetch_add(1, Ordering::SeqCst);
                read_request(&mut sock);
                // Hang up without answering.
                sock.shutdown(std::net::Shutdown::Both).ok();
            }
        });
        let req = dispatcher_client()
            .post(format!("http://{addr}/permanent/1"))
            .json(&json!({ "message_id": "42" }));
        let e = send_redialing(req, Duration::from_secs(4), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(!e.is_connect(), "{e}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }
}

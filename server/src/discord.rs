//! Thin client over Discord's REST API.
//!
//! Two credentials are used, never mixed:
//!   - the **bot token** (`Authorization: Bot …`) to read a guild's roles,
//!     channels, and emojis. These reads are trimmed to the fields the builder
//!     needs and are funnelled through a semaphore so a traffic spike can't
//!     exceed Discord's global rate budget for the shared token.
//!   - a **user's OAuth access token** (`Authorization: Bearer …`) to identify
//!     the signed-in user and list *their* guilds, which is how we authorize a
//!     read (you can only see servers you belong to).
//!
//! None of this requires a running ("hosted") bot: these are stateless REST
//! reads. The bot behind `DISCORD_BOT_TOKEN` only needs to be a member of the
//! guild being read.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use reqwest::header::{AUTHORIZATION, RETRY_AFTER};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::dns;
use crate::error::{AppError, Fault};

const API_BASE: &str = "https://discord.com/api/v10";

/// How many times a `429`'d request is re-issued, and the longest `Retry-After`
/// we'll wait out before giving up. Discord's per-route limits clear in well
/// under a second, so a small budget absorbs the common transient case; capping
/// the wait means a genuine hard limit still surfaces promptly instead of
/// hanging the caller behind a held concurrency permit.
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(4);

/// The client-wide deadline, which reqwest applies to the **whole** exchange —
/// connect, request body, headers, response body. Ample for the JSON reads and
/// writes that make up almost every call here.
///
/// It is deliberately *not* ample for a call carrying uploaded files, because it
/// would then be bounding a transfer rather than a response: see
/// [`upload_timeout`].
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a dial to discord.com may take before it counts as failed. Without
/// it a black-holed SYN or a hanging resolver runs into the ten-second *total*
/// deadline and is reported as a plain timeout — `is_connect()` false — so it
/// would be filed as Discord's fault and never paged. A dial that fails is this
/// host unable to reach discord.com at all, which is ours to know about; with
/// this deadline reqwest reports the elapsed dial as a connect error. Generous:
/// a healthy dial (DNS + TCP + TLS) from the VPS takes well under a second.
///
/// The DNS lookup runs inside it, and the host's resolver chain stalls for four
/// seconds or more whenever an upstream query is dropped — which spent this
/// whole deadline and paged on 2026-09-13 as "operation timed out" while
/// Discord was perfectly reachable (see `crate::dns`). A stalled lookup now
/// hands over to the last good answer after [`DNS_FRESH_WAIT`], so what still
/// reaches this deadline is a dial that genuinely failed.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a fresh lookup of discord.com may run before the dial goes ahead on
/// the address from the last good one. A healthy lookup on the VPS answers in
/// under 30 ms (measured 2026-09-13: 4–29 ms through Docker's resolver, 13–23 ms
/// when systemd-resolved has to ask upstream); a stalled one runs four seconds or
/// more, because that is when Docker gives up on it. A second sits clear of both.
const DNS_FRESH_WAIT: Duration = Duration::from_secs(1);

/// How long a lookup may run when there is no earlier answer to fall back on (a
/// fresh process) before the dial fails. Inside [`CONNECT_TIMEOUT`], so the
/// failure is reported as DNS, naming the host, rather than as the connect
/// deadline's bare "operation timed out".
const DNS_DEADLINE: Duration = Duration::from_secs(4);

/// The oldest remembered answer that may stand in for a stalled lookup. RFC 8767
/// suggests one to three days. Any lookup that answers replaces it, so this only
/// bounds how long DNS may stay broken before dials start failing outright.
const DNS_MAX_STALE: Duration = Duration::from_secs(24 * 60 * 60);

const DNS_TIMING: dns::Timing = dns::Timing {
    fresh_wait: DNS_FRESH_WAIT,
    deadline: DNS_DEADLINE,
    max_stale: DNS_MAX_STALE,
};

const _: () = assert!(
    DNS_FRESH_WAIT.as_millis() < DNS_DEADLINE.as_millis()
        && DNS_DEADLINE.as_millis() < CONNECT_TIMEOUT.as_millis(),
    "each DNS deadline must end strictly inside the one waiting on it — otherwise \
     the connect timeout fires first and a DNS stall reads as 'operation timed out' again"
);

/// Deadline for a multipart call, which has to push the user's attachments to
/// Discord before Discord can answer. Because reqwest's timeout is a *total*
/// deadline, the flat [`REQUEST_TIMEOUT`] was silently a bandwidth requirement:
/// the two Activity upload routes accept **32 MiB** and are deliberately exempt
/// from the inbound request timeout ("a slow client legitimately spends a while
/// streaming a large attachment" — `untimed_routes` in main.rs), and the proxy
/// then gave itself ten seconds to forward those same bytes. Clearing that needs
/// ~27 Mbit/s sustained to Discord's ingest; the VPS usually manages it, which is
/// why this failed rarely rather than always — and when it did, the user's post
/// failed *and* the 502 paged the maintainer over a transfer that was merely slow.
///
/// So the deadline scales with what we're actually sending: the base allowance
/// for Discord to respond, plus time for the body at a deliberately pessimistic
/// floor rate. At 32 MiB that is ~42s — generous enough that only a genuinely
/// stuck transfer trips it, still bounded so a wedged upload can't be held open
/// forever.
const UPLOAD_MIN_RATE_BYTES_PER_SEC: u64 = 1024 * 1024;

fn upload_timeout(bytes: usize) -> Duration {
    REQUEST_TIMEOUT + Duration::from_secs(bytes as u64 / UPLOAD_MIN_RATE_BYTES_PER_SEC)
}

/// `MANAGE_GUILD` permission bit — held by admins/owners; our default gate for
/// "may this user read this server in a webhook-builder tool".
pub const MANAGE_GUILD: u64 = 0x20;

/// `ADMINISTRATOR` permission bit — implies every other permission, so it's the
/// catch-all when checking whether a user could do something in Discord itself.
pub const ADMINISTRATOR: u64 = 0x8;

/// `MANAGE_WEBHOOKS` permission bit (`1 << 29`). The Send/Restore webhook picker
/// mirrors Discord's own gating: only a user who holds this (or Administrator, or
/// is the owner) may see a guild's webhook tokens or create one, even though the
/// bot is what actually performs the calls.
pub const MANAGE_WEBHOOKS: u64 = 0x2000_0000;

pub struct Discord {
    http: Client,
    /// Prebuilt authorization value for every bot-token request. Constructing
    /// `"Bot {token}"` on each guild read copied the (long) secret into a fresh
    /// heap allocation on one of the hottest upstream paths.
    bot_auth: String,
    /// Caps concurrent bot-token calls to Discord (global rate-budget guard).
    bot_sem: Arc<Semaphore>,
    /// When the bot's `/users/@me/guilds` bucket next has room — see
    /// [`Discord::bot_guild_ids`].
    guilds_pace: BucketPacer,
}

/// Waits out a rate-limit bucket that Discord said is spent, before the next
/// request in it, instead of sending that request into a 429.
///
/// The longest wait it will impose is [`MAX_RETRY_WAIT`]: a bucket that resets
/// later than that is left to the 429 retry in [`send_with_retry`], which
/// already refuses to hold a caller for longer.
#[derive(Default)]
pub(crate) struct BucketPacer {
    not_before: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl BucketPacer {
    /// Sleep until the bucket has room again, if the last answer spent it.
    pub(crate) async fn ready(&self) {
        let until = *self.not_before.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(until) = until {
            tokio::time::sleep_until(until).await;
        }
    }

    /// Record what the last answer said about the bucket: `Some(wait)` when it
    /// spent the last slot ([`bucket_pause`]), `None` when room remains.
    pub(crate) fn note(&self, pause: Option<Duration>) {
        let until = pause.map(|p| tokio::time::Instant::now() + p.min(MAX_RETRY_WAIT));
        *self.not_before.lock().unwrap_or_else(|p| p.into_inner()) = until;
    }
}

/// Trimmed guild role. `color` is Discord's integer form; the frontend can
/// render it as `#rrggbb`. Extra fields from Discord are ignored on decode.
#[derive(Deserialize, Serialize)]
pub struct Role {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub color: i64,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub mentionable: bool,
    #[serde(default)]
    pub hoist: bool,
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub unicode_emoji: Option<String>,
}

/// Trimmed guild channel. `kind` is Discord's numeric channel `type`
/// (0 text, 2 voice, 4 category, …); the rename keeps the wire name `type`.
#[derive(Deserialize, Serialize)]
pub struct Channel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub position: Option<i64>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub nsfw: Option<bool>,
    /// Read for [`CHANNEL_OBFUSCATED`] only, and never passed on: the lists
    /// built from these go to the browser and the cache as they were.
    #[serde(default, skip_serializing)]
    pub flags: u64,
}

/// Channel flag `CHANNEL_OBFUSCATED` (2026-08-12): a channel the bot can't
/// view, sent with its name replaced by `___hidden___` and its overwrites
/// reduced to one `@everyone` deny. Discord sends these over the Gateway; from
/// 2026-11-16 `GET /guilds/{id}/channels` leaves such channels out instead.
/// The flag — never the name — is the documented test.
pub const CHANNEL_OBFUSCATED: u64 = 1 << 17;

/// Drop the channels the bot can't view. Today that's a no-op over HTTP (it
/// only omits them from 2026-11-16, and the Gateway is what obfuscates), but a
/// placeholder named `___hidden___` must never reach a channel picker, and the
/// channel-in-server checks must answer for a hidden channel the way they will
/// once Discord omits it: not one the bot can reach.
pub fn visible_channels(channels: Vec<Channel>) -> Vec<Channel> {
    channels
        .into_iter()
        .filter(|c| c.flags & CHANNEL_OBFUSCATED == 0)
        .collect()
}

/// A thread channel (a thread under a text/announcement channel, or a
/// forum/media post), trimmed to what the Send panel's thread picker shows.
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Thread {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Newest message's id — a snowflake, so it orders threads by activity.
    #[serde(default)]
    pub last_message_id: Option<String>,
    /// Channel flags; bit 1 (`PINNED`) marks a forum's pinned post.
    #[serde(default)]
    pub flags: Option<u64>,
    #[serde(default)]
    pub thread_metadata: Option<ThreadMetadata>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct ThreadMetadata {
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub locked: bool,
}

/// The shape both thread-list reads answer with (`members` is ignored).
#[derive(Deserialize, Default)]
pub struct ThreadList {
    #[serde(default)]
    pub threads: Vec<Thread>,
    /// Archived reads only: older threads exist past the requested page.
    #[serde(default)]
    pub has_more: bool,
}

/// Trimmed custom emoji. `id` + `name` are enough to build `<:name:id>` (or
/// `<a:name:id>` when `animated`).
#[derive(Deserialize, Serialize)]
pub struct Emoji {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub animated: bool,
    #[serde(default)]
    pub available: bool,
}

/// A guild/channel webhook as Discord returns it from the management endpoints
/// (`GET /guilds/{id}/webhooks`, `POST /channels/{id}/webhooks`, …). These calls
/// require the bot to hold `MANAGE_WEBHOOKS`, and the response carries fields a
/// plain token GET never exposes: the creating `user` and, for type-1 incoming
/// webhooks, the `token` itself. The handler decides what to forward to the
/// browser (see `routes::webhooks_list`). `kind` keeps the wire name `type`.
#[derive(Deserialize, Serialize)]
pub struct Webhook {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub application_id: Option<String>,
    /// Present only for type-1 (incoming) webhooks. The execute URL is
    /// `…/webhooks/{id}/{token}`; this is the credential the Manager can recover.
    #[serde(default)]
    pub token: Option<String>,
    /// The member who created the webhook — only included when the request held
    /// `MANAGE_WEBHOOKS`, so it's the one new bit of attribution the permission buys.
    #[serde(default)]
    pub user: Option<WebhookUser>,
}

/// A freshly created invite, as `POST /channels/{id}/invites` returns it (only
/// the fields the collaboration-link flow surfaces). See [`Discord::create_activity_invite`].
#[derive(Deserialize)]
pub struct InviteCreated {
    /// The invite code — the `discord.gg/{code}` slug.
    pub code: String,
    /// ISO-8601 expiry, or null for a never-expiring invite.
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// Trimmed creator object on a [`Webhook`]. `username`/`global_name` may both be
/// present; the handler prefers the global (display) name when building output.
#[derive(Deserialize, Serialize)]
pub struct WebhookUser {
    pub id: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub global_name: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
}

/// Discord's OAuth2 token response (only the fields we use).
///
/// On a `webhook.incoming` authorization the response also carries the freshly
/// created `webhook` (with its ready-to-use execute `url`); on a plain login it's
/// absent. We only read the `url` — the browser re-verifies it to fill in the
/// name/owner for recents.
#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub webhook: Option<IncomingWebhook>,
}

/// The webhook returned by a `webhook.incoming` token exchange. `url` is the
/// full execute URL (`…/webhooks/{id}/{token}`); `channel_id`/`guild_id` let us
/// best-effort resolve human names so same-named webhooks stay distinguishable.
/// `id`/`token` are the same credential split out — what the Activity connect
/// flow stores (sealed) so the proxy can post/edit through this webhook later.
#[derive(Deserialize)]
pub struct IncomingWebhook {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
}

/// The signed-in user, from `GET /users/@me`.
#[derive(Deserialize, Serialize, Clone)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
    #[serde(default)]
    pub global_name: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
}

/// `GET /oauth2/@me` — the authorization behind a user bearer token.
#[derive(Deserialize)]
pub struct CurrentAuthorization {
    pub application: AuthorizedApplication,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Present when the token carries the `identify` scope.
    #[serde(default)]
    pub user: Option<DiscordUser>,
}

/// The (partial) application a bearer token was issued to.
#[derive(Deserialize)]
pub struct AuthorizedApplication {
    pub id: String,
}

/// A live Discord Activity instance (`GET /applications/{app}/activity-instances/{id}`).
#[derive(Deserialize, Default, Debug, Clone)]
pub struct ActivityInstance {
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub location: Option<ActivityLocation>,
    /// The users currently in the instance.
    #[serde(default)]
    pub users: Vec<String>,
}

/// Where an Activity instance runs: `kind` `gc` (a guild channel) or `pc` (a
/// DM / group DM), with `id` the stable `gc-<guild>-<channel>` / `pc-<channel>`
/// context the instance id ends in.
#[derive(Deserialize, Default, Debug, Clone)]
pub struct ActivityLocation {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
}

/// A guild from the *user's* `GET /users/@me/guilds`. `permissions` is the
/// user's computed permission bitfield in that guild, as a decimal string.
#[derive(Deserialize)]
pub struct UserGuild {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub owner: bool,
    #[serde(default)]
    pub permissions: String,
}

impl UserGuild {
    /// Does the user own, or hold `MANAGE_GUILD` in, this guild?
    pub fn can_manage(&self) -> bool {
        if self.owner {
            return true;
        }
        self.permissions
            .parse::<u64>()
            .map(|p| p & MANAGE_GUILD != 0)
            .unwrap_or(false)
    }

    /// Could the user manage this guild's webhooks in Discord itself? Owner,
    /// Administrator, or the explicit `MANAGE_WEBHOOKS` bit. This is the gate
    /// for the Send/Restore webhook picker — the bot does the work, but we only
    /// reveal a guild's webhook tokens to someone who could already see them in
    /// Discord.
    pub fn can_manage_webhooks(&self) -> bool {
        if self.owner {
            return true;
        }
        self.permissions
            .parse::<u64>()
            .map(|p| p & ADMINISTRATOR != 0 || p & MANAGE_WEBHOOKS != 0)
            .unwrap_or(false)
    }

    /// Owner or Administrator: no channel overwrite can take a permission
    /// away from them, so a per-channel check could only ever say yes.
    pub fn overrides_channel_overwrites(&self) -> bool {
        self.owner
            || self
                .permissions
                .parse::<u64>()
                .is_ok_and(|p| p & ADMINISTRATOR != 0)
    }
}

/// What Discord answered about one member's permissions in one channel
/// (`GET /channels/{channel}/permissions/member/{user}`, 2026-10-30).
#[derive(Debug, PartialEq, Eq)]
pub enum ChannelPermissions {
    /// The member's computed bits there: roles, `@everyone` and the channel's
    /// overwrites, implicit masking applied (no View Channel ⇒ no permissions).
    Bits(u64),
    /// The user isn't a member of the channel's server (10007 Unknown Member,
    /// or 10013 Unknown User).
    NotMember,
    /// No such channel (10003), or one the bot can't view (403: Discord asks
    /// the caller to view the channel). From 2026-11-16 a bot can't tell the
    /// two apart, and neither can be posted into through it.
    Unreachable,
}

/// Classify a non-2xx answer to the channel-permissions read by its status
/// and Discord's JSON error `code`. `None` = anything else (a rate limit,
/// Discord's 5xx, our token), mapped by the ordinary bot-read rules.
pub(crate) fn classify_channel_permissions(
    status: u16,
    code: Option<u64>,
) -> Option<ChannelPermissions> {
    match (status, code) {
        (404, Some(10007 | 10013)) => Some(ChannelPermissions::NotMember),
        (404, Some(10003)) | (403, _) => Some(ChannelPermissions::Unreachable),
        _ => None,
    }
}

/// What Discord publishes about an application. `verify_key` is the public
/// half of the key Discord signs that app's interactions with — the only key
/// a registration may name for it.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct AppIdentity {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub verify_key: Option<String>,
}

impl AppIdentity {
    /// The verify key as the dispatcher stores keys: trimmed, lowercase hex.
    pub fn normalized_verify_key(&self) -> Option<String> {
        self.verify_key
            .as_deref()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
    }
}

/// Outcome of an application lookup. `Unavailable` (Discord didn't answer,
/// answered 5xx/429, or answered something unreadable) is kept apart from
/// `Missing` (Discord answered and had nothing for us) because only the
/// latter is worth asking the user to check what they typed.
#[derive(Debug)]
pub enum AppLookup {
    Found(AppIdentity),
    Missing,
    Unavailable,
}

impl AppLookup {
    /// The failure a non-success status stands for; `None` for a success.
    fn classify(status: reqwest::StatusCode) -> Option<AppLookup> {
        if status.is_success() {
            None
        } else if status.is_server_error() || status.as_u16() == 429 {
            Some(AppLookup::Unavailable)
        } else {
            Some(AppLookup::Missing)
        }
    }

    /// The app's verify key, when this lookup produced one.
    pub fn verify_key(&self) -> Option<String> {
        match self {
            AppLookup::Found(identity) => identity.normalized_verify_key(),
            _ => None,
        }
    }
}

/// What Discord said when asked whether one message still exists — read by
/// the message library's existence check (`library_verify.rs`), which removes
/// a posted entry only on an answer that can't mean anything but "deleted".
/// The split keeps every "couldn't tell" apart from every "no": a rate limit,
/// a 5xx, a dropped connection, a permission refusal and a bare 404 without
/// Discord's JSON error code all land in `Inconclusive`, never in a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageProbe {
    Exists,
    /// 404 `10008 Unknown Message` — no such message where we looked.
    UnknownMessage,
    /// 404 `10003 Unknown Channel` — the channel/thread we looked in doesn't
    /// exist (for a webhook read with `thread_id`, it may also be a thread
    /// outside the webhook's channel; the caller decides what that proves).
    UnknownChannel,
    /// 404 `10015 Unknown Webhook`, or a 401 on a webhook-token call (the
    /// token was reset): this credential can't answer any more. Says nothing
    /// about the message — a webhook's messages outlive the webhook.
    UnknownWebhook,
    Inconclusive,
}

/// A [`MessageProbe`] plus how long to wait before the next call in the same
/// rate-limit bucket: Discord's `X-RateLimit-Remaining: 0` with its
/// `X-RateLimit-Reset-After`. Pacing on that header (rather than on the 429
/// that follows ignoring it) keeps a sweep of one webhook's messages from
/// collecting 429s, which count toward Cloudflare's invalid-request ban on
/// the proxy's shared address.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    pub outcome: MessageProbe,
    pub pause: Option<Duration>,
}

/// Classify a message read's status + Discord's JSON error `code`. `bot` is
/// true for a bot-token read, where a 401 is our token, not a reset webhook.
pub(crate) fn classify_message_probe(status: u16, code: Option<u64>, bot: bool) -> MessageProbe {
    match (status, code) {
        (200..=299, _) => MessageProbe::Exists,
        (404, Some(10008)) => MessageProbe::UnknownMessage,
        (404, Some(10003)) => MessageProbe::UnknownChannel,
        (404, Some(10015)) if !bot => MessageProbe::UnknownWebhook,
        (401, _) if !bot => MessageProbe::UnknownWebhook,
        _ => MessageProbe::Inconclusive,
    }
}

/// The wait Discord asks for before the bucket's next request, when the one
/// just made spent its last slot. `None` while requests remain, or when the
/// headers are absent/garbled (the 429 retry in [`send_with_retry`] is then
/// the backstop).
pub(crate) fn bucket_pause(remaining: Option<&str>, reset_after: Option<&str>) -> Option<Duration> {
    if remaining?.trim() != "0" {
        return None;
    }
    parse_retry_after(reset_after?)
}

/// Read a message-existence answer off a response. The body is only read for
/// a 404 (for its error code), and never decoded into a message.
async fn probe_from(resp: reqwest::Response, bot: bool) -> Probe {
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let pause = bucket_pause(
        header("x-ratelimit-remaining").as_deref(),
        header("x-ratelimit-reset-after").as_deref(),
    );
    let status = resp.status().as_u16();
    let code = if status == 404 {
        resp.json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("code").and_then(Value::as_u64))
    } else {
        None
    };
    Probe {
        outcome: classify_message_probe(status, code, bot),
        pause,
    }
}

const INCONCLUSIVE: Probe = Probe {
    outcome: MessageProbe::Inconclusive,
    pause: None,
};

impl Discord {
    pub fn new(token: String, max_concurrency: usize) -> Self {
        let http = Client::builder()
            // Discord asks every API client to identify itself.
            .user_agent("DWEEB-Proxy/0.2 (+https://github.com/)")
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            // Dial the last good address when the host's DNS stalls.
            .dns_resolver(Arc::new(dns::ServeStaleResolver::system(DNS_TIMING)))
            .build()
            .expect("failed to build HTTP client");
        Discord {
            http,
            bot_auth: format!("Bot {token}"),
            bot_sem: Arc::new(Semaphore::new(max_concurrency.max(1))),
            guilds_pace: BucketPacer::default(),
        }
    }

    // ── Bot-token reads (rate-budget guarded) ──────────────────────────────

    pub async fn roles(&self, guild: &str) -> Result<Vec<Role>, AppError> {
        self.get_bot(&format!("/guilds/{guild}/roles")).await
    }

    /// The guild's channels **the bot can view**. From 2026-11-16 Discord
    /// omits every other channel from this read (a hidden staff channel is no
    /// longer listed, or reachable through DWEEB's bot); `visible_channels`
    /// already treats an obfuscated one that way.
    pub async fn channels(&self, guild: &str) -> Result<Vec<Channel>, AppError> {
        self.get_bot(&format!("/guilds/{guild}/channels"))
            .await
            .map(visible_channels)
    }

    /// A member's computed permissions in one channel, as Discord itself
    /// works them out (2026-10-30). Asked with the bot token, so DWEEB checks a
    /// channel-level permission with Discord's own arithmetic rather than a
    /// copy of it. Discord requires the *bot* to view the channel; when it
    /// can't, the answer is [`ChannelPermissions::Unreachable`].
    pub async fn channel_member_permissions(
        &self,
        channel: &str,
        user: &str,
    ) -> Result<ChannelPermissions, AppError> {
        let _permit = self
            .bot_sem
            .acquire()
            .await
            .map_err(|_| AppError::Internal("rate-limit semaphore closed".into()))?;
        let url = format!("{API_BASE}/channels/{channel}/permissions/member/{user}");
        let resp = send_with_retry(self.http.get(&url).header(AUTHORIZATION, &self.bot_auth))
            .await
            .map_err(transport_error)?;
        let status = resp.status();
        if status.is_success() {
            #[derive(Deserialize)]
            struct Answer {
                permissions: String,
            }
            let answer: Answer = resp
                .json()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e))?;
            return answer
                .permissions
                .parse::<u64>()
                .map(ChannelPermissions::Bits)
                .map_err(|_| {
                    AppError::Internal("Discord sent an unreadable permission bitfield".into())
                });
        }
        let retry_after = if status.as_u16() == 429 {
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<f64>().ok())
        } else {
            None
        };
        let body = resp.json::<Value>().await.ok();
        let code = body
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(Value::as_u64);
        if let Some(verdict) = classify_channel_permissions(status.as_u16(), code) {
            return Ok(verdict);
        }
        let message = body
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Discord returned an error")
            .to_string();
        Err(map_discord_error(status, message, retry_after, false))
    }

    pub async fn emojis(&self, guild: &str) -> Result<Vec<Emoji>, AppError> {
        self.get_bot(&format!("/guilds/{guild}/emojis")).await
    }

    /// `GET /guilds/{guild}/threads/active` — every unarchived thread in the
    /// server the bot can see, across all channels (Discord has no per-channel
    /// form of this read). Plain bot-read error mapping: the bot being absent
    /// is the same 404 the channel list answers.
    pub async fn active_threads(&self, guild: &str) -> Result<Vec<Thread>, AppError> {
        let list: ThreadList = self
            .get_bot(&format!("/guilds/{guild}/threads/active"))
            .await?;
        Ok(list.threads)
    }

    /// `GET /channels/{channel}/threads/archived/public` — the channel's most
    /// recently archived public threads (closed forum posts included), newest
    /// first. A webhook post unarchives its thread, so these stay valid
    /// destinations. Needs `READ_MESSAGE_HISTORY` on the channel, which the bot
    /// takes from the server's own roles rather than its invite, so a 403 is the
    /// server's setting and answers `Ok(None)` ("can't list them here") instead
    /// of an error — the active threads are still worth showing.
    pub async fn archived_public_threads(
        &self,
        channel: &str,
        limit: u32,
    ) -> Result<Option<ThreadList>, AppError> {
        let resp = self
            .send_bot(
                reqwest::Method::GET,
                &format!("/channels/{channel}/threads/archived/public?limit={limit}"),
                None,
                None,
            )
            .await?;
        let status = resp.status();
        if status.as_u16() == 403 {
            return Ok(None);
        }
        if !status.is_success() {
            let retry_after = if status.as_u16() == 429 {
                resp.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<f64>().ok())
            } else {
                None
            };
            return Err(map_discord_error(
                status,
                "reading archived threads".into(),
                retry_after,
                false,
            ));
        }
        resp.json::<ThreadList>()
            .await
            .map(Some)
            .map_err(|e| body_error("unexpected thread list from Discord", e))
    }

    // ── Webhook management (needs the bot to hold MANAGE_WEBHOOKS) ──────────
    //
    // Enumerate a guild's webhooks (the one call that hard-requires the bit),
    // create one in a channel, and rename/re-avatar/move or delete any of them —
    // the feed + inline management behind the Send/Restore picker. The writes
    // thread an optional audit-log reason; a 403 from any maps to an actionable
    // "re-add the bot" message (the permission bit isn't on the bot's role yet —
    // the server hasn't re-invited since the union was bumped).

    /// `GET /applications/{app}/activity-instances/{instance}` (bot auth): the
    /// live Activity instance Discord knows by that id — where it runs and who
    /// is in it. `Ok(None)` when Discord has no such instance for this app.
    pub async fn activity_instance(
        &self,
        application_id: &str,
        instance_id: &str,
    ) -> Result<Option<ActivityInstance>, AppError> {
        let resp = self
            .send_bot(
                reqwest::Method::GET,
                &format!("/applications/{application_id}/activity-instances/{instance_id}"),
                None,
                None,
            )
            .await?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(status_error(
                status.as_u16(),
                format!(
                    "Discord error {} reading an Activity instance",
                    status.as_u16()
                ),
            ));
        }
        resp.json::<ActivityInstance>()
            .await
            .map(Some)
            .map_err(|e| body_error("unexpected Activity instance from Discord", e))
    }

    /// Every webhook in a guild, across all its channels. The single Discord
    /// call that genuinely needs `MANAGE_WEBHOOKS`; the response includes each
    /// incoming webhook's token and its creator.
    ///
    /// Uses the webhook-flavoured error mapping (not the plain bot-read one):
    /// unlike roles/channels/emojis, a 403 here is the *bot* missing
    /// `MANAGE_WEBHOOKS`, which the user fixes by re-adding the bot. Surfacing it
    /// as an actionable 403 (rather than a generic 502) lets the picker offer the
    /// re-invite, matching what the create/modify/delete calls already do.
    pub async fn guild_webhooks(&self, guild: &str) -> Result<Vec<Webhook>, AppError> {
        let resp = self
            .send_bot(
                reqwest::Method::GET,
                &format!("/guilds/{guild}/webhooks"),
                None,
                None,
            )
            .await?;
        if resp.status().is_success() {
            return resp
                .json::<Vec<Webhook>>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        Err(webhook_error_from(resp).await)
    }

    /// Create an incoming webhook in a channel. `avatar` is an image data URI
    /// (`data:image/png;base64,…`) or None for Discord's default picture.
    pub async fn create_webhook(
        &self,
        channel_id: &str,
        name: &str,
        avatar: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Webhook, AppError> {
        let mut body = Map::new();
        body.insert("name".into(), Value::String(name.to_string()));
        if let Some(a) = avatar {
            body.insert("avatar".into(), Value::String(a.to_string()));
        }
        self.send_bot_json(
            reqwest::Method::POST,
            &format!("/channels/{channel_id}/webhooks"),
            Value::Object(body),
            reason,
        )
        .await
    }

    /// Create an **Activity invite** for a channel — an invite whose target is the
    /// embedded application (`target_type = 2`), so opening `discord.gg/{code}`
    /// drops whoever clicks it into that channel *with the app launched*. That
    /// shared instance is what lets several people co-edit in one Activity room; a
    /// bare `discord.com/activities/{id}` launch only ever opens a lone user's solo
    /// call. Powers the web app's "Collaborate in Discord". Discord accepts these
    /// invites in both text and voice channels (verified against the live API), so
    /// the caller doesn't pre-restrict the channel kind — an unsupported one comes
    /// back as Discord's own error.
    ///
    /// Needs the bot to hold **Create Instant Invite** in the channel (part of the
    /// shared invite permission union). `max_age` is seconds until the invite
    /// expires (Discord caps it at 604800; 0 = never). A 403 is specifically the
    /// missing permission — surfaced with a re-add-the-bot hint rather than the
    /// generic Manage-Webhooks message `webhook_error_from` gives.
    pub async fn create_activity_invite(
        &self,
        channel_id: &str,
        application_id: &str,
        max_age: u32,
        reason: Option<&str>,
    ) -> Result<InviteCreated, AppError> {
        let mut body = Map::new();
        body.insert("max_age".into(), Value::from(max_age));
        // Unlimited uses — a whole group joins the same instance. Not temporary:
        // a temporary member is kicked when they leave the voice channel, which
        // would evict collaborators mid-session.
        body.insert("max_uses".into(), Value::from(0));
        body.insert("temporary".into(), Value::from(false));
        body.insert("target_type".into(), Value::from(2));
        body.insert(
            "target_application_id".into(),
            Value::String(application_id.to_string()),
        );
        let resp = self
            .send_bot(
                reqwest::Method::POST,
                &format!("/channels/{channel_id}/invites"),
                Some(Value::Object(body)),
                reason,
            )
            .await?;
        if resp.status().is_success() {
            return resp
                .json::<InviteCreated>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        if resp.status().as_u16() == 403 {
            return Err(AppError::Status {
                status: StatusCode::FORBIDDEN,
                message: "DWEEB's bot can't create a collaboration link in that channel yet — it \
                          needs the Create Invite permission. Re-add the bot to this server \
                          (Account → Add to another server) to grant it, then try again."
                    .into(),
                retry_after: None,
            });
        }
        Err(webhook_error_from(resp).await)
    }

    /// Modify a webhook by id. `name` renames; `avatar` is `None` to leave it,
    /// `Some(Null)` to clear it, or `Some(String)` (a data URI) to set it;
    /// `channel_id` moves it to another channel.
    pub async fn modify_webhook(
        &self,
        webhook_id: &str,
        name: Option<&str>,
        avatar: Option<Value>,
        channel_id: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Webhook, AppError> {
        let mut body = Map::new();
        if let Some(n) = name {
            body.insert("name".into(), Value::String(n.to_string()));
        }
        if let Some(a) = avatar {
            body.insert("avatar".into(), a);
        }
        if let Some(c) = channel_id {
            body.insert("channel_id".into(), Value::String(c.to_string()));
        }
        self.send_bot_json(
            reqwest::Method::PATCH,
            &format!("/webhooks/{webhook_id}"),
            Value::Object(body),
            reason,
        )
        .await
    }

    /// Delete a webhook by id (204 on success).
    pub async fn delete_webhook(
        &self,
        webhook_id: &str,
        reason: Option<&str>,
    ) -> Result<(), AppError> {
        self.send_bot_unit(
            reqwest::Method::DELETE,
            &format!("/webhooks/{webhook_id}"),
            reason,
        )
        .await
    }

    // ── Webhook-message edits (webhook token; NOT the bot token) ────────────
    //
    // Editing a message a webhook authored needs only that webhook's own token
    // (`/webhooks/{id}/{token}/messages/{id}`) — the very credential DWEEB
    // already uses to *post*, never the bot token. Used to revive the
    // components the interactions dispatcher's TTL gate disabled, once a message
    // is granted a never-expire slot (see `routes::permanent_reenable`). No
    // `bot_sem` permit: a webhook token is a different credential on its own
    // rate-limit buckets, so it never draws on the shared bot budget.

    /// Fetch a webhook itself by id + token — no bot permission involved, the
    /// token is the credential. What the Activity's custom-bot path uses to
    /// learn the webhook's *current* channel before posting/editing through
    /// it. `Ok(None)` when Discord no longer honours the pair (the webhook was
    /// deleted, or the token rotated) — the signal to drop the stored
    /// credential and ask the user to reconnect.
    pub async fn webhook_by_token(
        &self,
        webhook_id: &str,
        token: &str,
    ) -> Result<Option<Webhook>, AppError> {
        let url = format!("{API_BASE}/webhooks/{webhook_id}/{token}");
        let resp = send_with_retry(self.http.get(&url))
            .await
            .map_err(transport_error)?;
        if resp.status().is_success() {
            return resp
                .json::<Webhook>()
                .await
                .map(Some)
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        if matches!(resp.status().as_u16(), 401 | 403 | 404) {
            return Ok(None);
        }
        Err(webhook_error_from(resp).await)
    }

    /// Delete a webhook by id + token — no bot permission involved. Used to
    /// clean up a webhook the Activity connect flow refuses (created in the
    /// wrong server), so nothing half-connected lingers. Best-effort at the
    /// call sites; a 404 (already gone) counts as done.
    pub async fn delete_webhook_by_token(
        &self,
        webhook_id: &str,
        token: &str,
    ) -> Result<(), AppError> {
        let url = format!("{API_BASE}/webhooks/{webhook_id}/{token}");
        let resp = send_with_retry(self.http.delete(&url))
            .await
            .map_err(transport_error)?;
        if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(webhook_error_from(resp).await)
    }

    /// Fetch a webhook's own message by id, with the webhook token. `Ok(None)`
    /// when this webhook didn't author it (404) — the signal to try the next
    /// candidate webhook in the channel; `Ok(Some(message))` on success.
    /// `thread_id` locates a message living in a thread (including a forum/
    /// media post, which IS a thread): Discord resolves webhook-message reads
    /// within the webhook's own channel unless the thread is named, so without
    /// it a thread message 404s even for its authoring webhook.
    pub async fn webhook_message(
        &self,
        webhook_id: &str,
        token: &str,
        message_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Option<Value>, AppError> {
        let mut url = format!("{API_BASE}/webhooks/{webhook_id}/{token}/messages/{message_id}");
        push_thread_param(&mut url, '?', thread_id)?;
        let resp = send_with_retry(self.http.get(&url))
            .await
            .map_err(transport_error)?;
        if resp.status().is_success() {
            return resp
                .json::<Value>()
                .await
                .map(Some)
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Err(webhook_error_from(resp).await)
    }

    /// Ask, with the webhook token, whether one of its messages still exists.
    /// Unlike [`Self::webhook_message`] this never fails: every transport or
    /// status problem is [`MessageProbe::Inconclusive`]. Note what an answer
    /// can mean — Discord resolves the read inside the webhook's *current*
    /// channel (or the named thread), so `UnknownMessage` from a webhook that
    /// has since moved channels says nothing about the message.
    pub async fn probe_webhook_message(
        &self,
        webhook_id: &str,
        token: &str,
        message_id: &str,
        thread_id: Option<&str>,
    ) -> Probe {
        let mut url = format!("{API_BASE}/webhooks/{webhook_id}/{token}/messages/{message_id}");
        if push_thread_param(&mut url, '?', thread_id).is_err() {
            return INCONCLUSIVE;
        }
        match send_with_retry(self.http.get(&url)).await {
            Ok(resp) => probe_from(resp, false).await,
            Err(_) => INCONCLUSIVE,
        }
    }

    /// Ask, with the bot token, whether a message exists in a channel or
    /// thread. Needs the bot to see the channel and read its history; a
    /// refusal is `Inconclusive`. Holds the bot rate-budget permit.
    pub async fn probe_channel_message(&self, channel_id: &str, message_id: &str) -> Probe {
        let Ok(_permit) = self.bot_sem.acquire().await else {
            return INCONCLUSIVE;
        };
        let req = self
            .http
            .get(format!(
                "{API_BASE}/channels/{channel_id}/messages/{message_id}"
            ))
            .header(AUTHORIZATION, self.bot_auth.as_str());
        match send_with_retry(req).await {
            Ok(resp) => probe_from(resp, true).await,
            Err(_) => INCONCLUSIVE,
        }
    }

    /// Edit a webhook's own message by id, with the webhook token. `body` is a
    /// partial edit (the caller sends `components`, plus `flags` for a V2
    /// message); fields left out — content, embeds, attachments — are untouched
    /// by Discord.
    pub async fn edit_webhook_message(
        &self,
        webhook_id: &str,
        token: &str,
        message_id: &str,
        body: Value,
    ) -> Result<(), AppError> {
        // `with_components=true` mirrors the execute path: it tells Discord to
        // process the `components` array in the edit (required for V2 component
        // edits, harmless for the re-enable path that only toggles `disabled`).
        let url = format!(
            "{API_BASE}/webhooks/{webhook_id}/{token}/messages/{message_id}?with_components=true"
        );
        let resp = send_with_retry(self.http.patch(&url).json(&body))
            .await
            .map_err(transport_error)?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(webhook_error_from(resp).await)
    }

    /// Post a message **through** an incoming webhook, with the webhook's own
    /// token (never the bot token — the same credential the browser posts with,
    /// on its own rate-limit buckets, so no `bot_sem` permit). `payload` is the
    /// full wire body the builder built (components + flags + username/avatar_url
    /// …). `?wait=true` makes Discord echo the created message back, so the caller
    /// can hand the browser a jump link. Used by the embedded Activity, which —
    /// unlike the web builder — can't POST to discord.com directly from inside
    /// Discord's sandboxed iframe, so the proxy posts on its behalf.
    pub async fn execute_webhook(
        &self,
        webhook_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, AppError> {
        let url =
            format!("{API_BASE}/webhooks/{webhook_id}/{token}?wait=true&with_components=true");
        let resp = send_with_retry(self.http.post(&url).json(payload))
            .await
            .map_err(transport_error)?;
        if resp.status().is_success() {
            return resp
                .json::<Value>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        Err(webhook_error_from(resp).await)
    }

    /// [`execute_webhook`], optionally into a thread of the webhook's channel.
    ///
    /// Discord executes a webhook in its own channel unless `thread_id` names a
    /// thread inside it, so a post meant for a thread that omits the parameter
    /// silently lands in the parent channel — visible to everyone, in the wrong
    /// place, and not something an edit can move.
    pub async fn execute_webhook_in_thread(
        &self,
        webhook_id: &str,
        token: &str,
        payload: &Value,
        thread_id: Option<&str>,
    ) -> Result<Value, AppError> {
        let mut url =
            format!("{API_BASE}/webhooks/{webhook_id}/{token}?wait=true&with_components=true");
        push_thread_param(&mut url, '&', thread_id)?;
        let payload = for_thread_target(payload, thread_id.is_some());
        let resp = send_with_retry(self.http.post(&url).json(payload.as_ref()))
            .await
            .map_err(transport_error)?;
        if resp.status().is_success() {
            return resp
                .json::<Value>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        Err(webhook_error_from(resp).await)
    }

    /// [`execute_webhook`], but carrying uploaded files: the payload rides as a
    /// `payload_json` multipart field and each file as its `files[i]` part, the
    /// exact shape the web builder sends to Discord directly. The payload's
    /// `attachments` array (built by the browser) maps each part index to the
    /// `attachment://<filename>` references inside the components. Falls back to
    /// the plain JSON call when `files` is empty. Multipart bodies are streamed,
    /// so a 429 here is not retried (single shot) — acceptable for a user-clicked
    /// post, which surfaces the rate limit as a friendly error instead.
    pub async fn execute_webhook_with_files(
        &self,
        webhook_id: &str,
        token: &str,
        payload: &Value,
        files: Vec<UploadFile>,
        thread_id: Option<&str>,
    ) -> Result<Value, AppError> {
        if files.is_empty() {
            return match thread_id {
                Some(_) => {
                    self.execute_webhook_in_thread(webhook_id, token, payload, thread_id)
                        .await
                }
                None => self.execute_webhook(webhook_id, token, payload).await,
            };
        }
        let mut url =
            format!("{API_BASE}/webhooks/{webhook_id}/{token}?wait=true&with_components=true");
        push_thread_param(&mut url, '&', thread_id)?;
        let payload = for_thread_target(payload, thread_id.is_some());
        let payload = payload.as_ref();
        // Per-request deadline sized to the body — the client-wide one would be
        // bounding the upload rather than Discord's response. See `upload_timeout`.
        let deadline = upload_timeout(upload_bytes(&files));
        let resp = send_with_retry(
            self.http
                .post(&url)
                .timeout(deadline)
                .multipart(multipart_form(payload, files)),
        )
        .await
        .map_err(transport_error)?;
        if resp.status().is_success() {
            return resp
                .json::<Value>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        Err(webhook_error_from(resp).await)
    }

    /// [`edit_webhook_message`], but carrying uploaded files (multipart, same
    /// shape as [`Self::execute_webhook_with_files`]) and returning the updated
    /// message Discord echoes back — the caller records it so the library entry
    /// holds resolved CDN attachment URLs rather than dangling `attachment://`
    /// references. Handles the file-less case too (plain JSON PATCH), so the
    /// Activity edit path has one call for both. `thread_id` targets a message
    /// living in a thread — a forum/media post's messages need it or the PATCH
    /// 404s (same rule as [`Self::webhook_message`]).
    pub async fn edit_webhook_message_with_files(
        &self,
        webhook_id: &str,
        token: &str,
        message_id: &str,
        payload: &Value,
        files: Vec<UploadFile>,
        thread_id: Option<&str>,
    ) -> Result<Value, AppError> {
        let mut url = format!(
            "{API_BASE}/webhooks/{webhook_id}/{token}/messages/{message_id}?with_components=true"
        );
        push_thread_param(&mut url, '&', thread_id)?;
        let req = if files.is_empty() {
            self.http.patch(&url).json(payload)
        } else {
            // Body-sized deadline, as in `execute_webhook_with_files`.
            let deadline = upload_timeout(upload_bytes(&files));
            self.http
                .patch(&url)
                .timeout(deadline)
                .multipart(multipart_form(payload, files))
        };
        let resp = send_with_retry(req).await.map_err(transport_error)?;
        if resp.status().is_success() {
            return resp
                .json::<Value>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        Err(webhook_error_from(resp).await)
    }

    /// Post `payload` to a full incoming-webhook URL the proxy holds as config
    /// (e.g. `FEEDBACK_WEBHOOK_URL`), rather than an id+token pair resolved per
    /// channel. Used by the web and Activity feedback relays so the credential
    /// never ships to either browser surface.
    /// `?wait=true` makes Discord confirm the post (opening a forum thread) and
    /// surface a structured error instead of a fire-and-forget 204.
    pub async fn post_webhook_url(&self, url: &str, payload: &Value) -> Result<(), AppError> {
        // Respect any query already on the configured URL (e.g. `?thread_id=…`).
        let sep = if url.contains('?') { '&' } else { '?' };
        let full = format!("{url}{sep}wait=true");
        let resp = send_with_retry(self.http.post(&full).json(payload))
            .await
            // A reqwest transport error can include its request URL. Never put
            // that error in an API response: this URL contains the webhook token.
            .map_err(|e| {
                AppError::gateway(transport_fault(&e), "could not reach Discord's webhook API")
            })?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(configured_webhook_error_from(resp).await)
    }

    /// Best-effort channel name for a `webhook.incoming` webhook's channel, so
    /// the builder can label same-named webhooks by destination. Returns None if
    /// the bot can't see the channel (not in that guild) — no login required when
    /// it can. `None` on any error; never fails the caller.
    pub async fn channel_name(&self, channel_id: &str) -> Option<String> {
        #[derive(Deserialize)]
        struct Named {
            #[serde(default)]
            name: Option<String>,
        }
        self.get_bot::<Named>(&format!("/channels/{channel_id}"))
            .await
            .ok()
            .and_then(|c| c.name)
    }

    /// Best-effort guild name (same contract as `channel_name`).
    pub async fn guild_name(&self, guild_id: &str) -> Option<String> {
        #[derive(Deserialize)]
        struct Named {
            #[serde(default)]
            name: Option<String>,
        }
        self.get_bot::<Named>(&format!("/guilds/{guild_id}"))
            .await
            .ok()
            .and_then(|g| g.name)
    }

    /// What Discord publishes about an application, from
    /// `GET /applications/{id}/rpc` — an endpoint Discord serves without
    /// credentials, so it works for apps the DWEEB bot has no relationship
    /// with. A few (mostly ancient) apps 404 there despite existing, so
    /// [`AppLookup::Missing`] means "Discord had nothing for us here", not
    /// "no such app".
    pub async fn application_identity(&self, application_id: &str) -> AppLookup {
        let resp = match self
            .http
            .get(format!("{API_BASE}/applications/{application_id}/rpc"))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(_) => return AppLookup::Unavailable,
        };
        match AppLookup::classify(resp.status()) {
            Some(failed) => failed,
            None => match resp.json::<AppIdentity>().await {
                Ok(identity) => AppLookup::Found(identity),
                Err(_) => AppLookup::Unavailable,
            },
        }
    }

    /// The same identity through the app's own credentials: a
    /// client-credentials grant, then `GET /oauth2/@me`, whose response always
    /// carries the application object. Covers the apps the public lookup
    /// misses, for callers holding a client secret anyway — and the grant only
    /// succeeds when the secret belongs to `client_id`, so what comes back is
    /// that app's identity and no other's.
    pub async fn application_identity_via_secret(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> AppLookup {
        #[derive(Deserialize)]
        struct Grant {
            access_token: String,
        }
        #[derive(Deserialize)]
        struct OauthMe {
            application: AppIdentity,
        }
        let resp = match self
            .http
            .post(format!("{API_BASE}/oauth2/token"))
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("grant_type", "client_credentials"),
                ("scope", "identify"),
            ])
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(_) => return AppLookup::Unavailable,
        };
        if let Some(failed) = AppLookup::classify(resp.status()) {
            return failed;
        }
        let Ok(grant) = resp.json::<Grant>().await else {
            return AppLookup::Unavailable;
        };
        let resp = match self
            .http
            .get(format!("{API_BASE}/oauth2/@me"))
            .header(AUTHORIZATION, format!("Bearer {}", grant.access_token))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(_) => return AppLookup::Unavailable,
        };
        if let Some(failed) = AppLookup::classify(resp.status()) {
            return failed;
        }
        match resp.json::<OauthMe>().await {
            Ok(me) => AppLookup::Found(me.application),
            Err(_) => AppLookup::Unavailable,
        }
    }

    /// Best-effort: install the DWEEB application-command set on an app using
    /// its own credentials. Run for custom apps at registration so their bot
    /// gets the same right-click menus as the main app (the dispatcher
    /// answers them regardless of which app the interaction arrives under).
    /// `Err` says which step failed and how, for the log; callers never block
    /// on this.
    pub async fn install_commands_via_secret(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> Result<(), String> {
        self.put_commands_via_secret(client_id, client_secret, &command_set())
            .await
    }

    /// Best-effort: clear an app's command set when it is unregistered, so
    /// its context menus don't dangle once the dispatcher stops serving it.
    pub async fn clear_commands_via_secret(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> Result<(), String> {
        self.put_commands_via_secret(client_id, client_secret, &serde_json::json!([]))
            .await
    }

    /// PUT an app's full global command list using its own credentials: a
    /// client-credentials grant with the `applications.commands.update`
    /// scope, then `PUT /applications/{id}/commands` with the Bearer token —
    /// no bot token involved, exactly what the stored client secret allows.
    ///
    /// The error names the step and Discord's answer (status plus its OAuth
    /// error or JSON error code), never the secret or the token: about a third
    /// of these failed in November 2026 with nothing in the log to say why.
    async fn put_commands_via_secret(
        &self,
        client_id: &str,
        client_secret: &str,
        commands: &Value,
    ) -> Result<(), String> {
        #[derive(Deserialize)]
        struct Grant {
            access_token: String,
        }
        let resp = self
            .http
            .post(format!("{API_BASE}/oauth2/token"))
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("grant_type", "client_credentials"),
                ("scope", "applications.commands.update"),
            ])
            .send()
            .await
            .map_err(|e| format!("token grant: {}", describe(e)))?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "token grant: HTTP {status} {}",
                oauth_error_code(&body)
            ));
        }
        let grant = resp
            .json::<Grant>()
            .await
            .map_err(|e| format!("token grant: {}", describe(e)))?;
        let resp = self
            .http
            .put(format!("{API_BASE}/applications/{client_id}/commands"))
            .header(AUTHORIZATION, format!("Bearer {}", grant.access_token))
            .json(commands)
            .send()
            .await
            .map_err(|e| format!("command update: {}", describe(e)))?;
        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        let code = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("code").and_then(Value::as_u64));
        Err(match code {
            Some(code) => format!("command update: HTTP {status} code {code}"),
            None => format!("command update: HTTP {status}"),
        })
    }

    /// Every guild id the bot is a member of (paginated, 200 per page). Used to
    /// tell the user which of their servers are "ready" vs need the bot added.
    ///
    /// Each page waits for room in the route's bucket ([`BucketPacer`]). At 459
    /// servers a walk is four requests (three pages and the empty one that ends
    /// it), more than Discord's bucket for this route holds, so before pacing
    /// nearly every walk ran into a 429 and its ~1 s retry (the half-hourly
    /// Top.gg walk logged one or two every time in November 2026), and each 429
    /// also counts toward Cloudflare's invalid-request limit on our address.
    pub async fn bot_guild_ids(&self) -> Result<Vec<String>, AppError> {
        #[derive(Deserialize)]
        struct PartialGuild {
            id: String,
        }
        collect_guild_ids(|after| async move {
            let path = match after {
                Some(a) => format!("/users/@me/guilds?limit=200&after={a}"),
                None => "/users/@me/guilds?limit=200".to_string(),
            };
            self.guilds_pace.ready().await;
            let _permit = self
                .bot_sem
                .acquire()
                .await
                .map_err(|_| AppError::Internal("rate-limit semaphore closed".into()))?;
            let (page, pause) = self
                .get_json_paced::<Vec<PartialGuild>>(&path, &self.bot_auth, false)
                .await?;
            self.guilds_pace.note(pause);
            Ok(page.into_iter().map(|g| g.id).collect())
        })
        .await
    }

    /// Authenticated bot GET, decoded as `T`, with the concurrency permit held
    /// across the request.
    async fn get_bot<T: DeserializeOwned>(&self, path: &str) -> Result<T, AppError> {
        let _permit = self
            .bot_sem
            .acquire()
            .await
            .map_err(|_| AppError::Internal("rate-limit semaphore closed".into()))?;
        self.get_json(path, &self.bot_auth, false).await
    }

    /// Authenticated bot request carrying a JSON body, decoded as `T`. Holds the
    /// rate-budget permit across the call and threads an optional audit-log
    /// reason (so the action is attributable in the server's audit log). Used by
    /// the webhook create/modify calls; webhook-flavoured error mapping.
    async fn send_bot_json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Value,
        reason: Option<&str>,
    ) -> Result<T, AppError> {
        let resp = self.send_bot(method, path, Some(body), reason).await?;
        if resp.status().is_success() {
            return resp
                .json::<T>()
                .await
                .map_err(|e| body_error("unexpected response from Discord", e));
        }
        Err(webhook_error_from(resp).await)
    }

    /// Like `send_bot_json` but for calls that answer with no body (DELETE → 204).
    async fn send_bot_unit(
        &self,
        method: reqwest::Method,
        path: &str,
        reason: Option<&str>,
    ) -> Result<(), AppError> {
        let resp = self.send_bot(method, path, None, reason).await?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(webhook_error_from(resp).await)
    }

    /// Shared transport for the write helpers: acquire the permit, attach the
    /// bot auth + optional reason + optional JSON body, and return the raw
    /// response for the caller to interpret. Only transport failures map to an
    /// error here; HTTP status is the caller's to handle.
    async fn send_bot(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        reason: Option<&str>,
    ) -> Result<reqwest::Response, AppError> {
        let _permit = self
            .bot_sem
            .acquire()
            .await
            .map_err(|_| AppError::Internal("rate-limit semaphore closed".into()))?;
        let mut req = self
            .http
            .request(method, format!("{API_BASE}{path}"))
            .header(AUTHORIZATION, self.bot_auth.as_str());
        if let Some(r) = reason.map(audit_reason).filter(|r| !r.is_empty()) {
            req = req.header("X-Audit-Log-Reason", r);
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        send_with_retry(req).await.map_err(transport_error)
    }

    // ── OAuth + user-token calls ───────────────────────────────────────────

    /// Exchange an OAuth2 authorization `code` for a user access token.
    pub async fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
    ) -> Result<TokenResponse, AppError> {
        let resp = self
            .http
            .post(format!("{API_BASE}/oauth2/token"))
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
            ])
            .send()
            .await
            .map_err(transport_error)?;

        if resp.status().is_success() {
            return resp
                .json::<TokenResponse>()
                .await
                .map_err(|e| body_error("bad token response", e));
        }
        // A bad/expired code is the caller's problem, not ours. Which problem
        // goes to the log: a custom bot's wrong client secret (`invalid_client`)
        // and an expired code (`invalid_grant`) read the same to the user.
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        tracing::info!(
            status,
            oauth_error = oauth_error_code(&body),
            "Discord refused a code exchange"
        );
        Err(AppError::Unauthorized(
            "Discord rejected the login (the code may have expired). Try again.".into(),
        ))
    }

    /// Exchange an embedded-Activity authorization `code` for a user access
    /// token. Identical to [`exchange_code`] but omits `redirect_uri`: the
    /// Embedded App SDK's `authorize` command issues the code over RPC, not a
    /// browser redirect, so Discord neither expects nor accepts one here.
    pub async fn exchange_code_embedded(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
    ) -> Result<TokenResponse, AppError> {
        let resp = self
            .http
            .post(format!("{API_BASE}/oauth2/token"))
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("grant_type", "authorization_code"),
                ("code", code),
            ])
            .send()
            .await
            .map_err(transport_error)?;

        if resp.status().is_success() {
            return resp
                .json::<TokenResponse>()
                .await
                .map_err(|e| body_error("bad token response", e));
        }
        Err(AppError::Unauthorized(
            "Discord rejected the activity authorization (the code may have expired). Try again."
                .into(),
        ))
    }

    /// `GET /users/@me` with the user's bearer token.
    pub async fn current_user(&self, access_token: &str) -> Result<DiscordUser, AppError> {
        self.get_json("/users/@me", &format!("Bearer {access_token}"), true)
            .await
    }

    /// `GET /oauth2/@me` with a user's bearer token: which application the
    /// token was issued to, its scopes, and (with `identify`) the user. Unlike
    /// `/users/@me`, which answers for a token minted by ANY app, this names
    /// the app — what lets a bearer gate refuse another app's token.
    pub async fn current_authorization(
        &self,
        access_token: &str,
    ) -> Result<CurrentAuthorization, AppError> {
        self.get_json("/oauth2/@me", &format!("Bearer {access_token}"), true)
            .await
    }

    /// `GET /users/@me/guilds` with the user's bearer token.
    pub async fn current_user_guilds(
        &self,
        access_token: &str,
    ) -> Result<Vec<UserGuild>, AppError> {
        self.get_json("/users/@me/guilds", &format!("Bearer {access_token}"), true)
            .await
    }

    /// Issue an authenticated GET and decode the JSON body, mapping any non-2xx
    /// status onto a meaningful `AppError`. `bearer` selects how a 401 is read:
    /// for a user token it means the *session* is dead (re-login); for the bot
    /// token it's a server misconfiguration.
    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        auth: &str,
        bearer: bool,
    ) -> Result<T, AppError> {
        self.get_json_paced(path, auth, bearer)
            .await
            .map(|(value, _)| value)
    }

    /// [`Self::get_json`], also returning how long the route's bucket needs
    /// before its next request ([`bucket_pause`]) when this one spent it.
    async fn get_json_paced<T: DeserializeOwned>(
        &self,
        path: &str,
        auth: &str,
        bearer: bool,
    ) -> Result<(T, Option<Duration>), AppError> {
        let url = format!("{API_BASE}{path}");
        let resp = send_with_retry(self.http.get(&url).header(AUTHORIZATION, auth))
            .await
            .map_err(transport_error)?;

        let status = resp.status();
        if status.is_success() {
            let pause = bucket_pause(
                resp.headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|v| v.to_str().ok()),
                resp.headers()
                    .get("x-ratelimit-reset-after")
                    .and_then(|v| v.to_str().ok()),
            );
            return resp
                .json::<T>()
                .await
                .map(|value| (value, pause))
                .map_err(|e| body_error("unexpected response from Discord", e));
        }

        // On 429 Discord tells us how long to wait; surface it to the caller.
        let retry_after = if status.as_u16() == 429 {
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<f64>().ok())
        } else {
            None
        };

        let text = resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "Discord returned an error".to_string());

        Err(map_discord_error(status, message, retry_after, bearer))
    }
}

/// The fields of a webhook execute body that only *create* a forum/media post.
const POST_CREATE_FIELDS: [&str; 2] = ["thread_name", "applied_tags"];

/// The body to send when `into_thread`: a post into an existing thread can't
/// also start one, and Discord refuses the pair outright — 400 code 220002,
/// "Webhooks posted to forum channels cannot have both a thread_name and
/// thread_id" — so the create-only fields are left out. Borrowed unchanged when
/// there is nothing to drop.
pub(crate) fn for_thread_target(payload: &Value, into_thread: bool) -> std::borrow::Cow<'_, Value> {
    let has_create_fields = payload
        .as_object()
        .is_some_and(|o| POST_CREATE_FIELDS.iter().any(|k| o.contains_key(*k)));
    if !into_thread || !has_create_fields {
        return std::borrow::Cow::Borrowed(payload);
    }
    let mut owned = payload.clone();
    if let Some(o) = owned.as_object_mut() {
        for key in POST_CREATE_FIELDS {
            o.remove(key);
        }
    }
    std::borrow::Cow::Owned(owned)
}

/// The application-command set every DWEEB-served app carries: the
/// `/dashboard` slash command plus the right-click context-menu commands the
/// dispatcher answers inline (plugins/dispatcher/src/commands.rs). Mirrors
/// `scripts/register-commands.mjs` — the canonical copy, used for the main
/// app — change both together. Intentional divergence: the main app's
/// `/dashboard` is user-installable and DM-usable; custom apps keep it
/// guild-only here, since user-install needs each app's own portal opt-in and
/// a rejected registration would drop all their commands.
fn command_set() -> Value {
    const CHAT_INPUT: u8 = 1;
    const USER: u8 = 2;
    const MESSAGE: u8 = 3;
    const GUILD_INSTALL: u8 = 0;
    const GUILD_CONTEXT: u8 = 0;
    serde_json::json!([
        {
            "name": "dashboard",
            "description": "Get the link to the DWEEB dashboard.",
            "type": CHAT_INPUT,
            "integration_types": [GUILD_INSTALL],
            "contexts": [GUILD_CONTEXT],
        },
        {
            "name": "Edit in DWEEB",
            "type": MESSAGE,
            "integration_types": [GUILD_INSTALL],
            "contexts": [GUILD_CONTEXT],
        },
        {
            "name": "Export JSON",
            "type": MESSAGE,
            "integration_types": [GUILD_INSTALL],
            "contexts": [GUILD_CONTEXT],
        },
        {
            "name": "Message Info",
            "type": MESSAGE,
            "integration_types": [GUILD_INSTALL],
            "contexts": [GUILD_CONTEXT],
        },
        {
            "name": "Use as Webhook Identity",
            "type": USER,
            "integration_types": [GUILD_INSTALL],
            "contexts": [GUILD_CONTEXT],
        },
    ])
}

/// Issue a request, transparently retrying when Discord answers `429`: it sleeps
/// for the `Retry-After` Discord returns (bounded by [`MAX_RETRY_WAIT`], at most
/// [`MAX_RETRIES`] times), then re-sends. This is precisely the back-off Discord
/// asks clients to do — without it a brief rate limit (common right after a login
/// warms several cold caches at once) surfaces straight to the user as "Rate
/// limited by Discord". A request whose body can't be cloned is sent once,
/// un-retried. The final response (a success, or the last `429`/error) is returned
/// for the caller to interpret as before.
///
/// Note the caller may hold the bot concurrency permit across this, so a sleep
/// here also throttles the whole proxy while Discord is asking us to slow down —
/// the back-pressure that keeps a burst from compounding.
/// One uploaded file forwarded to Discord in a multipart webhook call.
/// `name` is the multipart part name (`files[0]`, `files[1]`, …) whose index
/// the payload's `attachments` array references — preserved verbatim from the
/// browser's request so the mapping can never drift in transit.
pub struct UploadFile {
    pub name: String,
    pub filename: String,
    /// The browser-reported MIME type; invalid/absent falls back to reqwest's
    /// default (`application/octet-stream`) rather than failing the post.
    pub content_type: Option<String>,
    pub bytes: axum::body::Bytes,
}

/// Total attachment bytes in an upload, for sizing the request deadline (see
/// [`upload_timeout`]). The multipart framing and `payload_json` add a little on
/// top, which the base allowance absorbs.
fn upload_bytes(files: &[UploadFile]) -> usize {
    files.iter().map(|f| f.bytes.len()).sum()
}

/// Walk the bot's guild list until Discord answers an **empty** page.
///
/// A short page is not the end of the list: `/users/@me/guilds?limit=200` can
/// answer fewer than 200 while more remain. Stopping at a short page froze the
/// logged server count at 198, then 199, for at least 18 days, with none of the
/// daily churn it has shown since, until it went 199 → 344 in one 30-minute tick
/// on 2026-10-21 with no deploy behind it. Until then about 145 servers read as
/// not having the bot, and Top.gg published the short number. Costs one extra
/// request per walk.
async fn collect_guild_ids<F, Fut>(mut fetch_page: F) -> Result<Vec<String>, AppError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<String>, AppError>>,
{
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    // Hard cap the loop so a pathological response can't spin forever.
    for _ in 0..50 {
        let page = fetch_page(after.take()).await?;
        let Some(last) = page.last() else { break };
        after = Some(last.clone());
        out.extend(page);
    }
    Ok(out)
}

/// A Discord API URL as a route shape for a log line: `/webhooks/:id/:id/messages/:id`.
///
/// Allow-list, not deny-list: this URL can carry a webhook token, and every log
/// line can end up in the alert channel. A segment survives only if it is a short
/// lowercase word, which no id or token is, and the query never does.
fn route_shape(url: &reqwest::Url) -> String {
    let is_word = |seg: &str| {
        seg.len() <= 24
            && !seg.is_empty()
            && seg
                .trim_start_matches('@')
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-')
    };
    url.path()
        .strip_prefix("/api/v10")
        .unwrap_or(url.path())
        .split('/')
        .filter(|seg| !seg.is_empty())
        .fold(String::new(), |mut shape, seg| {
            shape.push('/');
            shape.push_str(if is_word(seg) { seg } else { ":id" });
            shape
        })
}

/// A rate-limit header as text, `-` when Discord didn't send it.
fn rate_limit_header<'a>(resp: &'a reqwest::Response, name: &str) -> &'a str {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
}

/// Assemble Discord's multipart webhook body: `payload_json` + one part per
/// uploaded file.
fn multipart_form(payload: &Value, files: Vec<UploadFile>) -> reqwest::multipart::Form {
    let mut form = reqwest::multipart::Form::new().text("payload_json", payload.to_string());
    for f in files {
        // `Bytes` clones are refcounted, so building the part twice on an
        // invalid MIME type costs nothing.
        let part = || {
            reqwest::multipart::Part::stream(reqwest::Body::from(f.bytes.clone()))
                .file_name(f.filename.clone())
        };
        let part = match f.content_type.as_deref() {
            Some(ct) => part().mime_str(ct).unwrap_or_else(|_| part()),
            None => part(),
        };
        form = form.part(f.name, part);
    }
    form
}

async fn send_with_retry(
    req: reqwest::RequestBuilder,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut attempt = 0u32;
    loop {
        // `try_clone` only fails for a streaming body, which none of our calls
        // use (JSON or no body); fall back to a single shot if it ever does.
        let Some(this) = req.try_clone() else {
            return req.send().await;
        };
        let resp = this.send().await?;
        if resp.status().as_u16() != 429 || attempt >= MAX_RETRIES {
            return Ok(resp);
        }
        match retry_after(&resp) {
            Some(wait) if wait <= MAX_RETRY_WAIT => {
                attempt += 1;
                // The span names *our* route; these name Discord's, which is the
                // one that was limited. `scope` says whose budget it was: `user`
                // (this caller's), `global`, or `shared` (Discord's own resource).
                tracing::warn!(
                    attempt,
                    wait_ms = wait.as_millis() as u64,
                    route = %route_shape(resp.url()),
                    scope = rate_limit_header(&resp, "x-ratelimit-scope"),
                    bucket = rate_limit_header(&resp, "x-ratelimit-bucket"),
                    "Discord rate-limited the request; backing off and retrying"
                );
                tokio::time::sleep(wait).await;
            }
            // No hint, or a wait longer than we'll hold the caller for: surface
            // the 429 so it isn't blocked for ages on a hard limit.
            _ => return Ok(resp),
        }
    }
}

/// The `Retry-After` from a `429` response, if present and well-formed.
fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after)
}

/// Parse a `Retry-After` value (seconds, possibly fractional) into a duration,
/// with a little padding so we don't retry a hair early on rounding or clock
/// skew. `None` when it's missing, negative, or unparseable.
fn parse_retry_after(raw: &str) -> Option<Duration> {
    let secs = raw
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s >= 0.0)?;
    Some(Duration::from_secs_f64(secs) + Duration::from_millis(50))
}

/// Whose fault a transport-level failure reaching Discord is — see
/// `error::Fault`. A dial that fails — DNS with no earlier answer to fall back
/// on, refused, TLS, or [`CONNECT_TIMEOUT`] elapsing (reqwest reports that as
/// `is_connect()` too, which is the reason the deadline exists) — is this host
/// unable to reach discord.com at all: our network, or a Discord edge outage,
/// both rare and both worth a page. A lookup that merely stalls never gets here:
/// it dials the last good address instead (`crate::dns`). Anything
/// after a connection is Discord taking the request and running long or
/// dropping it: theirs, and the class behind every flat `latency=10002 ms` 502
/// that paged in late August 2026.
fn transport_fault(e: &reqwest::Error) -> Fault {
    if e.is_connect() || e.is_builder() {
        Fault::Ours
    } else {
        Fault::Upstream
    }
}

/// The most a reqwest error contributes to a message bound for a log line and a
/// JSON body.
const MAX_CAUSE_CHARS: usize = 300;

/// A reqwest error as one line that says what failed and never where.
///
/// reqwest's `Display` gets two things wrong for our purposes. It appends the
/// request URL — and eight of these calls are `…/webhooks/{id}/{token}`, so the
/// message would carry a sealed webhook token into the request span's `error`
/// field (which `dweeb-alerts` forwards to Discord) and into the 502 body:
/// `without_url` drops it. And it prints only the outermost kind ("error
/// sending request"), leaving the actual reason in the `source()` chain — the
/// unattributable sentence the dispatcher fixed on 2026-08-15 — so the chain is
/// flattened onto the end. Control characters become spaces so the log stays
/// one line, and the whole thing is clamped. The scheduled-post worker uses it
/// too: its POST goes to a webhook's execute URL, and its reason is stored.
pub(crate) fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut out = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    let mut out: String = out
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if out.chars().count() > MAX_CAUSE_CHARS {
        out = out.chars().take(MAX_CAUSE_CHARS).collect::<String>() + "…";
    }
    out
}

/// The `error` of an OAuth2 error body (RFC 6749 §5.2), for a log line:
/// `invalid_client` is a wrong client secret, `invalid_grant` an expired or
/// reused code (or a redirect URI that doesn't match the one the code was
/// issued for), `invalid_scope` an app that may not ask for that scope.
/// Allow-listed, so nothing but these fixed words can reach a log.
pub(crate) fn oauth_error_code(body: &str) -> &'static str {
    const CODES: [&str; 9] = [
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
        "access_denied",
        "server_error",
        "temporarily_unavailable",
    ];
    let error = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
    match error {
        Some(e) => CODES
            .into_iter()
            .find(|c| *c == e)
            .unwrap_or("unrecognised OAuth error"),
        None => "no OAuth error",
    }
}

/// A transport failure reaching Discord, as the `AppError` it pages (or not) as.
fn transport_error(e: reqwest::Error) -> AppError {
    let fault = transport_fault(&e);
    AppError::gateway(fault, format!("could not reach Discord: {}", describe(e)))
}

/// A 2xx from Discord whose body could not be read or decoded. `Response::json`
/// reports both a body that died mid-read and a body serde refuses under
/// `is_decode()`, so the split is by the error's source: only serde refusing
/// the shape is ours (Discord changed something, or we did). Everything else —
/// the connection closing early, a read timing out — is transport: theirs.
fn body_error(what: &str, e: reqwest::Error) -> AppError {
    let wrong_shape = std::error::Error::source(&e).is_some_and(|s| s.is::<serde_json::Error>());
    let fault = if wrong_shape {
        Fault::Ours
    } else {
        Fault::Upstream
    };
    AppError::gateway(fault, format!("{what}: {}", describe(e)))
}

/// An unhandled non-2xx status from Discord. Their 5xx is theirs; a 4xx we did
/// not expect means our request was wrong, and stays ours.
fn status_error(status: u16, message: String) -> AppError {
    let fault = if status >= 500 {
        Fault::Upstream
    } else {
        Fault::Ours
    };
    AppError::gateway(fault, message)
}

/// Translate Discord's status into something useful for the proxy's caller.
///
/// For **bot-token** reads: 401 means the proxy is misconfigured (bad token) —
/// that's our problem, surfaced as a paging 502. 403/404 (the bot isn't in that
/// guild) and 429 (rate limit) pass through as 4xx.
///
/// For **user-token** (bearer) calls a 401 means the user's session is expired
/// or revoked, so it surfaces as 401 to make the browser re-authenticate.
/// Append `thread_id` to a webhook URL whose query starts with `sep`. A thread
/// id is a snowflake, so anything else is refused rather than encoded: spliced
/// in raw, `1&wait=false` would switch off the echo and read a successful post
/// as a failure — and a retry would then post it twice.
fn push_thread_param(url: &mut String, sep: char, thread_id: Option<&str>) -> Result<(), AppError> {
    let Some(thread) = thread_id else {
        return Ok(());
    };
    if thread.is_empty() || thread.len() > 25 || !thread.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: "thread_id must be a Discord thread ID.".into(),
            retry_after: None,
        });
    }
    url.push(sep);
    url.push_str("thread_id=");
    url.push_str(thread);
    Ok(())
}

fn bot_not_in_guild() -> AppError {
    AppError::Status {
        status: StatusCode::NOT_FOUND,
        message: "Server not found — make sure the DWEEB bot has been added to it.".into(),
        retry_after: None,
    }
}

fn map_discord_error(
    status: StatusCode,
    message: String,
    retry_after: Option<f64>,
    bearer: bool,
) -> AppError {
    match status.as_u16() {
        401 if bearer => {
            AppError::Unauthorized("Your Discord session expired — sign in again.".into())
        }
        401 => {
            AppError::BadGateway("Discord rejected the bot token — check DISCORD_BOT_TOKEN".into())
        }
        // For a bot read, 403 (50001 Missing Access) means the bot isn't in that
        // server — guild metadata is readable by any member. Someone reaches it
        // by an ordinary action (restoring a message posted through a webhook of
        // a server DWEEB's bot was never added to, which `webhook.incoming`
        // allows), so it answers like the 404: a 4xx, never a page. A user
        // token's 403 has no such reading and keeps the generic arm.
        403 if !bearer => bot_not_in_guild(),
        404 => bot_not_in_guild(),
        429 => AppError::Status {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Rate limited by Discord — try again shortly.".into(),
            retry_after,
        },
        other => status_error(other, format!("Discord error {other}: {message}")),
    }
}

/// Map a non-success response from a webhook-management call onto an `AppError`.
///
/// Differs from `map_discord_error` in the 403 case: for these calls a 403 means
/// the *bot* doesn't hold `MANAGE_WEBHOOKS` in the guild — which the user can fix
/// by re-adding the bot now that the invite asks for it — so it surfaces as an
/// actionable 403 rather than a generic 502. 404 (webhook/channel gone) and 429
/// pass through with the right status.
async fn webhook_error_from(resp: reqwest::Response) -> AppError {
    let status = resp.status();
    let retry_after = if status.as_u16() == 429 {
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<f64>().ok())
    } else {
        None
    };
    let text = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Discord returned an error".to_string());

    match status.as_u16() {
        401 => AppError::BadGateway("Discord rejected the bot token — check DISCORD_BOT_TOKEN".into()),
        403 => AppError::Status {
            status: StatusCode::FORBIDDEN,
            message:
                "DWEEB's bot can't manage webhooks here yet — it needs the Manage Webhooks permission. \
                 Re-add the bot to this server (Account → Add to another server) to grant it, then try again."
                    .into(),
            retry_after: None,
        },
        404 => AppError::Status {
            status: StatusCode::NOT_FOUND,
            message: "That webhook or channel no longer exists on Discord.".into(),
            retry_after: None,
        },
        429 => AppError::Status {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Rate limited by Discord — try again shortly.".into(),
            retry_after,
        },
        400 => AppError::Status {
            status: StatusCode::BAD_REQUEST,
            message: format!("Discord rejected the request: {message}"),
            retry_after: None,
        },
        // 40005: an upload past the destination server's file-size limit. The
        // post/edit routes accept up to 32 MiB, Discord allows far less on an
        // unboosted server, so this is the user's file — not our fault, and 5xx
        // is the paging channel.
        413 => AppError::Status {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: "That file is larger than this server's Discord upload limit \
                      (20 MB per file unless the server is boosted)."
                .into(),
            retry_after: None,
        },
        other => status_error(other, format!("Discord error {other}: {message}")),
    }
}

/// A configured webhook is an internal delivery detail, unlike the guild
/// webhook-management calls above. Keep its failure response useful but generic:
/// neither the configured URL nor upstream diagnostics belong in an anonymous
/// API response, and bot-permission advice would be misleading here.
async fn configured_webhook_error_from(resp: reqwest::Response) -> AppError {
    let status = resp.status();
    let retry_after = if status.as_u16() == 429 {
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<f64>().ok())
    } else {
        None
    };

    if status.as_u16() != 429 {
        tracing::warn!(
            status = status.as_u16(),
            "configured Discord webhook rejected request"
        );
    }

    match status.as_u16() {
        429 => AppError::Status {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Feedback delivery is busy — try again shortly.".into(),
            retry_after,
        },
        400 => AppError::BadGateway("the feedback destination rejected the report".into()),
        401 | 403 | 404 => AppError::BadGateway("the feedback destination is unavailable".into()),
        other => status_error(other, format!("feedback delivery failed (Discord {other})")),
    }
}

/// Sanitise a string for the `X-Audit-Log-Reason` header: keep printable ASCII,
/// replace anything else with a space (the header is a latin-1 value and Discord
/// caps the reason at 512 chars), and trim to a safe length. Empty → empty,
/// which the caller drops so no header is sent.
fn audit_reason(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .take(400)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The channel-permissions read separates what the webhook gate must
    /// refuse with a reason of its own from the failures every bot read maps.
    #[test]
    fn channel_permission_answers_are_classified_by_status_and_code() {
        assert_eq!(
            classify_channel_permissions(404, Some(10007)),
            Some(ChannelPermissions::NotMember)
        );
        assert_eq!(
            classify_channel_permissions(404, Some(10013)),
            Some(ChannelPermissions::NotMember)
        );
        assert_eq!(
            classify_channel_permissions(404, Some(10003)),
            Some(ChannelPermissions::Unreachable)
        );
        // Discord requires the bot to view the channel: a 403 is "the bot
        // can't see it", whatever the code says.
        assert_eq!(
            classify_channel_permissions(403, Some(50001)),
            Some(ChannelPermissions::Unreachable)
        );
        assert_eq!(
            classify_channel_permissions(403, None),
            Some(ChannelPermissions::Unreachable)
        );
        // A bare 404 (no code — a route Discord doesn't know), a rate limit,
        // a 5xx and our own token all take the ordinary bot-read mapping.
        for (status, code) in [
            (404, None),
            (429, None),
            (500, None),
            (502, None),
            (401, Some(0)),
        ] {
            assert_eq!(classify_channel_permissions(status, code), None, "{status}");
        }
    }

    #[test]
    fn owners_and_administrators_override_channel_overwrites() {
        let g = |owner: bool, permissions: &str| UserGuild {
            id: "1".into(),
            name: "g".into(),
            icon: None,
            owner,
            permissions: permissions.into(),
        };
        assert!(g(true, "0").overrides_channel_overwrites());
        assert!(g(false, &ADMINISTRATOR.to_string()).overrides_channel_overwrites());
        // Manage Webhooks server-wide is exactly what an overwrite can deny.
        assert!(!g(false, &MANAGE_WEBHOOKS.to_string()).overrides_channel_overwrites());
        assert!(!g(false, "not a number").overrides_channel_overwrites());
    }

    #[test]
    fn an_obfuscated_channel_never_reaches_a_list() {
        let parse = |v: Value| serde_json::from_value::<Channel>(v).unwrap();
        let channels = vec![
            parse(
                serde_json::json!({ "id": "1", "type": 0, "name": "___hidden___", "flags": CHANNEL_OBFUSCATED }),
            ),
            // Any other flag keeps the channel (PINNED | REQUIRE_TAG here).
            parse(serde_json::json!({ "id": "2", "type": 15, "name": "help", "flags": 18 })),
            parse(serde_json::json!({ "id": "3", "type": 0, "name": "general" })),
        ];
        let kept = visible_channels(channels);
        let ids: Vec<&str> = kept.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["2", "3"]);
        // The flag is read, never passed on to the browser or the cache.
        let out = serde_json::to_value(&kept).unwrap();
        assert!(out[0].get("flags").is_none(), "{out}");
    }

    /// 2026-10-12: a post picked in the thread picker plus a leftover forum
    /// post title answered 400 code 220002 ("cannot have both a thread_name and
    /// thread_id"). Into a thread, the create-only fields never go out.
    #[test]
    fn a_post_into_a_thread_never_carries_the_fields_that_create_one() {
        let body = serde_json::json!({
            "flags": 32768,
            "thread_name": "Patch notes",
            "applied_tags": ["1"],
            "components": [],
        });
        let sent = for_thread_target(&body, true);
        assert!(sent.get("thread_name").is_none());
        assert!(sent.get("applied_tags").is_none());
        assert_eq!(sent.get("flags"), body.get("flags"));
        assert!(sent.get("components").is_some());
        // A new post keeps them — they are what starts it.
        assert_eq!(for_thread_target(&body, false).as_ref(), &body);
        // Nothing to drop: the body is passed through untouched (no clone).
        let plain = serde_json::json!({ "flags": 32768 });
        assert!(matches!(
            for_thread_target(&plain, true),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// The regression behind the 2026-08-11 502: reqwest's timeout is a *total*
    /// deadline, so a flat one applied to a multipart call is a bandwidth
    /// requirement in disguise. The upload routes accept 32 MiB and are exempt
    /// from the inbound timeout precisely because a big attachment takes a while
    /// to arrive — the forward to Discord has to be allowed the same courtesy.
    #[test]
    fn an_upload_deadline_covers_the_transfer_not_just_the_reply() {
        // The 32 MiB the two upload routes admit, at the pessimistic floor rate.
        let biggest = upload_timeout(32 * 1024 * 1024);
        assert!(
            biggest >= Duration::from_secs(40),
            "a full-size upload must not be held to the plain reply deadline \
             (got {biggest:?}, plain is {REQUEST_TIMEOUT:?})"
        );
        // …but still bounded: a stuck transfer can't hold the connection forever.
        assert!(
            biggest <= Duration::from_secs(60),
            "the deadline must stay a deadline (got {biggest:?})"
        );
        // It scales with the body rather than jumping to the cap, so a small
        // attachment still fails fast.
        assert!(upload_timeout(1024 * 1024) < upload_timeout(16 * 1024 * 1024));
        // A file-less call keeps the plain deadline exactly.
        assert_eq!(upload_timeout(0), REQUEST_TIMEOUT);
    }

    #[test]
    fn upload_bytes_totals_every_part() {
        let file = |n: &str, len: usize| UploadFile {
            name: n.into(),
            filename: format!("{n}.png"),
            content_type: None,
            bytes: axum::body::Bytes::from(vec![0u8; len]),
        };
        assert_eq!(upload_bytes(&[]), 0);
        assert_eq!(
            upload_bytes(&[file("files[0]", 100), file("files[1]", 923)]),
            1023
        );
    }

    #[test]
    fn only_discords_own_error_codes_classify_a_message_as_missing() {
        use MessageProbe::*;
        assert_eq!(classify_message_probe(200, None, false), Exists);
        assert_eq!(
            classify_message_probe(404, Some(10008), false),
            UnknownMessage
        );
        assert_eq!(
            classify_message_probe(404, Some(10008), true),
            UnknownMessage
        );
        assert_eq!(
            classify_message_probe(404, Some(10003), true),
            UnknownChannel
        );
        assert_eq!(
            classify_message_probe(404, Some(10015), false),
            UnknownWebhook
        );
        assert_eq!(
            classify_message_probe(401, Some(50027), false),
            UnknownWebhook
        );
        // A bare 404 (an edge or proxy page, no JSON code) proves nothing.
        assert_eq!(classify_message_probe(404, None, false), Inconclusive);
        // The bot's own 401 is our token, never a verdict about a webhook.
        assert_eq!(classify_message_probe(401, None, true), Inconclusive);
        assert_eq!(classify_message_probe(404, Some(10015), true), Inconclusive);
        for status in [400, 403, 429, 500, 502, 503] {
            assert_eq!(
                classify_message_probe(status, Some(10008), false),
                Inconclusive
            );
            assert_eq!(
                classify_message_probe(status, Some(10008), true),
                Inconclusive
            );
        }
    }

    #[test]
    fn a_spent_bucket_pauses_for_its_reset() {
        assert_eq!(
            bucket_pause(Some("0"), Some("1.5")),
            Some(Duration::from_millis(1550))
        );
        assert_eq!(bucket_pause(Some("3"), Some("1.5")), None);
        assert_eq!(bucket_pause(None, Some("1.5")), None);
        assert_eq!(bucket_pause(Some("0"), None), None);
        assert_eq!(bucket_pause(Some("0"), Some("soon")), None);
    }

    /// A failed code exchange or grant names Discord's reason in the log, and
    /// only ever as one of the fixed RFC 6749 words.
    #[test]
    fn an_oauth_refusal_is_named_by_its_fixed_error_word() {
        assert_eq!(
            oauth_error_code(r#"{"error": "invalid_client"}"#),
            "invalid_client"
        );
        assert_eq!(
            oauth_error_code(
                r#"{"error": "invalid_grant", "error_description": "Invalid \"code\" in request."}"#
            ),
            "invalid_grant"
        );
        assert_eq!(
            oauth_error_code(r#"{"error": "x\nINFO forged line"}"#),
            "unrecognised OAuth error"
        );
        assert_eq!(oauth_error_code("<html>busy</html>"), "no OAuth error");
        assert_eq!(oauth_error_code(""), "no OAuth error");
    }

    /// The guild walk's next page waits out a bucket the last page spent,
    /// rather than going out into a 429.
    #[tokio::test(start_paused = true)]
    async fn a_spent_bucket_holds_the_next_request_until_it_resets() {
        let pacer = BucketPacer::default();
        let start = tokio::time::Instant::now();
        pacer.ready().await;
        assert_eq!(start.elapsed(), Duration::ZERO, "a fresh bucket has room");

        pacer.note(Some(Duration::from_millis(1050)));
        pacer.ready().await;
        assert_eq!(start.elapsed(), Duration::from_millis(1050));

        // Room left after that request: the next one goes straight out.
        pacer.note(None);
        let before = tokio::time::Instant::now();
        pacer.ready().await;
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    /// A bucket that resets far in the future is left to the 429 retry, which
    /// already refuses to hold a caller that long.
    #[tokio::test(start_paused = true)]
    async fn the_pacer_never_holds_a_request_longer_than_a_retry_would() {
        let pacer = BucketPacer::default();
        pacer.note(Some(Duration::from_secs(600)));
        let start = tokio::time::Instant::now();
        pacer.ready().await;
        assert_eq!(start.elapsed(), MAX_RETRY_WAIT);
    }

    #[test]
    fn parses_fractional_retry_after_with_padding() {
        // Discord's per-route limit hint is sub-second and fractional.
        let d = parse_retry_after("0.35").expect("parses");
        assert_eq!(d, Duration::from_millis(350) + Duration::from_millis(50));
        assert!(
            d <= MAX_RETRY_WAIT,
            "a sub-second hint is worth waiting out"
        );
    }

    #[test]
    fn parses_integer_and_zero() {
        assert_eq!(
            parse_retry_after(" 2 "),
            Some(Duration::from_secs(2) + Duration::from_millis(50))
        );
        assert_eq!(parse_retry_after("0"), Some(Duration::from_millis(50)));
    }

    #[test]
    fn rejects_garbage_and_negatives() {
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("NaN"), None);
    }

    #[test]
    fn a_long_hint_exceeds_the_wait_cap() {
        // A multi-second global limit shouldn't be slept off behind a permit;
        // the caller surfaces it instead (the `> MAX_RETRY_WAIT` branch).
        let d = parse_retry_after("30").expect("parses");
        assert!(d > MAX_RETRY_WAIT);
    }
}

#[cfg(test)]
mod guild_walk_tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn ids(from: usize, count: usize) -> Vec<String> {
        (from..from + count).map(|n| n.to_string()).collect()
    }

    /// Run the walk over canned pages; returns what it collected and the
    /// `after` cursor of every request it made.
    async fn walk(pages: Vec<Vec<String>>) -> (Vec<String>, Vec<Option<String>>) {
        let pages = Mutex::new(VecDeque::from(pages));
        let cursors = Mutex::new(Vec::new());
        let collected = collect_guild_ids(|after| {
            cursors.lock().unwrap().push(after);
            let page = pages.lock().unwrap().pop_front().unwrap_or_default();
            async move { Ok(page) }
        })
        .await;
        let Ok(collected) = collected else {
            panic!("no page failed");
        };
        (collected, cursors.into_inner().unwrap())
    }

    /// The production shape: Discord's first page came back at 199 with the
    /// rest of the list still behind it.
    #[tokio::test]
    async fn a_short_page_does_not_end_the_list() {
        let (collected, cursors) = walk(vec![ids(0, 199), ids(199, 150)]).await;
        assert_eq!(collected.len(), 349);
        assert_eq!(
            cursors[1].as_deref(),
            Some("198"),
            "continues after the last id"
        );
    }

    #[tokio::test]
    async fn the_walk_ends_on_an_empty_page() {
        let (collected, cursors) = walk(vec![ids(0, 200), ids(200, 200), vec![]]).await;
        assert_eq!(collected.len(), 400);
        assert_eq!(cursors.len(), 3);
    }

    #[tokio::test]
    async fn a_bot_in_no_servers_costs_one_request() {
        let (collected, cursors) = walk(vec![]).await;
        assert!(collected.is_empty());
        assert_eq!(cursors, [None]);
    }

    #[tokio::test]
    async fn a_failed_page_fails_the_walk_rather_than_returning_a_partial_list() {
        // Callers publish this list's length, and read absence as "bot not here".
        let mut calls = 0;
        let result = collect_guild_ids(|_| {
            calls += 1;
            let failed = calls == 2;
            async move {
                if failed {
                    Err(AppError::Internal("page 2".into()))
                } else {
                    Ok(ids(0, 200))
                }
            }
        })
        .await;
        assert!(result.is_err());
    }

    fn shape(url: &str) -> String {
        route_shape(&reqwest::Url::parse(url).unwrap())
    }

    #[test]
    fn a_route_shape_names_the_route() {
        assert_eq!(
            shape("https://discord.com/api/v10/users/@me/guilds?limit=200&after=123"),
            "/users/@me/guilds"
        );
        assert_eq!(
            shape("https://discord.com/api/v10/guilds/1467220128176275519/audit-logs"),
            "/guilds/:id/audit-logs"
        );
    }

    /// Log lines reach the alert channel; a webhook URL's token is a credential.
    #[test]
    fn a_route_shape_never_carries_a_webhook_token() {
        let token = "aB3_dE-fGhIjKlMnOpQrStUvWxYz0123456789aB3dEfGhIjKlMnOpQrStUvWxYz01";
        // And the worst shape one could take: nothing but lowercase letters.
        let lower = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl";
        for t in [token, lower] {
            let url = format!(
                "https://discord.com/api/v10/webhooks/1511769679096447016/{t}/messages/1?wait=true&thread_id=9"
            );
            assert_eq!(shape(&url), "/webhooks/:id/:id/messages/:id");
        }
    }
}

#[cfg(test)]
mod fault_tests {
    use super::*;

    use axum::response::IntoResponse;

    /// Discord's own 5xx is theirs and must not page; a 4xx we didn't handle is
    /// our request being wrong, and must. Our credential being rejected stays
    /// ours whatever else changes.
    #[test]
    fn discords_5xx_is_theirs_and_our_bad_request_is_ours() {
        assert_eq!(
            status_error(502, "Discord error 502".into()).fault(),
            Fault::Upstream
        );
        assert_eq!(status_error(503, "x".into()).fault(), Fault::Upstream);
        assert_eq!(status_error(400, "x".into()).fault(), Fault::Ours);
        assert_eq!(
            map_discord_error(StatusCode::BAD_GATEWAY, "x".into(), None, false).fault(),
            Fault::Upstream
        );
        assert_eq!(
            map_discord_error(StatusCode::UNAUTHORIZED, "x".into(), None, false).fault(),
            Fault::Ours
        );
        // The caller-facing contract is untouched: still a 502, still the message.
        let resp = status_error(502, "Discord error 502: Discord returned an error".into())
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    /// Restoring a message from a server the bot was never added to reads that
    /// server's metadata with the bot token and gets 403. A user can do that by
    /// ordinary means, so it must be a 4xx — it used to be a paging 502.
    #[test]
    fn a_bot_read_of_a_server_without_the_bot_is_a_4xx() {
        let resp = map_discord_error(StatusCode::FORBIDDEN, "Missing Access".into(), None, false)
            .into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        // A user token's 403 has no such meaning and stays on the generic arm.
        let resp = map_discord_error(StatusCode::FORBIDDEN, "x".into(), None, true).into_response();
        assert!(resp.status().is_server_error());
    }

    #[test]
    fn a_thread_id_is_a_snowflake_or_refused_never_spliced_raw() {
        let mut url = String::from("https://discord.test/webhooks/1/t?wait=true");
        assert!(push_thread_param(&mut url, '&', Some("123456789012345678")).is_ok());
        assert!(url.ends_with("?wait=true&thread_id=123456789012345678"));
        for bad in ["1&wait=false", "", "12 3", "1".repeat(26).as_str()] {
            let mut url = String::from("https://discord.test/x?wait=true");
            let Err(err) = push_thread_param(&mut url, '&', Some(bad)) else {
                panic!("{bad:?} was accepted");
            };
            assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
            assert_eq!(url, "https://discord.test/x?wait=true");
        }
        let mut url = String::from("u");
        assert!(push_thread_param(&mut url, '?', None).is_ok());
        assert_eq!(url, "u");
    }

    /// An upload past the server's size limit is the user's file: a 413, not a
    /// paging 502.
    #[tokio::test]
    async fn an_oversized_upload_is_the_users_413_not_our_502() {
        let resp = reqwest::Response::from(
            axum::http::Response::builder()
                .status(413)
                .body(r#"{"message":"Request entity too large","code":40005}"#)
                .unwrap(),
        );
        let resp = webhook_error_from(resp).await.into_response();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// A fake server must consume the request before answering and closing:
    /// closing with unread bytes in the receive buffer sends an RST, and the
    /// client then discards the response it already had (Windows, notably).
    fn read_request(sock: &mut std::net::TcpStream) {
        use std::io::Read as _;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if sock.read(&mut byte).unwrap() == 0 {
                break;
            }
            buf.push(byte[0]);
        }
    }

    /// The message must say what failed and never where: eight of these URLs
    /// carry a webhook token, and the message lands in a log line that
    /// `dweeb-alerts` forwards to Discord.
    fn assert_says_what_not_where(msg: &str, what: &str) {
        assert!(
            msg.to_lowercase().contains(what),
            "expected the cause ({what}) in: {msg}"
        );
        assert!(
            !msg.contains("127.0.0.1") && !msg.contains("for url"),
            "leaks the request URL: {msg}"
        );
    }

    /// The transport split, pinned against real reqwest errors rather than our
    /// reading of its docs: a server that takes the request and never answers is
    /// theirs; a refused connection is ours; a 200 whose body is not the JSON we
    /// expect is ours; a 200 whose body is cut off mid-read is theirs. The last
    /// two both report `is_decode()` — the source is what tells them apart.
    #[tokio::test]
    async fn transport_and_body_faults_are_split_by_what_actually_failed() {
        use std::io::Write as _;
        use std::net::TcpListener;

        // Short deadline only for the deliberate stall. Everything else gets a
        // patient client: Windows reports a refused loopback connect only after
        // retransmitting the SYN (~1 s), and a total deadline that fires first
        // is reported as a plain timeout — the wrong verdict for the wrong reason.
        let quick = reqwest::Client::builder()
            .timeout(Duration::from_millis(400))
            .build()
            .unwrap();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .unwrap();

        // Accepts, then never answers → the total deadline fires → theirs.
        let stall = TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_addr = stall.local_addr().unwrap();
        std::thread::spawn(move || {
            let (sock, _) = stall.accept().unwrap();
            std::thread::sleep(Duration::from_secs(3));
            drop(sock);
        });
        let e = quick
            .get(format!("http://{stall_addr}/"))
            .send()
            .await
            .unwrap_err();
        assert!(e.is_timeout() && !e.is_connect(), "{e}");
        assert_eq!(transport_fault(&e), Fault::Upstream);
        let err = transport_error(e);
        assert_eq!(err.fault(), Fault::Upstream);
        assert_says_what_not_where(&err.to_string(), "timed out");

        // Nothing listening → refused at dial → ours (this host can't reach it).
        // Held, not let go: a freed port can go to a parallel test's server.
        let refusing = tokio::net::TcpSocket::new_v4().unwrap();
        refusing.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let refused_addr = refusing.local_addr().unwrap();
        let e = client
            .get(format!("http://{refused_addr}/"))
            .send()
            .await
            .unwrap_err();
        assert!(e.is_connect(), "{e}");
        assert_eq!(transport_fault(&e), Fault::Ours);
        let err = transport_error(e);
        assert_eq!(err.fault(), Fault::Ours);
        assert_says_what_not_where(&err.to_string(), "connect");

        // 200 whose body serde refuses → ours.
        let junk = TcpListener::bind("127.0.0.1:0").unwrap();
        let junk_addr = junk.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = junk.accept().unwrap();
            read_request(&mut sock);
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json",
            )
            .unwrap();
            sock.shutdown(std::net::Shutdown::Both).ok();
        });
        let e = client
            .get(format!("http://{junk_addr}/"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap_err();
        assert!(e.is_decode(), "{e}");
        let err = body_error("unexpected response from Discord", e);
        assert_eq!(err.fault(), Fault::Ours);
        assert_says_what_not_where(&err.to_string(), "expected");

        // 200 whose body is cut off before the promised length → transport → theirs.
        let cut = TcpListener::bind("127.0.0.1:0").unwrap();
        let cut_addr = cut.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = cut.accept().unwrap();
            read_request(&mut sock);
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"a\":",
            )
            .unwrap();
            sock.shutdown(std::net::Shutdown::Both).ok();
        });
        let e = client
            .get(format!("http://{cut_addr}/"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap_err();
        assert!(e.is_decode(), "{e}");
        let err = body_error("unexpected response from Discord", e);
        assert_eq!(err.fault(), Fault::Upstream);
        assert!(!err.to_string().contains("127.0.0.1"), "{err}");
    }

    /// A client that dials the way `Discord::new`'s does, over a scripted lookup,
    /// with every request dialling afresh — and so looking its host up afresh.
    fn client_over(lookup: dns::Lookup, timing: dns::Timing) -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_max_idle_per_host(0)
            .dns_resolver(Arc::new(dns::ServeStaleResolver::with_lookup(
                timing, lookup,
            )))
            .build()
            .unwrap()
    }

    const QUICK_DNS: dns::Timing = dns::Timing {
        fresh_wait: Duration::from_millis(100),
        deadline: Duration::from_millis(300),
        max_stale: Duration::from_secs(60),
    };

    /// The 2026-09-13 page end to end: Discord perfectly reachable, the lookup in
    /// front of it stalled. The dial goes ahead on the address the last good
    /// lookup gave, well inside the connect timeout that failed it that day.
    #[tokio::test]
    async fn a_dns_stall_dials_the_last_good_address() {
        use std::io::Write as _;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut sock, _) = server.accept().unwrap();
                read_request(&mut sock);
                sock.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .unwrap();
                sock.shutdown(std::net::Shutdown::Both).ok();
            }
        });

        let stalled = Arc::new(AtomicBool::new(false));
        let lookup: dns::Lookup = {
            let stalled = Arc::clone(&stalled);
            Arc::new(move |_host| -> dns::LookupFuture {
                let stall = stalled.load(Ordering::SeqCst);
                Box::pin(async move {
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], 0))])
                })
            })
        };
        let client = client_over(lookup, QUICK_DNS);
        let url = format!("http://discord.test:{port}/");

        assert_eq!(client.get(&url).send().await.unwrap().status(), 200);

        stalled.store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let resp = client
            .get(&url)
            .send()
            .await
            .expect("dials the remembered address");
        assert_eq!(resp.status(), 200);
        assert!(
            started.elapsed() < CONNECT_TIMEOUT,
            "took {:?}",
            started.elapsed()
        );
    }

    /// With nothing to fall back on — a fresh process — a stalled lookup still
    /// fails the dial and still pages: it is this host's resolver, ours. But the
    /// message now says it was DNS and names the host; on 2026-09-13 it read
    /// "operation timed out", which points at the network path or Discord instead.
    #[tokio::test]
    async fn a_cold_dns_stall_pages_as_ours_and_says_it_was_dns() {
        let lookup: dns::Lookup =
            Arc::new(|_host| -> dns::LookupFuture { Box::pin(std::future::pending()) });
        let client = client_over(lookup, QUICK_DNS);

        let e = client.get("http://discord.test/").send().await.unwrap_err();
        assert!(e.is_connect(), "{e}");
        assert_eq!(transport_fault(&e), Fault::Ours);
        let msg = transport_error(e).to_string();
        assert!(
            msg.contains("dns error: no answer for discord.test within 300ms"),
            "{msg}"
        );
        assert!(!msg.contains("operation timed out"), "{msg}");
    }
}

//! End-to-end flows against a fake Discord.
//!
//! The pure core is unit-tested where it lives. These drive the *real* router —
//! signed interactions in, REST calls out — against an in-process stand-in for
//! Discord's API that keeps just enough state (channels, overwrites, messages,
//! deferred-reply edits) to answer like the real one. They pin what only the
//! glue can get wrong: a double-click opening one ticket, a channel deleted by
//! hand releasing its opener, a failed close putting the ticket back, a full
//! category falling back to the top level, stale buttons doing nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use tokio::sync::OnceCell;

use crate::config::Config;
use crate::perms;
use crate::rest::Discord;
use crate::routes::AppState;
use crate::store::{Status, Store};

const GUILD: &str = "100000000000000001";
const CATEGORY: &str = "100000000000000002";
const LOG: &str = "100000000000000003";
const STAFF_ROLE: &str = "100000000000000004";
const BILLING_ROLE: &str = "100000000000000005";
const BILLING_CATEGORY: &str = "100000000000000006";
/// A text channel a thread-mode panel opens its threads in.
const SUPPORT: &str = "100000000000000007";
/// Another, for a topic's own threads.
const BILLING_DESK: &str = "100000000000000008";
/// An announcement channel: no private threads here.
const NEWS: &str = "100000000000000010";
const BOT: &str = "100000000000000900";
const OPENER: &str = "200000000000000001";
const STAFF: &str = "200000000000000002";
const STAFF_2: &str = "200000000000000003";
const MEMBER: &str = "200000000000000004";
const GUEST: &str = "200000000000000005";

// ── the fake Discord ─────────────────────────────────────────────────────────

#[derive(Default)]
struct World {
    next_id: u64,
    channels: HashMap<String, FakeChannel>,
    /// Every `PATCH @original`, by interaction token.
    originals: HashMap<String, Vec<Value>>,
    // Behaviour knobs.
    /// Creating a channel under this category answers "category full".
    full_category: Option<String>,
    /// Creating a channel under this category answers Missing Permissions.
    closed_category: Option<String>,
    /// Bits the bot doesn't hold server-wide: any overwrite naming one is
    /// refused, as Discord does.
    missing_bits: u64,
    /// Channel deletes are refused.
    refuse_delete: bool,
    /// How long a channel create takes.
    create_delay: Duration,
    /// Whether the app has the Message Content intent.
    message_content: bool,
    /// A message POST whose content contains this answers 500 — a Discord
    /// blip on exactly one step of a flow.
    fail_posts_containing: Option<String>,
    /// `/users/@me` answers 500.
    me_fails: bool,
    /// The first `PATCH @original` for each interaction token answers
    /// Unknown Message — the edit arriving before its own deferred reply.
    original_arrives_late: bool,
    /// How long a channel rename (`PATCH /channels/{id}`) takes — Discord's
    /// rename limit often makes it slow.
    rename_delay: Duration,
    /// How long reading a channel (`GET /channels/{id}`) takes.
    channel_read_delay: Duration,
    /// Every overwrite write for this target answers 500 — a Discord blip on
    /// exactly one member's change, however often it's retried.
    refuse_overwrite_for: Option<String>,
    /// Overwrite writes for this target answer 404 Unknown Member — the
    /// person has left the server.
    unknown_member: Option<String>,
    /// A message POST whose content contains this answers 400 Invalid Form
    /// Body — Discord refusing the message itself.
    reject_posts_containing: Option<String>,
    /// Creating a thread answers "Maximum number of active threads reached".
    thread_limit: bool,
    /// Interactions from a thread leave out its `thread_metadata`, so an
    /// archived thread is only found out when Discord refuses a call.
    hide_thread_metadata: bool,
    /// Starting a thread on a message answers Missing Permissions — the bot
    /// lacks Create Public Threads in that channel.
    refuse_public_threads: bool,
    /// Posting in a public thread answers Missing Permissions — the bot lacks
    /// Send Messages in Threads there.
    refuse_thread_posts: bool,
}

#[derive(Default, Clone)]
struct FakeChannel {
    name: String,
    /// Discord's channel type: 0 text (the default), 4 category,
    /// 5 announcement, 12 private thread.
    kind: u8,
    parent: Option<String>,
    overwrites: Vec<Value>,
    messages: Vec<FakeMessage>,
    deleted: bool,
    /// A thread's members.
    members: Vec<String>,
    archived: bool,
    locked: bool,
    /// What a thread was created with.
    invitable: Option<bool>,
    /// The message a public thread was started on.
    starter: Option<String>,
}

impl FakeChannel {
    /// A private ticket thread (12) or a public transcript thread (11).
    fn is_thread(&self) -> bool {
        matches!(self.kind, 11 | 12)
    }
}

/// Every piece of text a message shows: its `content`, and each Text
/// Display's inside its components.
fn shown_text(body: &Value) -> String {
    fn walk(v: &Value, out: &mut Vec<String>) {
        if let Some(text) = v.get("content").and_then(Value::as_str) {
            out.push(text.to_string());
        }
        for c in v
            .get("components")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    walk(body, &mut out);
    out.join("\n")
}

/// What Discord refuses in a Components V2 message: a `content` beside the
/// components, more than 40 components, more than 4000 characters of text
/// (UTF-16 units), or an empty Text Display.
fn bad_components_v2(body: &Value) -> bool {
    fn walk(v: &Value, count: &mut usize, texts: &mut Vec<String>) {
        for c in v
            .get("components")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            *count += 1;
            if let Some(text) = c.get("content").and_then(Value::as_str) {
                texts.push(text.to_string());
            }
            walk(c, count, texts);
        }
    }
    if body["flags"].as_u64().unwrap_or(0) & (1 << 15) == 0 {
        return false;
    }
    let (mut count, mut texts) = (0, Vec::new());
    walk(body, &mut count, &mut texts);
    let units: usize = texts.iter().map(|t| t.encode_utf16().count()).sum();
    body.get("content").is_some()
        || count > 40
        || units > 4000
        || texts.iter().any(|t| t.trim().is_empty())
}

fn archived_thread() -> Response {
    discord_error(
        400,
        json!({ "message": "Thread is archived", "code": 50083 }),
    )
}

#[derive(Default, Clone)]
struct FakeMessage {
    id: String,
    author: String,
    bot: bool,
    body: Value,
    /// A multipart upload's raw body (the transcript file lives in it).
    upload: Option<String>,
    edits: Vec<Value>,
}

type Shared = Arc<Mutex<World>>;

impl World {
    fn id(&mut self) -> String {
        self.next_id += 1;
        format!("{}", 700_000_000_000_000_000u64 + self.next_id)
    }

    fn live(&self) -> Vec<(&String, &FakeChannel)> {
        let mut v: Vec<_> = self
            .channels
            .iter()
            .filter(|(_, c)| !c.deleted && !c.name.starts_with("dm-"))
            .collect();
        v.sort_by_key(|(id, _)| (*id).clone());
        v
    }

    fn channel(&self, id: &str) -> &FakeChannel {
        self.channels.get(id).expect("no such channel")
    }

    /// The transcript thread started on a message in `channel`.
    fn transcript_thread(&self, channel: &str) -> Option<(&String, &FakeChannel)> {
        self.channels
            .iter()
            .find(|(_, c)| c.kind == 11 && c.parent.as_deref() == Some(channel))
    }

    /// Everything posted in a channel, in order.
    fn text_in(&self, channel: &str) -> String {
        self.channel(channel)
            .messages
            .iter()
            .map(|m| shown_text(&m.body))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The raw bodies of the files uploaded to a channel.
    fn uploads_in(&self, channel: &str) -> Vec<String> {
        self.channel(channel)
            .messages
            .iter()
            .filter_map(|m| m.upload.clone())
            .collect()
    }

    fn overwrite(&self, channel: &str, target: &str) -> Option<(u64, u64)> {
        self.channel(channel)
            .overwrites
            .iter()
            .find(|o| o["id"] == target)
            .map(|o| (bits(&o["allow"]), bits(&o["deny"])))
    }

    /// An overwrite in full — its type too: a role's overwrite swapped for a
    /// member's with the same bits is a different, broken thing.
    fn overwrite_full(&self, channel: &str, target: &str) -> Option<(u64, u64, u64)> {
        self.channel(channel)
            .overwrites
            .iter()
            .find(|o| o["id"] == target)
            .map(|o| {
                (
                    o["type"].as_u64().unwrap_or(99),
                    bits(&o["allow"]),
                    bits(&o["deny"]),
                )
            })
    }
}

fn bits(v: &Value) -> u64 {
    v.as_str().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn discord_error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

fn unknown_channel() -> Response {
    discord_error(404, json!({ "message": "Unknown Channel", "code": 10003 }))
}

fn missing_permissions() -> Response {
    discord_error(
        403,
        json!({ "message": "Missing Permissions", "code": 50013 }),
    )
}

async fn fake_discord(
    State(world): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let segs: Vec<String> = uri
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    // Delays are slept before the world is locked, so a slow call never holds
    // up the rest of the fake.
    let delay = {
        let w = world.lock().unwrap();
        match (method.as_str(), segs.as_slice()) {
            ("POST", ["guilds", _, "channels"]) => w.create_delay,
            ("PATCH", ["channels", _]) => w.rename_delay,
            ("GET", ["channels", _]) => w.channel_read_delay,
            _ => Duration::ZERO,
        }
    };
    // Only a real delay sleeps: even a zero sleep yields, and a few tests time
    // a deferred step against the store flipping status.
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }

    let mut w = world.lock().unwrap();
    if let ("PUT", ["channels", _, "permissions", target]) = (method.as_str(), segs.as_slice()) {
        if w.refuse_overwrite_for.as_deref() == Some(*target) {
            return discord_error(500, json!({ "message": "Internal Server Error" }));
        }
        if w.unknown_member.as_deref() == Some(*target) {
            return discord_error(404, json!({ "message": "Unknown Member", "code": 10007 }));
        }
    }
    match (method.as_str(), segs.as_slice()) {
        ("GET", ["users", "@me"]) => {
            if w.me_fails {
                return discord_error(500, json!({ "message": "Internal Server Error" }));
            }
            Json(json!({ "id": BOT, "username": "DWEEB" })).into_response()
        }
        ("GET", ["guilds", _, "channels"]) => {
            // Discord leaves threads out of a guild's channel list.
            let list: Vec<Value> = w
                .channels
                .iter()
                .filter(|(_, c)| !c.deleted && !c.name.starts_with("dm-") && !c.is_thread())
                .map(|(id, c)| {
                    json!({ "id": id, "name": c.name, "type": c.kind, "position": 0,
                            "parent_id": c.parent, "permission_overwrites": c.overwrites })
                })
                .collect();
            Json(Value::Array(list)).into_response()
        }
        ("GET", ["applications", "@me"]) => {
            let flags = if w.message_content { 1u64 << 19 } else { 0 };
            Json(json!({ "id": "app", "flags": flags })).into_response()
        }
        ("POST", ["guilds", _, "channels"]) => {
            let parent = json_body["parent_id"].as_str().map(String::from);
            if parent.is_some() && parent == w.full_category {
                return discord_error(
                    400,
                    json!({ "code": 50035, "message": "Invalid Form Body", "errors": { "parent_id": { "_errors": [{ "code": "CHANNEL_PARENT_MAX_CHANNELS", "message": "Maximum number of channels in category reached (50)" }] } } }),
                );
            }
            if parent.is_some() && parent == w.closed_category {
                return missing_permissions();
            }
            let overwrites = json_body["permission_overwrites"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if overwrites
                .iter()
                .any(|o| (bits(&o["allow"]) | bits(&o["deny"])) & w.missing_bits != 0)
            {
                return missing_permissions();
            }
            let id = w.id();
            w.channels.insert(
                id.clone(),
                FakeChannel {
                    name: json_body["name"].as_str().unwrap_or_default().to_string(),
                    parent,
                    overwrites,
                    ..Default::default()
                },
            );
            Json(json!({ "id": id })).into_response()
        }
        ("GET", ["channels", id]) => match w.channels.get(*id) {
            Some(c) if !c.deleted => {
                let mut v = json!({ "id": id, "name": c.name, "type": c.kind, "permission_overwrites": c.overwrites });
                if c.is_thread() {
                    v["thread_metadata"] = json!({ "archived": c.archived, "locked": c.locked });
                }
                Json(v).into_response()
            }
            _ => unknown_channel(),
        },
        ("POST", ["channels", parent, "threads"]) => {
            if w.thread_limit {
                return discord_error(
                    400,
                    json!({ "message": "Maximum number of active threads reached", "code": 160006 }),
                );
            }
            if w.missing_bits & perms::CREATE_PRIVATE_THREADS != 0 {
                return missing_permissions();
            }
            match w.channels.get(*parent) {
                Some(c) if !c.deleted && c.kind == 0 => {}
                Some(c) if !c.deleted => {
                    return discord_error(
                        400,
                        json!({ "message": "Cannot execute action on this channel type", "code": 50024 }),
                    )
                }
                _ => return unknown_channel(),
            }
            assert_eq!(json_body["type"], 12, "ticket threads must be private");
            let id = w.id();
            w.channels.insert(
                id.clone(),
                FakeChannel {
                    name: json_body["name"].as_str().unwrap_or_default().to_string(),
                    kind: 12,
                    parent: Some(parent.to_string()),
                    // The creator is the thread's first member.
                    members: vec![BOT.into()],
                    invitable: json_body["invitable"].as_bool(),
                    ..Default::default()
                },
            );
            Json(json!({ "id": id, "type": 12 })).into_response()
        }
        ("PATCH", ["channels", id]) => {
            let no_manage_threads = w.missing_bits & perms::MANAGE_THREADS != 0;
            match w.channels.get_mut(*id) {
                Some(c) if !c.deleted && c.is_thread() => {
                    // Changing `locked` — or unarchiving a locked thread — is
                    // a moderator's call.
                    if no_manage_threads
                        && (json_body.get("locked").is_some()
                            || (c.locked && json_body["archived"] == false))
                    {
                        return missing_permissions();
                    }
                    let unarchives = json_body["archived"] == false;
                    if c.archived && !unarchives {
                        // Anything but waking it up is refused while archived.
                        if json_body.get("name").is_some() || json_body.get("locked").is_some() {
                            return archived_thread();
                        }
                    }
                    if let Some(a) = json_body["archived"].as_bool() {
                        c.archived = a;
                    }
                    if let Some(l) = json_body["locked"].as_bool() {
                        c.locked = l;
                    }
                    if let Some(name) = json_body["name"].as_str() {
                        c.name = name.to_string();
                    }
                    Json(json!({ "id": id })).into_response()
                }
                Some(c) if !c.deleted => {
                    if let Some(name) = json_body["name"].as_str() {
                        c.name = name.to_string();
                    }
                    Json(json!({ "id": id })).into_response()
                }
                _ => unknown_channel(),
            }
        }
        ("PUT", ["channels", id, "thread-members", user]) => {
            let no_manage_threads = w.missing_bits & perms::MANAGE_THREADS != 0;
            let left = w.unknown_member.as_deref() == Some(*user);
            match w.channels.get_mut(*id) {
                Some(c) if !c.deleted && c.is_thread() => {
                    if c.archived {
                        return archived_thread();
                    }
                    // `invitable: false`: only a moderator adds anyone.
                    if no_manage_threads && c.invitable == Some(false) {
                        return missing_permissions();
                    }
                    if left {
                        return discord_error(
                            404,
                            json!({ "message": "Unknown Member", "code": 10007 }),
                        );
                    }
                    if !c.members.iter().any(|m| m == user) {
                        c.members.push(user.to_string());
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => unknown_channel(),
            }
        }
        ("DELETE", ["channels", id, "thread-members", user]) => match w.channels.get_mut(*id) {
            Some(c) if !c.deleted && c.is_thread() => {
                if c.archived {
                    return archived_thread();
                }
                let before = c.members.len();
                c.members.retain(|m| m != user);
                if c.members.len() == before {
                    discord_error(404, json!({ "message": "Unknown Member", "code": 10007 }))
                } else {
                    StatusCode::NO_CONTENT.into_response()
                }
            }
            _ => unknown_channel(),
        },
        ("DELETE", ["channels", id]) => {
            if w.refuse_delete {
                return missing_permissions();
            }
            let is_thread = w.channels.get(*id).is_some_and(|c| c.is_thread());
            if is_thread && w.missing_bits & perms::MANAGE_THREADS != 0 {
                return missing_permissions();
            }
            match w.channels.get_mut(*id) {
                Some(c) if !c.deleted => {
                    c.deleted = true;
                    Json(json!({ "id": id })).into_response()
                }
                _ => unknown_channel(),
            }
        }
        ("PUT", ["channels", id, "permissions", target]) => {
            if (bits(&json_body["allow"]) | bits(&json_body["deny"])) & w.missing_bits != 0 {
                return missing_permissions();
            }
            match w.channels.get_mut(*id) {
                Some(c) if !c.deleted => {
                    c.overwrites.retain(|o| o["id"] != *target);
                    c.overwrites.push(json!({
                        "id": target, "type": json_body["type"], "allow": json_body["allow"], "deny": json_body["deny"],
                    }));
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => unknown_channel(),
            }
        }
        ("DELETE", ["channels", id, "permissions", target]) => match w.channels.get_mut(*id) {
            Some(c) if !c.deleted => {
                let before = c.overwrites.len();
                c.overwrites.retain(|o| o["id"] != *target);
                if c.overwrites.len() == before {
                    discord_error(
                        404,
                        json!({ "message": "Unknown Overwrite", "code": 10009 }),
                    )
                } else {
                    StatusCode::NO_CONTENT.into_response()
                }
            }
            _ => unknown_channel(),
        },
        ("POST", ["channels", parent, "messages", starter, "threads"]) => {
            if w.refuse_public_threads {
                return missing_permissions();
            }
            match w.channels.get(*parent) {
                Some(c) if !c.deleted && c.messages.iter().any(|m| m.id == *starter) => {}
                Some(c) if !c.deleted => {
                    return discord_error(
                        404,
                        json!({ "message": "Unknown Message", "code": 10008 }),
                    )
                }
                _ => return unknown_channel(),
            }
            let name = json_body["name"].as_str().unwrap_or_default().to_string();
            assert!(
                !name.is_empty() && name.chars().count() <= 100,
                "a thread name Discord refuses: {name:?}"
            );
            let id = w.id();
            w.channels.insert(
                id.clone(),
                FakeChannel {
                    name,
                    kind: 11,
                    parent: Some(parent.to_string()),
                    members: vec![BOT.into()],
                    starter: Some(starter.to_string()),
                    ..Default::default()
                },
            );
            Json(json!({ "id": id, "type": 11 })).into_response()
        }
        ("POST", ["channels", id, "messages"]) => {
            if bad_components_v2(&json_body) {
                return discord_error(
                    400,
                    json!({ "code": 50035, "message": "Invalid Form Body" }),
                );
            }
            let content = json_body["content"].as_str().unwrap_or_default();
            if let Some(needle) = &w.fail_posts_containing {
                if content.contains(needle.as_str()) {
                    return discord_error(500, json!({ "message": "Internal Server Error" }));
                }
            }
            if let Some(needle) = &w.reject_posts_containing {
                if content.contains(needle.as_str()) {
                    return discord_error(
                        400,
                        json!({ "code": 50035, "message": "Invalid Form Body", "errors": { "content": { "_errors": [{ "code": "BASE_TYPE_MAX_LENGTH", "message": "Must be 2000 or fewer in length." }] } } }),
                    );
                }
            }
            let mid = w.id();
            let multipart = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("multipart/"));
            let no_manage_threads = w.missing_bits & perms::MANAGE_THREADS != 0;
            let refuse_thread_posts = w.refuse_thread_posts;
            match w.channels.get_mut(*id) {
                Some(c) if !c.deleted => {
                    if c.kind == 11 && refuse_thread_posts {
                        return missing_permissions();
                    }
                    if c.is_thread() {
                        // A locked thread takes posts from moderators only;
                        // an archived one wakes when a message is sent —
                        // unless it's locked, which this flow never relies on.
                        if c.locked && no_manage_threads {
                            return discord_error(
                                403,
                                json!({ "message": "Thread is locked", "code": 160005 }),
                            );
                        }
                        if c.archived && c.locked {
                            return archived_thread();
                        }
                        c.archived = false;
                    }
                    c.messages.push(FakeMessage {
                        id: mid.clone(),
                        author: BOT.into(),
                        bot: true,
                        body: json_body,
                        upload: multipart.then(|| String::from_utf8_lossy(&body).into_owned()),
                        edits: vec![],
                    });
                    Json(json!({ "id": mid })).into_response()
                }
                _ => unknown_channel(),
            }
        }
        ("GET", ["channels", id, "messages"]) => match w.channels.get(*id) {
            Some(c) if !c.deleted => {
                let list: Vec<Value> = c
                    .messages
                    .iter()
                    .rev()
                    .map(|m| {
                        json!({
                            "id": m.id, "type": 0,
                            "content": m.body["content"].as_str().unwrap_or_default(),
                            "timestamp": "2026-06-15T12:00:00+00:00",
                            "author": { "id": m.author, "username": format!("user-{}", m.author), "bot": m.bot },
                        })
                    })
                    .collect();
                Json(Value::Array(list)).into_response()
            }
            _ => unknown_channel(),
        },
        ("PATCH", ["channels", id, "messages", mid]) => match w.channels.get_mut(*id) {
            // An archived thread refuses every edit.
            Some(c) if !c.deleted && c.is_thread() && c.archived => archived_thread(),
            Some(c) if !c.deleted => match c.messages.iter_mut().find(|m| m.id == *mid) {
                Some(m) => {
                    m.edits.push(json_body);
                    Json(json!({ "id": mid })).into_response()
                }
                None => discord_error(404, json!({ "message": "Unknown Message", "code": 10008 })),
            },
            _ => unknown_channel(),
        },
        ("POST", ["users", "@me", "channels"]) => {
            let recipient = json_body["recipient_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let id = format!("dm-{recipient}");
            w.channels.entry(id.clone()).or_insert_with(|| FakeChannel {
                name: id.clone(),
                ..Default::default()
            });
            Json(json!({ "id": id })).into_response()
        }
        ("PATCH", ["webhooks", _, token, "messages", "@original"]) => {
            if w.original_arrives_late && !w.originals.contains_key(*token) {
                // Remember the token so the retry lands, as the real ack would.
                w.originals.insert(token.to_string(), Vec::new());
                return discord_error(404, json!({ "message": "Unknown Message", "code": 10008 }));
            }
            w.originals
                .entry(token.to_string())
                .or_default()
                .push(json_body);
            Json(json!({ "id": "orig" })).into_response()
        }
        _ => discord_error(
            404,
            json!({ "message": format!("unhandled {method} {}", uri.path()) }),
        ),
    }
}

// ── the harness ──────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Who {
    id: &'static str,
    roles: Vec<&'static str>,
    perms: u64,
}

fn opener() -> Who {
    Who {
        id: OPENER,
        roles: vec![],
        perms: 0,
    }
}
fn staff() -> Who {
    Who {
        id: STAFF,
        roles: vec![STAFF_ROLE],
        perms: 0,
    }
}
fn staff_2() -> Who {
    Who {
        id: STAFF_2,
        roles: vec![STAFF_ROLE],
        perms: 0,
    }
}
fn member() -> Who {
    Who {
        id: MEMBER,
        roles: vec![],
        perms: 0,
    }
}
fn admin() -> Who {
    Who {
        id: "200000000000000009",
        roles: vec![],
        perms: perms::ADMINISTRATOR,
    }
}

struct Harness {
    world: Shared,
    plugin: String,
    key: SigningKey,
    http: reqwest::Client,
    state: AppState,
    tokens: AtomicUsize,
}

/// The last interaction's token, to find its deferred-reply edits.
struct Sent {
    token: String,
    body: Value,
}

impl Harness {
    async fn start() -> Harness {
        Self::with_grace(Duration::ZERO).await
    }

    async fn with_grace(grace: Duration) -> Harness {
        let world: Shared = Arc::new(Mutex::new(World::default()));
        let fake = Router::new()
            .fallback(fake_discord)
            .with_state(world.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let discord_base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });

        let key = SigningKey::from_bytes(&[7u8; 32]);
        let config = Config {
            port: 0,
            public_base_url: "http://localhost".into(),
            discord_public_key: hex::encode(key.verifying_key().to_bytes()),
            dispatcher_forward_secret: None,
            database_path: ":memory:".into(),
            default_bot_token: Some("bot-token".into()),
            bot_invite_url: None,
        };
        let state = AppState {
            store: Arc::new(Store::open(":memory:").unwrap()),
            discord: Discord::new(reqwest::Client::new(), &discord_base, Some("bot-token")),
            config: Arc::new(config),
            primary_key: key.verifying_key(),
            bot: Arc::new(OnceCell::new()),
            message_content: Arc::new(crate::routes::IntentCache::default()),
            seen_channels: Arc::new(Mutex::new(HashMap::new())),
            delete_grace: grace,
            tasks: crate::tasks::Tasks::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plugin = format!("http://{}", listener.local_addr().unwrap());
        let app = crate::app(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        Harness {
            world,
            plugin,
            key,
            http: reqwest::Client::new(),
            state,
            tokens: AtomicUsize::new(0),
        }
    }

    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    /// Save a panel through the real config API; returns its id.
    async fn panel(&self, overrides: Value) -> String {
        self.panel_with_token(overrides).await.0
    }

    /// The panel config the tests start from, with `overrides` applied.
    fn panel_config(overrides: &Value) -> Value {
        let mut cfg = json!({
            "target": "button",
            "guild_id": GUILD,
            "guild_name": "Test Server",
            "staff_roles": [{ "id": STAFF_ROLE, "name": "Support", "color": 0 }],
            "category_id": CATEGORY,
            "log_channel_id": LOG,
            "welcome": "Hi {user}, {staff} will help.",
            "close_confirmation": false,
            "transcripts": true,
            "max_open_per_user": 1,
            "cooldown_secs": 0,
        });
        for (k, v) in overrides.as_object().unwrap() {
            cfg[k] = v.clone();
        }
        cfg
    }

    /// Re-save a panel in place with its edit token.
    async fn update_panel(&self, id: &str, token: &str, overrides: Value) {
        let resp = self
            .http
            .put(format!("{}/api/instances/{id}", self.plugin))
            .header("x-dweeb-plugin-edit-token", token)
            .json(&Self::panel_config(&overrides))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "update rejected: {}",
            resp.text().await.unwrap()
        );
    }

    /// Save a panel; returns its id and edit token.
    async fn panel_with_token(&self, overrides: Value) -> (String, String) {
        let cfg = Self::panel_config(&overrides);
        // The server's own channels: saving checks the panel names only
        // these, and the log channel receives posts.
        {
            let mut w = self.world();
            for (id, name, kind) in [
                (LOG, "logs", 0),
                (CATEGORY, "Tickets", 4),
                (BILLING_CATEGORY, "Billing", 4),
                (SUPPORT, "support", 0),
                (BILLING_DESK, "billing-desk", 0),
                (NEWS, "news", 5),
            ] {
                w.channels.entry(id.into()).or_insert_with(|| FakeChannel {
                    name: name.into(),
                    kind,
                    ..Default::default()
                });
            }
        }
        let resp = self
            .http
            .post(format!("{}/api/instances", self.plugin))
            .json(&cfg)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(status, 201, "panel rejected: {body}");
        (
            body["id"].as_str().unwrap().to_string(),
            body["managementToken"].as_str().unwrap().to_string(),
        )
    }

    fn interaction(
        &self,
        kind: u8,
        channel: &str,
        who: &Who,
        data: Value,
        message: Option<Value>,
    ) -> (String, Value) {
        let n = self.tokens.fetch_add(1, Ordering::SeqCst);
        let token = format!("tok{n}");
        let mut ix = json!({
            "type": kind,
            "application_id": "app",
            "token": token,
            "guild_id": GUILD,
            "channel_id": channel,
            "member": {
                "user": { "id": who.id, "username": format!("user{}", &who.id[who.id.len() - 2..]) },
                "roles": who.roles,
                "permissions": who.perms.to_string(),
            },
            "data": data,
        });
        if let Some(m) = message {
            ix["message"] = m;
        }
        // Discord describes the channel an interaction came from; for a
        // thread that includes whether it's archived.
        {
            let w = self.world();
            if let Some(c) = w.channels.get(channel).filter(|c| c.is_thread()) {
                ix["channel"] = json!({ "id": channel, "type": 12 });
                if !w.hide_thread_metadata {
                    ix["channel"]["thread_metadata"] =
                        json!({ "archived": c.archived, "locked": c.locked });
                }
            }
        }
        (token, ix)
    }

    async fn send(&self, ix: (String, Value)) -> Sent {
        let (token, ix) = ix;
        let raw = serde_json::to_string(&ix).unwrap();
        let timestamp = "1700000000";
        let mut signed = timestamp.as_bytes().to_vec();
        signed.extend_from_slice(raw.as_bytes());
        let signature = hex::encode(self.key.sign(&signed).to_bytes());
        let resp = self
            .http
            .post(format!("{}/interactions", self.plugin))
            .header("content-type", "application/json")
            .header("x-signature-ed25519", signature)
            .header("x-signature-timestamp", timestamp)
            .body(raw)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        Sent {
            token,
            body: resp.json().await.unwrap(),
        }
    }

    async fn click(&self, custom_id: &str, channel: &str, who: &Who) -> Sent {
        self.click_on(custom_id, channel, who, None).await
    }

    async fn click_on(
        &self,
        custom_id: &str,
        channel: &str,
        who: &Who,
        message: Option<Value>,
    ) -> Sent {
        let ix = self.interaction(
            3,
            channel,
            who,
            json!({ "custom_id": custom_id, "component_type": 2 }),
            message,
        );
        self.send(ix).await
    }

    /// A select pick, with the `resolved.users` Discord attaches to a user
    /// select (harmless on a string select, which never reads it).
    async fn pick(&self, custom_id: &str, channel: &str, who: &Who, values: &[&str]) -> Sent {
        self.pick_resolved(custom_id, channel, who, values, values)
            .await
    }

    /// A pick whose `resolved.users` the test chooses — to play a client that
    /// sends values Discord wouldn't resolve as users.
    async fn pick_resolved(
        &self,
        custom_id: &str,
        channel: &str,
        who: &Who,
        values: &[&str],
        resolved: &[&str],
    ) -> Sent {
        let users: serde_json::Map<String, Value> = resolved
            .iter()
            .map(|id| (id.to_string(), json!({ "id": id, "username": "someone" })))
            .collect();
        let ix = self.interaction(
            3,
            channel,
            who,
            json!({ "custom_id": custom_id, "values": values, "resolved": { "users": users } }),
            None,
        );
        self.send(ix).await
    }

    async fn submit(
        &self,
        custom_id: &str,
        channel: &str,
        who: &Who,
        fields: &[(&str, &str)],
        message: Option<Value>,
    ) -> Sent {
        let rows: Vec<Value> = fields
            .iter()
            .map(|(id, v)| json!({ "type": 1, "components": [{ "type": 4, "custom_id": id, "value": v }] }))
            .collect();
        let ix = self.interaction(
            5,
            channel,
            who,
            json!({ "custom_id": custom_id, "components": rows }),
            message,
        );
        self.send(ix).await
    }

    /// Wait for the deferred work behind `sent` to edit its reply; returns
    /// the latest edit's content. (Flows that edit twice — a delete-mode close
    /// says "Closing…" first — are waited on through the store instead.)
    async fn outcome(&self, sent: &Sent) -> String {
        let token = sent.token.clone();
        self.eventually(move |w| {
            w.originals
                .get(&token)
                .and_then(|edits| edits.last())
                .and_then(|e| e["content"].as_str())
                .map(String::from)
        })
        .await
    }

    /// Poll the fake world until `f` answers.
    async fn eventually<T>(&self, mut f: impl FnMut(&World) -> Option<T>) -> T {
        for _ in 0..250 {
            if let Some(v) = f(&self.world()) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("condition never held");
    }

    /// Wait for a close's records to land in full — they're filed after the
    /// ticket is marked closed: the card, and the transcript thread on it,
    /// finished and archived.
    async fn transcript_filed(&self) {
        self.eventually(|w| {
            w.transcript_thread(LOG)
                .filter(|(_, t)| t.archived)
                .map(|_| ())
        })
        .await
    }

    /// Poll the store until the ticket in `channel` reaches `status`.
    async fn status_becomes(&self, channel: &str, status: Status) {
        for _ in 0..250 {
            if self
                .state
                .store
                .get_ticket(channel)
                .unwrap()
                .is_some_and(|t| t.status == status)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "ticket {channel} never became {status:?} (is {:?})",
            self.state
                .store
                .get_ticket(channel)
                .unwrap()
                .map(|t| t.status)
        );
    }

    /// Open a ticket as `who` and wait for it; returns the channel id.
    async fn open(&self, panel: &str, who: &Who) -> String {
        let sent = self
            .click(&format!("tickets:open:{panel}"), "999", who)
            .await;
        assert_eq!(sent.body["type"], 5, "open wasn't deferred: {}", sent.body);
        let reply = self.outcome(&sent).await;
        let start = reply.find("<#").expect(&reply) + 2;
        let end = reply[start..].find('>').unwrap() + start;
        reply[start..end].to_string()
    }

    /// The text of an immediate ephemeral reply.
    fn text(sent: &Sent) -> String {
        sent.body["data"]["components"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// The control message (welcome) in a ticket: its id and body.
    fn control_message(&self, channel: &str) -> (String, Value) {
        let w = self.world();
        let m = w
            .channel(channel)
            .messages
            .iter()
            .rev()
            .find(|m| {
                m.body["components"]
                    .as_array()
                    .is_some_and(|c| !c.is_empty())
            })
            .expect("no control message");
        (m.id.clone(), m.body.clone())
    }
}

fn message_ref(id: &str, body: &Value) -> Option<Value> {
    Some(json!({ "id": id, "content": body["content"] }))
}

// ── opening ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn opening_creates_a_private_channel_and_says_where() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;

    let w = h.world();
    let c = w.channel(&channel);
    assert_eq!(c.name, "ticket-0001");
    assert_eq!(c.parent.as_deref(), Some(CATEGORY));
    // @everyone hidden; opener, staff and bot let in; the bot can manage it.
    let (_, everyone_deny) = w.overwrite(&channel, GUILD).unwrap();
    assert_ne!(everyone_deny & perms::VIEW_CHANNEL, 0);
    let (opener_allow, _) = w.overwrite(&channel, OPENER).unwrap();
    assert_ne!(opener_allow & perms::ATTACH_FILES, 0);
    assert!(w.overwrite(&channel, STAFF_ROLE).is_some());
    let (bot_allow, _) = w.overwrite(&channel, BOT).unwrap();
    assert_ne!(bot_allow & perms::MANAGE_CHANNELS, 0);

    // The welcome carries the controls and pings only the opener.
    let welcome = &c.messages[0].body;
    assert!(welcome["content"]
        .as_str()
        .unwrap()
        .contains(&format!("<@{OPENER}>")));
    assert_eq!(welcome["allowed_mentions"]["users"], json!([OPENER]));
    let ids: Vec<&str> = welcome["components"][0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["custom_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            format!("tickets:close:{panel}"),
            format!("tickets:claim:{panel}"),
            format!("tickets:members:{panel}")
        ]
    );
    // The log channel heard about it.
    let log = &w.channel(LOG).messages[0].body["content"];
    assert!(log.as_str().unwrap().contains(&format!("<#{channel}>")));
    drop(w);
    assert_eq!(
        h.state.store.get_ticket(&channel).unwrap().unwrap().status,
        Status::Open
    );
}

#[tokio::test]
async fn a_double_click_opens_one_ticket_even_without_limits() {
    let h = Harness::start().await;
    // No cap, no cooldown: only the in-flight guard stands between a
    // double-click and two tickets.
    let panel = h.panel(json!({ "max_open_per_user": 0 })).await;
    h.world().create_delay = Duration::from_millis(400);
    let first = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    let second = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    assert_eq!(first.body["type"], 5);
    assert!(
        Harness::text(&second).contains("already being created"),
        "{}",
        second.body
    );
    h.outcome(&first).await;
    let tickets = h
        .world()
        .live()
        .iter()
        .filter(|(_, c)| c.name.starts_with("ticket-"))
        .count();
    assert_eq!(tickets, 1);
}

#[tokio::test]
async fn at_the_limit_the_member_is_pointed_at_their_ticket() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    let again = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    let text = Harness::text(&again);
    assert!(text.contains(&format!("<#{channel}>")), "{text}");
    // Someone else is unaffected.
    h.open(&panel, &member()).await;
}

#[tokio::test]
async fn a_ticket_deleted_by_hand_releases_its_opener() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    // A moderator deletes the channel in Discord; the plugin never hears.
    h.world().channels.get_mut(&channel).unwrap().deleted = true;
    // The next open notices, releases the stale slot, and goes ahead.
    let second = h.open(&panel, &opener()).await;
    assert_ne!(second, channel);
    assert_eq!(
        h.state.store.get_ticket(&channel).unwrap().unwrap().status,
        Status::Closed
    );
}

#[tokio::test]
async fn locked_tickets_do_not_count_against_the_limit() {
    let h = Harness::start().await;
    let panel = h.panel(json!({ "close_mode": "lock" })).await;
    let channel = h.open(&panel, &opener()).await;
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &opener())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    // Closed from their side — they may open a new one.
    h.open(&panel, &opener()).await;
}

#[tokio::test]
async fn intake_answers_follow_the_welcome_in_full() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "intake": [
            { "id": "q1", "label": "What happened?", "style": "paragraph", "required": true },
            { "id": "q2", "label": "Order id", "style": "short" },
        ] }))
        .await;
    let modal = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    assert_eq!(modal.body["type"], 9);
    let input = &modal.body["data"]["components"][0]["components"][0];
    assert_eq!(input["max_length"], 1024);
    let long = "x".repeat(1024);
    let sent = h
        .submit(
            &format!("tickets:intake:{panel}"),
            "999",
            &opener(),
            &[("q1", &long), ("q2", "A-17")],
            None,
        )
        .await;
    assert_eq!(sent.body["type"], 5);
    let reply = h.outcome(&sent).await;
    let channel = reply[reply.find("<#").unwrap() + 2..reply.find('>').unwrap()].to_string();
    let w = h.world();
    let texts: String = w
        .channel(&channel)
        .messages
        .iter()
        .skip(1)
        .map(|m| m.body["content"].as_str().unwrap().to_string())
        .collect();
    assert!(texts.contains(&long), "the long answer was cut");
    assert!(texts.contains("**Order id**") && texts.contains("A-17"));
}

#[tokio::test]
async fn a_topic_routes_its_ticket_and_its_staff() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({
            "target": "string_select",
            "topics": [
                { "id": "billing", "label": "Billing", "category_id": BILLING_CATEGORY,
                  "staff_roles": [{ "id": BILLING_ROLE, "name": "Billing team" }] },
                { "id": "other", "label": "Other" },
            ],
        }))
        .await;
    // A crafted value is refused.
    let bogus = h
        .pick(
            &format!("tickets:open:{panel}"),
            "999",
            &opener(),
            &["evil"],
        )
        .await;
    assert!(Harness::text(&bogus).contains("Pick a topic"));

    let sent = h
        .pick(
            &format!("tickets:open:{panel}"),
            "999",
            &opener(),
            &["billing"],
        )
        .await;
    let reply = h.outcome(&sent).await;
    let channel = reply[reply.find("<#").unwrap() + 2..reply.find('>').unwrap()].to_string();
    {
        let w = h.world();
        assert_eq!(
            w.channel(&channel).parent.as_deref(),
            Some(BILLING_CATEGORY)
        );
        assert!(w.overwrite(&channel, BILLING_ROLE).is_some());
        assert!(w.overwrite(&channel, STAFF_ROLE).is_some());
    }
    // The topic's staff are staff inside its tickets.
    let billing = Who {
        id: GUEST,
        roles: vec![BILLING_ROLE],
        perms: 0,
    };
    let (mid, body) = h.control_message(&channel);
    let claim = h
        .click_on(
            &format!("tickets:claim:{panel}"),
            &channel,
            &billing,
            message_ref(&mid, &body),
        )
        .await;
    assert_eq!(claim.body["type"], 7, "{}", claim.body);
}

// ── degrading instead of failing ─────────────────────────────────────────────

#[tokio::test]
async fn a_full_category_falls_back_to_the_top_level_and_says_so() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    h.world().full_category = Some(CATEGORY.into());
    let channel = h.open(&panel, &opener()).await;
    let w = h.world();
    assert_eq!(w.channel(&channel).parent, None);
    let log = w.channel(LOG).messages[0].body["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(log.contains("top of the server"), "{log}");
}

#[tokio::test]
async fn a_category_closed_to_the_bot_falls_back_too() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    h.world().closed_category = Some(CATEGORY.into());
    let channel = h.open(&panel, &opener()).await;
    let w = h.world();
    assert_eq!(w.channel(&channel).parent, None);
    let log = w.channel(LOG).messages[0].body["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(log.contains("isn't allowed to create channels"), "{log}");
}

#[tokio::test]
async fn a_bot_without_optional_permissions_still_opens_tickets() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    // The server stripped Attach Files etc. from @everyone, so the bot can't
    // grant them.
    h.world().missing_bits = perms::ATTACH_FILES | perms::EMBED_LINKS | perms::ADD_REACTIONS;
    let channel = h.open(&panel, &opener()).await;
    let w = h.world();
    assert_eq!(w.channel(&channel).parent.as_deref(), Some(CATEGORY));
    let (allow, _) = w.overwrite(&channel, OPENER).unwrap();
    assert_ne!(allow & perms::SEND_MESSAGES, 0);
    assert_eq!(allow & perms::ATTACH_FILES, 0);
}

#[tokio::test]
async fn a_bot_missing_required_permissions_explains_and_holds_no_slot() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    h.world().missing_bits = perms::SEND_MESSAGES;
    let sent = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    let reply = h.outcome(&sent).await;
    assert!(reply.contains("missing a permission"), "{reply}");
    // The failed open released its reservation: fixing the bot and clicking
    // again works at once.
    h.world().missing_bits = 0;
    h.open(&panel, &opener()).await;
}

// ── closing ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn closing_deletes_after_filing_the_transcript() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    // A member's message, as Discord returns it to an app without the
    // Message Content intent: no text at all.
    h.world()
        .channels
        .get_mut(&channel)
        .unwrap()
        .messages
        .push(FakeMessage {
            id: "800000000000000001".into(),
            author: OPENER.into(),
            body: json!({ "content": "" }),
            ..Default::default()
        });

    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &opener())
        .await;
    assert_eq!(close.body["type"], 5);
    h.status_becomes(&channel, Status::Closed).await;
    h.transcript_filed().await;

    let w = h.world();
    let c = w.channel(&channel);
    assert!(c.deleted);
    // Everyone in the channel was told first.
    assert!(c.messages.iter().any(|m| m.body["content"]
        .as_str()
        .unwrap_or("")
        .contains("will be deleted")));
    // The close card went to the log…
    let card = w.channel(LOG).messages.last().unwrap();
    let card_text = shown_text(&card.body);
    assert!(card_text.contains("Ticket #0001 closed"), "{card_text}");
    assert!(card_text.contains(&format!("**Closed by** <@{OPENER}>")));
    assert!(
        card_text.contains("3 messages from 1 person"),
        "{card_text}"
    );
    assert_eq!(card.body["allowed_mentions"]["parse"], json!([]));
    // …and the conversation into a thread on it, read right there in
    // Discord, then left read-only.
    let (thread_id, thread) = w.transcript_thread(LOG).expect("no transcript thread");
    assert_eq!(thread.starter.as_deref(), Some(card.id.as_str()));
    assert!(
        thread.name.starts_with("Transcript #0001"),
        "{}",
        thread.name
    );
    assert!(thread.archived && thread.locked);
    // It says honestly that the member's words couldn't be read.
    let text = w.text_in(thread_id);
    assert!(text.contains("Message Content"), "{text}");
    assert!(text.contains("text not available"), "{text}");
    // No file to download: the ticket was short and the panel didn't ask.
    assert!(w.uploads_in(LOG).is_empty() && w.uploads_in(thread_id).is_empty());
}

#[tokio::test]
async fn a_failed_delete_puts_the_ticket_back_and_says_why() {
    let h = Harness::start().await;
    let panel = h.panel(json!({ "transcripts": false })).await;
    let channel = h.open(&panel, &opener()).await;
    h.world().refuse_delete = true;
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    let token = close.token.clone();
    let reply = h
        .eventually(move |w| {
            w.originals
                .get(&token)?
                .iter()
                .filter_map(|e| e["content"].as_str())
                .find(|c| c.contains("Manage Channels"))
                .map(String::from)
        })
        .await;
    assert!(reply.contains("stays open"), "{reply}");
    h.status_becomes(&channel, Status::Open).await;
    // Nothing claims the ticket closed.
    assert!(
        h.world().channel(LOG).messages.len() == 1,
        "only the open line"
    );
    // And once fixed, it closes.
    h.world().refuse_delete = false;
    h.click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.status_becomes(&channel, Status::Closed).await;
}

#[tokio::test]
async fn two_closes_at_once_close_once() {
    let h = Harness::with_grace(Duration::from_millis(400)).await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    let first = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    let second = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff_2())
        .await;
    assert_eq!(first.body["type"], 5);
    assert!(
        Harness::text(&second).contains("already being closed"),
        "{}",
        second.body
    );
    h.status_becomes(&channel, Status::Closed).await;
    h.transcript_filed().await;
    let w = h.world();
    let cards = w
        .channel(LOG)
        .messages
        .iter()
        .filter(|m| shown_text(&m.body).contains("closed"))
        .count();
    assert_eq!(cards, 1);
    assert_eq!(w.channels.values().filter(|c| c.kind == 11).count(), 1);
}

#[tokio::test]
async fn only_staff_or_the_allowed_opener_may_close() {
    let h = Harness::start().await;
    let panel = h.panel(json!({ "allow_opener_close": false })).await;
    let channel = h.open(&panel, &opener()).await;
    for who in [opener(), member()] {
        let r = h
            .click(&format!("tickets:close:{panel}"), &channel, &who)
            .await;
        assert!(Harness::text(&r).contains("Only staff"), "{}", r.body);
    }
    // A server manager is always staff.
    let r = h
        .click(&format!("tickets:close:{panel}"), &channel, &admin())
        .await;
    assert_eq!(r.body["type"], 5);
}

#[tokio::test]
async fn the_close_reason_modal_carries_the_reason_through() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_confirmation": true, "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let modal = h
        .click(&format!("tickets:close:{panel}"), &channel, &opener())
        .await;
    assert_eq!(modal.body["type"], 9);
    h.submit(
        &format!("tickets:doclose:{panel}"),
        &channel,
        &opener(),
        &[("reason", "all sorted")],
        None,
    )
    .await;
    h.status_becomes(&channel, Status::Closed).await;
    let log = h
        .eventually(|w| w.channel(LOG).messages.get(1).map(|m| shown_text(&m.body)))
        .await;
    assert!(
        log.contains(">>> all sorted") && log.contains("**Closed by**"),
        "{log}"
    );
}

// ── lock mode ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn lock_reopen_and_delete_move_through_the_states() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let (welcome_id, welcome) = h.control_message(&channel);

    // Close → locked: the opener can read but not post, the old controls are
    // retired, the channel is renamed.
    let close = h
        .click_on(
            &format!("tickets:close:{panel}"),
            &channel,
            &staff(),
            message_ref(&welcome_id, &welcome),
        )
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    let locked_id = {
        let w = h.world();
        let (allow, deny) = w.overwrite(&channel, OPENER).unwrap();
        assert_ne!(allow & perms::VIEW_CHANNEL, 0);
        assert_ne!(deny & perms::SEND_MESSAGES, 0);
        let c = w.channel(&channel);
        assert_eq!(c.name, "closed-0001");
        let welcome = c.messages.iter().find(|m| m.id == welcome_id).unwrap();
        assert_eq!(welcome.edits.last().unwrap()["components"], json!([]));
        c.messages.last().unwrap().id.clone()
    };
    // A stale Close on the old welcome does nothing now.
    let stale = h
        .click(&format!("tickets:close:{panel}"), &channel, &opener())
        .await;
    assert!(Harness::text(&stale).contains("closed"), "{}", stale.body);
    // Members can't reopen.
    let denied = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &opener())
        .await;
    assert!(Harness::text(&denied).contains("Only staff"));

    // Reopen → open: access restored, the locked banner's buttons retired,
    // fresh controls posted, the name restored.
    let locked_body = h
        .world()
        .channel(&channel)
        .messages
        .last()
        .unwrap()
        .body
        .clone();
    let reopen = h
        .click_on(
            &format!("tickets:reopen:{panel}"),
            &channel,
            &staff(),
            message_ref(&locked_id, &locked_body),
        )
        .await;
    h.outcome(&reopen).await;
    h.status_becomes(&channel, Status::Open).await;
    {
        let w = h.world();
        let (allow, deny) = w.overwrite(&channel, OPENER).unwrap();
        assert_ne!(allow & perms::SEND_MESSAGES, 0);
        assert_eq!(deny & perms::SEND_MESSAGES, 0);
        let c = w.channel(&channel);
        assert_eq!(c.name, "ticket-0001");
        let banner = c.messages.iter().find(|m| m.id == locked_id).unwrap();
        assert_eq!(banner.edits.last().unwrap()["components"], json!([]));
    }
    // The stale Reopen and a Delete on an open ticket both do nothing.
    let again = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    assert!(Harness::text(&again).contains("already open"));
    let early = h
        .click(&format!("tickets:delete:{panel}"), &channel, &staff())
        .await;
    assert!(Harness::text(&early).contains("close it before deleting"));

    // Close again, then delete for good.
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    h.click(&format!("tickets:delete:{panel}"), &channel, &staff())
        .await;
    h.status_becomes(&channel, Status::Closed).await;
    assert!(h.world().channel(&channel).deleted);
}

// ── staff tools ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn claims_are_exclusive_and_releasable() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    let (mid, body) = h.control_message(&channel);
    let msg = || message_ref(&mid, &body);

    let not_staff = h
        .click_on(
            &format!("tickets:claim:{panel}"),
            &channel,
            &opener(),
            msg(),
        )
        .await;
    assert!(Harness::text(&not_staff).contains("Only staff"));

    let claimed = h
        .click_on(&format!("tickets:claim:{panel}"), &channel, &staff(), msg())
        .await;
    assert_eq!(claimed.body["type"], 7);
    assert!(claimed.body["data"]["content"]
        .as_str()
        .unwrap()
        .contains(&format!("Claimed by <@{STAFF}>")));

    let taken = h
        .click_on(
            &format!("tickets:claim:{panel}"),
            &channel,
            &staff_2(),
            msg(),
        )
        .await;
    assert!(Harness::text(&taken).contains("already claimed"));
    let not_theirs = h
        .click_on(
            &format!("tickets:unclaim:{panel}"),
            &channel,
            &staff_2(),
            msg(),
        )
        .await;
    assert!(Harness::text(&not_theirs).contains("only they or a server manager"));

    let released = h
        .click_on(
            &format!("tickets:unclaim:{panel}"),
            &channel,
            &staff(),
            msg(),
        )
        .await;
    assert_eq!(released.body["type"], 7);
    assert!(!released.body["data"]["content"]
        .as_str()
        .unwrap()
        .contains("Claimed by"));
    assert_eq!(
        h.state
            .store
            .get_ticket(&channel)
            .unwrap()
            .unwrap()
            .claimed_by,
        None
    );
}

#[tokio::test]
async fn staff_add_and_remove_people() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;

    let denied = h
        .click(&format!("tickets:members:{panel}"), &channel, &member())
        .await;
    assert!(Harness::text(&denied).contains("Only staff"));
    let picker = h
        .click(&format!("tickets:members:{panel}"), &channel, &staff())
        .await;
    assert_eq!(picker.body["type"], 4);
    assert_eq!(picker.body["data"]["flags"], 64);

    // Add a guest: they get access and a ping.
    let add = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &channel,
            &staff(),
            &[GUEST],
        )
        .await;
    assert_eq!(add.body["type"], 6);
    let reply = h.outcome(&add).await;
    assert!(reply.contains(&format!("Added <@{GUEST}>")), "{reply}");
    {
        let w = h.world();
        let (allow, _) = w.overwrite(&channel, GUEST).unwrap();
        assert_ne!(allow & perms::SEND_MESSAGES, 0);
        let note = &w.channel(&channel).messages.last().unwrap().body;
        assert_eq!(note["allowed_mentions"]["users"], json!([GUEST]));
    }
    // The bot never adds or removes itself.
    let me = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &channel,
            &staff(),
            &[BOT],
        )
        .await;
    h.outcome(&me).await;
    let (bot_allow, _) = h.world().overwrite(&channel, BOT).unwrap();
    assert_ne!(bot_allow & perms::MANAGE_CHANNELS, 0);
}

#[tokio::test]
async fn removing_people_spares_the_opener() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let add = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &channel,
            &staff(),
            &[GUEST],
        )
        .await;
    h.outcome(&add).await;

    // A lock mutes the added guest as well as the opener.
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    {
        let w = h.world();
        let (_, deny) = w.overwrite(&channel, GUEST).unwrap();
        assert_ne!(deny & perms::SEND_MESSAGES, 0);
    }
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.outcome(&reopen).await;
    h.status_becomes(&channel, Status::Open).await;

    let remove = h
        .pick(
            &format!("tickets:rmmember:{panel}"),
            &channel,
            &staff(),
            &[GUEST, OPENER],
        )
        .await;
    let reply = h.outcome(&remove).await;
    assert!(reply.contains(&format!("Removed <@{GUEST}>")), "{reply}");
    assert!(reply.contains("close it instead"), "{reply}");
    let w = h.world();
    assert!(w.overwrite(&channel, GUEST).is_none());
    assert!(w.overwrite(&channel, OPENER).is_some());
}

#[tokio::test]
async fn a_crafted_pick_can_never_touch_a_role_overwrite() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    let everyone_before = h.world().overwrite_full(&channel, GUILD).unwrap();
    let staff_before = h.world().overwrite_full(&channel, STAFF_ROLE).unwrap();
    assert_eq!(everyone_before.0, 0, "@everyone's is a role overwrite");
    let untouched = |h: &Harness| {
        let w = h.world();
        assert_eq!(w.overwrite_full(&channel, GUILD), Some(everyone_before));
        assert_eq!(w.overwrite_full(&channel, STAFF_ROLE), Some(staff_before));
    };

    // Values Discord didn't resolve as users do nothing at all…
    let unresolved = h
        .pick_resolved(
            &format!("tickets:rmmember:{panel}"),
            &channel,
            &staff(),
            &[GUILD],
            &[],
        )
        .await;
    h.outcome(&unresolved).await;
    untouched(&h);
    // …and even if a role id rode in as a "user", a role's overwrite is never
    // deleted (which would expose the ticket, or lock staff out) or replaced
    // by a member's. Checked after each step: a delete followed by a re-add
    // could otherwise restore the same bits under the wrong type.
    for verb in ["rmmember", "addmember"] {
        let sent = h
            .pick_resolved(
                &format!("tickets:{verb}:{panel}"),
                &channel,
                &staff(),
                &[GUILD, STAFF_ROLE],
                &[GUILD, STAFF_ROLE],
            )
            .await;
        h.outcome(&sent).await;
        untouched(&h);
    }
}

#[tokio::test]
async fn the_overview_lists_live_tickets_for_staff_only() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let kept = h.open(&panel, &opener()).await;
    let gone = h.open(&panel, &member()).await;
    h.world().channels.get_mut(&gone).unwrap().deleted = true;

    let denied = h
        .click(&format!("tickets:manage:{panel}"), "555", &member())
        .await;
    assert!(Harness::text(&denied).contains("Only this panel's staff"));
    let sent = h
        .click(&format!("tickets:manage:{panel}"), "555", &staff())
        .await;
    let text = h.outcome(&sent).await;
    assert!(text.contains(&format!("<#{kept}>")), "{text}");
    assert!(!text.contains(&format!("<#{gone}>")), "{text}");
    assert!(text.contains("1 open"), "{text}");
}

#[tokio::test]
async fn controls_from_another_panel_are_refused() {
    let h = Harness::start().await;
    let a = h.panel(json!({})).await;
    let b = h
        .panel(json!({ "staff_roles": [{ "id": BILLING_ROLE, "name": "Other staff" }] }))
        .await;
    let channel = h.open(&a, &opener()).await;
    // Panel B's staff crafting a Close for B inside A's ticket.
    let other_staff = Who {
        id: GUEST,
        roles: vec![BILLING_ROLE],
        perms: 0,
    };
    let r = h
        .click(&format!("tickets:close:{b}"), &channel, &other_staff)
        .await;
    assert!(
        Harness::text(&r).contains("don't belong to this ticket"),
        "{}",
        r.body
    );
    assert_eq!(
        h.state.store.get_ticket(&channel).unwrap().unwrap().status,
        Status::Open
    );
}

#[tokio::test]
async fn transcripts_can_be_sent_to_the_opener() {
    let h = Harness::start().await;
    let panel = h.panel(json!({ "transcript_dm": true })).await;
    h.world().message_content = true;
    let channel = h.open(&panel, &opener()).await;
    h.click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.status_becomes(&channel, Status::Closed).await;
    let dm = h
        .eventually(|w| {
            let c = w.channels.get(&format!("dm-{OPENER}"))?;
            (c.messages.len() >= 2).then(|| {
                c.messages
                    .iter()
                    .map(|m| (shown_text(&m.body), m.upload.is_some()))
                    .collect::<Vec<_>>()
            })
        })
        .await;
    // A card saying which ticket closed, then the conversation itself —
    // mentions written out as names, since a DM has no server to look a
    // role up in.
    assert!(
        dm[0].0.contains("Your ticket #0001 was closed"),
        "{}",
        dm[0].0
    );
    assert!(dm[0].0.contains("Test Server"), "{}", dm[0].0);
    assert!(dm[1].0.contains("will help"), "{}", dm[1].0);
    assert!(dm[1].0.contains("@Support"), "{}", dm[1].0);
    assert!(!dm[1].0.contains("<@&"), "{}", dm[1].0);
    assert!(dm.iter().all(|(_, upload)| !upload), "no file to download");
}

#[tokio::test]
async fn a_stale_intent_answer_never_mislabels_a_transcript() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    // The cache still says "no intent" (it was just granted)…
    h.state.message_content.set(false);
    let channel = h.open(&panel, &opener()).await;
    // …but Discord now returns what members type.
    h.world()
        .channels
        .get_mut(&channel)
        .unwrap()
        .messages
        .push(FakeMessage {
            id: "800000000000000002".into(),
            author: OPENER.into(),
            body: json!({ "content": "my order never arrived" }),
            ..Default::default()
        });
    h.click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.status_becomes(&channel, Status::Closed).await;
    let text = h
        .eventually(|w| {
            let (id, t) = w.transcript_thread(LOG)?;
            t.archived.then(|| w.text_in(id))
        })
        .await;
    assert!(text.contains("my order never arrived"), "{text}");
    assert!(
        !text.contains("can't be shown"),
        "the transcript claimed text was withheld while showing it"
    );
}

/// Close a fresh ticket from a panel saved with `overrides`, after `setup`
/// has had its way with the world; returns the closed ticket's channel.
async fn close_with(h: &Harness, overrides: Value, setup: impl FnOnce(&mut World, &str)) -> String {
    let panel = h.panel(overrides).await;
    h.world().message_content = true;
    let channel = h.open(&panel, &opener()).await;
    setup(&mut h.world(), &channel);
    h.click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.status_becomes(&channel, Status::Closed).await;
    channel
}

#[tokio::test]
async fn a_log_channel_closed_to_threads_gets_the_file_and_the_fix() {
    let h = Harness::start().await;
    close_with(&h, json!({}), |w, _| w.refuse_public_threads = true).await;
    let uploads = h
        .eventually(|w| Some(w.uploads_in(LOG)).filter(|u| !u.is_empty()))
        .await;
    let w = h.world();
    assert!(w.transcript_thread(LOG).is_none());
    // The card first, then the file beside it — saying how to get the
    // in-Discord transcript back.
    assert!(shown_text(&w.channel(LOG).messages[1].body).contains("Ticket #0001 closed"));
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].contains("ticket-0001-transcript.html"));
    assert!(uploads[0].contains("open it in any web browser"));
    assert!(uploads[0].contains("Create Public Threads"));
}

#[tokio::test]
async fn a_thread_the_bot_cant_post_in_is_taken_away() {
    let h = Harness::start().await;
    close_with(&h, json!({}), |w, _| w.refuse_thread_posts = true).await;
    let uploads = h
        .eventually(|w| Some(w.uploads_in(LOG)).filter(|u| !u.is_empty()))
        .await;
    let w = h.world();
    // No empty "Transcript" thread left under the card: the file stands in.
    assert!(w.channels.values().all(|c| c.kind != 11 || c.deleted));
    assert!(uploads[0].contains("Send Messages in Threads"));
}

#[tokio::test]
async fn a_long_ticket_shows_what_fits_and_attaches_the_rest() {
    let h = Harness::start().await;
    close_with(&h, json!({}), |w, channel| {
        let c = w.channels.get_mut(channel).unwrap();
        for i in 0..80u64 {
            c.messages.push(FakeMessage {
                id: format!("{}", 800_000_000_000_001_000 + i),
                author: OPENER.into(),
                body: json!({ "content": format!("{i} {}", "words ".repeat(500)) }),
                ..Default::default()
            });
        }
    })
    .await;
    let (thread, posts) = h
        .eventually(|w| {
            let (id, t) = w.transcript_thread(LOG)?;
            t.archived.then(|| (id.clone(), t.messages.clone()))
        })
        .await;
    // Every post is one Discord accepts (the fake refuses any other), the
    // thread holds as many as a transcript may, and the whole conversation
    // follows as a file.
    assert_eq!(posts.len(), 26, "25 posts and the file");
    let last = posts.last().unwrap();
    let upload = last.upload.as_deref().expect("the file comes last");
    assert!(upload.contains("too long to show here in full"));
    assert!(upload.contains("ticket-0001-transcript.html"));
    assert!(h.world().text_in(&thread).contains("0 words words"));
}

#[tokio::test]
async fn a_panel_can_ask_for_the_file_too() {
    let h = Harness::start().await;
    close_with(&h, json!({ "transcript_file": true }), |_, _| {}).await;
    let upload = h
        .eventually(|w| {
            let (id, t) = w.transcript_thread(LOG)?;
            t.archived
                .then(|| w.uploads_in(id))
                .filter(|u| !u.is_empty())
        })
        .await;
    assert!(upload[0].contains("A copy of this transcript to keep"));
}

#[tokio::test]
async fn a_transcript_is_archived_even_when_it_cant_be_locked() {
    let h = Harness::start().await;
    // A server invited before the bot asked for Manage Threads.
    close_with(&h, json!({}), |w, _| w.missing_bits = perms::MANAGE_THREADS).await;
    let (archived, locked) = h
        .eventually(|w| {
            let (_, t) = w.transcript_thread(LOG)?;
            t.archived.then_some((t.archived, t.locked))
        })
        .await;
    assert!(archived && !locked);
}

#[tokio::test]
async fn meta_learns_the_intent_and_relearns_it() {
    let h = Harness::start().await;
    let meta = || async {
        h.http
            .get(format!("{}/api/meta", h.plugin))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    // Unknown at first; asking kicks off a refresh in the background.
    assert_eq!(meta().await["messageContent"], Value::Null);
    for _ in 0..100 {
        if h.state.message_content.get().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(meta().await["messageContent"], false);
    // Granted later: a refresh picks it up without a restart.
    h.world().message_content = true;
    crate::routes::refresh_message_content(&h.state).await;
    assert_eq!(meta().await["messageContent"], true);
}

// ── what the adversarial review found ────────────────────────────────────────

impl Harness {
    /// A ticket that already exists — its channel in the fake Discord, its
    /// row in the store — without going through an open (so nothing has
    /// fetched the bot's identity yet, as after a restart).
    fn seed_ticket(&self, panel: &str, opener_id: &str) -> String {
        let channel = {
            let mut w = self.world();
            let id = w.id();
            let participant = perms::Grants::Full.participant().to_string();
            w.channels.insert(
                id.clone(),
                FakeChannel {
                    name: "ticket-0001".into(),
                    overwrites: vec![
                        json!({ "id": GUILD, "type": 0, "allow": "0", "deny": perms::VIEW_CHANNEL.to_string() }),
                        json!({ "id": opener_id, "type": 1, "allow": participant, "deny": "0" }),
                        json!({ "id": BOT, "type": 1, "allow": perms::Grants::Full.bot().to_string(), "deny": "0" }),
                    ],
                    ..Default::default()
                },
            );
            id
        };
        let req = crate::store::OpenRequest {
            instance_id: panel,
            guild_id: GUILD,
            opener_id,
            opener_name: "Ada",
            topic: "",
            topic_id: "",
            now_ms: crate::store::unix_millis(),
        };
        let crate::store::Reserve::Reserved { key, number } =
            self.state.store.reserve_open(&req, |_| None::<()>).unwrap()
        else {
            panic!("seed reservation refused")
        };
        let ticket = crate::store::Ticket {
            channel_id: channel.clone(),
            instance_id: panel.into(),
            guild_id: GUILD.into(),
            number,
            opener_id: opener_id.into(),
            opener_name: "Ada".into(),
            topic: String::new(),
            topic_id: String::new(),
            channel_name: "ticket-0001".into(),
            claimed_by: None,
            status: Status::Open,
            created_at: crate::store::unix_millis(),
            closed_at: None,
            closed_by: None,
            lock_muted: None,
            kind: crate::store::TicketKind::Channel,
        };
        self.state.store.activate(&key, &ticket).unwrap();
        channel
    }

    /// Wait for a deferred reply edit containing `needle`.
    async fn reply_containing(&self, sent: &Sent, needle: &str) -> String {
        let token = sent.token.clone();
        let needle = needle.to_string();
        self.eventually(move |w| {
            w.originals
                .get(&token)?
                .iter()
                .filter_map(|e| e["content"].as_str())
                .find(|c| c.contains(&needle))
                .map(String::from)
        })
        .await
    }
}

#[tokio::test]
async fn a_lock_whose_banner_cannot_post_is_undone() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let (welcome_id, welcome) = h.control_message(&channel);
    h.world().fail_posts_containing = Some("Ticket closed by".into());

    let close = h
        .click_on(
            &format!("tickets:close:{panel}"),
            &channel,
            &staff(),
            message_ref(&welcome_id, &welcome),
        )
        .await;
    h.reply_containing(&close, "didn't close").await;
    h.status_becomes(&channel, Status::Open).await;
    let w = h.world();
    // The opener can post again, and the old Close is still there to retry.
    let (_, deny) = w.overwrite(&channel, OPENER).unwrap();
    assert_eq!(deny & perms::SEND_MESSAGES, 0);
    let welcome = w
        .channel(&channel)
        .messages
        .iter()
        .find(|m| m.id == welcome_id)
        .unwrap();
    assert!(
        welcome.edits.is_empty(),
        "the working controls were retired"
    );
}

#[tokio::test]
async fn a_reopen_whose_controls_cannot_post_stays_locked() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    let (banner_id, banner) = h.control_message(&channel);
    h.world().fail_posts_containing = Some("Reopened by".into());

    let reopen = h
        .click_on(
            &format!("tickets:reopen:{panel}"),
            &channel,
            &staff(),
            message_ref(&banner_id, &banner),
        )
        .await;
    h.reply_containing(&reopen, "didn't reopen").await;
    h.status_becomes(&channel, Status::Locked).await;
    let w = h.world();
    // Still read-only for the opener, and Reopen is still on the banner.
    let (_, deny) = w.overwrite(&channel, OPENER).unwrap();
    assert_ne!(deny & perms::SEND_MESSAGES, 0);
    let banner = w
        .channel(&channel)
        .messages
        .iter()
        .find(|m| m.id == banner_id)
        .unwrap();
    assert!(
        banner.edits.is_empty(),
        "the locked banner's Reopen was retired"
    );
}

#[tokio::test]
async fn the_bot_is_never_muted_when_its_identity_is_unknown() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.seed_ticket(&panel, OPENER);
    h.world().me_fails = true;
    let bot_before = h.world().overwrite_full(&channel, BOT).unwrap();

    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&close, "busy").await;
    h.status_becomes(&channel, Status::Open).await;
    assert_eq!(h.world().overwrite_full(&channel, BOT), Some(bot_before));
}

#[tokio::test]
async fn a_panel_cannot_log_into_another_server() {
    let h = Harness::start().await;
    h.panel(json!({})).await; // seeds this server's channels
    let hr = &h;
    let save = move |cfg: Value| async move {
        let resp = hr
            .http
            .post(format!("{}/api/instances", hr.plugin))
            .json(&cfg)
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.json::<Value>().await.unwrap())
    };
    let base =
        json!({ "target": "button", "guild_id": GUILD, "welcome": "Hi", "transcripts": true });

    // A channel the bot can reach in *another* server: refused.
    let mut foreign = base.clone();
    foreign["log_channel_id"] = json!("999999999999999999");
    let (status, body) = save(foreign).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("isn't in this server"));

    // A category given as the log channel: refused.
    let mut category = base.clone();
    category["log_channel_id"] = json!(CATEGORY);
    assert_eq!(save(category).await.0, 400);

    // A foreign category, even on a topic: refused.
    let mut routed = base.clone();
    routed["log_channel_id"] = json!(LOG);
    routed["target"] = json!("string_select");
    routed["topics"] =
        json!([{ "id": "t1", "label": "Billing", "category_id": "888888888888888888" }]);
    assert_eq!(save(routed).await.0, 400);

    // This server's own channels: fine.
    let mut own = base;
    own["log_channel_id"] = json!(LOG);
    own["category_id"] = json!(CATEGORY);
    assert_eq!(save(own).await.0, 201);
}

#[tokio::test]
async fn lost_intake_answers_are_reported_to_the_opener() {
    let h = Harness::start().await;
    let panel = h
        .panel(
            json!({ "intake": [{ "id": "q1", "label": "What happened?", "style": "paragraph" }] }),
        )
        .await;
    h.world().fail_posts_containing = Some("Intake answers".into());
    let sent = h
        .submit(
            &format!("tickets:intake:{panel}"),
            "999",
            &opener(),
            &[("q1", "it broke")],
            None,
        )
        .await;
    let reply = h.outcome(&sent).await;
    assert!(reply.contains("Opened your ticket"), "{reply}");
    assert!(reply.contains("didn't take your form answers"), "{reply}");
}

#[tokio::test]
async fn a_deferred_edit_that_beats_its_ack_still_lands() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    h.world().original_arrives_late = true;
    // The overview has nothing to probe, so it edits its reply at once —
    // the case where the edit can overtake the deferred ack.
    let sent = h
        .click(&format!("tickets:manage:{panel}"), "555", &staff())
        .await;
    let text = h.outcome(&sent).await;
    assert!(text.contains("No tickets are open"), "{text}");
}

// ── what the 2026-10 audit found ─────────────────────────────────────────────

/// A restart inside a lock's slow rename used to strand the ticket: the old
/// controls were already retired, but the lock wasn't recorded yet, so
/// recovery reopened it — and every button left on screen refused an "open"
/// ticket. The lock is now recorded before anything is retired.
#[tokio::test]
async fn a_restart_during_a_locks_rename_leaves_it_locked_and_reopenable() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let (welcome_id, welcome) = h.control_message(&channel);
    h.world().rename_delay = Duration::from_millis(1500);
    let _close = h
        .click_on(
            &format!("tickets:close:{panel}"),
            &channel,
            &staff(),
            message_ref(&welcome_id, &welcome),
        )
        .await;
    // Wait until the welcome's Close is retired: the flow is now in the rename.
    let (wid, ch) = (welcome_id.clone(), channel.clone());
    h.eventually(move |w| {
        let m = w.channel(&ch).messages.iter().find(|m| m.id == wid)?;
        m.edits
            .last()
            .filter(|e| e["components"] == json!([]))
            .map(|_| ())
    })
    .await;
    // A deploy restarts the service right here; startup recovery runs.
    let rec = h.state.store.recover_interrupted().unwrap();
    assert_eq!(rec.reopened, 0, "the lock was already recorded");
    assert_eq!(
        h.state.store.get_ticket(&channel).unwrap().unwrap().status,
        Status::Locked
    );
    // Let the old task's tail run out (a real restart would have killed it).
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.outcome(&reopen).await;
    h.status_becomes(&channel, Status::Open).await;
    let (_, deny) = h.world().overwrite(&channel, OPENER).unwrap();
    assert_eq!(deny & perms::SEND_MESSAGES, 0);
}

/// A lock that fails for one member puts back exactly what it changed: the
/// opener it had already muted can post again on the ticket that stays open.
#[tokio::test]
async fn a_lock_that_fails_part_way_unmutes_whoever_it_muted() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let add = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &channel,
            &staff(),
            &[GUEST],
        )
        .await;
    h.outcome(&add).await;
    h.world().refuse_overwrite_for = Some(GUEST.into());
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&close, "didn't close").await;
    h.status_becomes(&channel, Status::Open).await;
    let (_, deny) = h.world().overwrite(&channel, OPENER).unwrap();
    assert_eq!(deny & perms::SEND_MESSAGES, 0, "the opener was left muted");
    // Nobody is left on the lock's list of who it muted.
    assert_eq!(
        h.state
            .store
            .get_ticket(&channel)
            .unwrap()
            .unwrap()
            .lock_muted,
        None
    );
}

/// Someone who left the server can't be locked or unlocked — Discord refuses
/// to write their overwrite. That used to fail every lock and every reopen of
/// the ticket for good; now there is simply nothing to do for them.
#[tokio::test]
async fn a_ticket_whose_opener_left_still_locks_and_reopens() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    h.world().unknown_member = Some(OPENER.into());
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&close, "Ticket closed").await;
    h.status_becomes(&channel, Status::Locked).await;
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&reopen, "Ticket reopened").await;
    h.status_becomes(&channel, Status::Open).await;
}

#[tokio::test]
async fn a_locked_ticket_whose_opener_since_left_still_reopens() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    h.world().unknown_member = Some(OPENER.into());
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&reopen, "Ticket reopened").await;
    h.status_becomes(&channel, Status::Open).await;
}

/// A reopen gives back the voice of exactly the members the lock muted — a
/// guest a moderator muted by hand before the close stays muted.
#[tokio::test]
async fn a_reopen_leaves_someone_staff_muted_by_hand_muted() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    {
        let mut w = h.world();
        let read_only = json!({
            "id": GUEST, "type": 1,
            "allow": (perms::VIEW_CHANNEL | perms::READ_MESSAGE_HISTORY).to_string(),
            "deny": perms::SEND_MESSAGES.to_string(),
        });
        w.channels
            .get_mut(&channel)
            .unwrap()
            .overwrites
            .push(read_only);
    }
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.outcome(&reopen).await;
    h.status_becomes(&channel, Status::Open).await;
    let w = h.world();
    let (_, guest_deny) = w.overwrite(&channel, GUEST).unwrap();
    assert_ne!(
        guest_deny & perms::SEND_MESSAGES,
        0,
        "the hand mute was undone"
    );
    let (_, opener_deny) = w.overwrite(&channel, OPENER).unwrap();
    assert_eq!(
        opener_deny & perms::SEND_MESSAGES,
        0,
        "the opener stayed muted"
    );
}

/// A ticket an older build locked carries no list of whom the lock muted:
/// its reopen restores every muted member, as reopens always did.
#[tokio::test]
async fn a_ticket_locked_by_an_older_build_still_reopens_everyone() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    assert!(h
        .state
        .store
        .set_lock_mutes(&channel, None, Status::Locked)
        .unwrap());
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.outcome(&reopen).await;
    h.status_becomes(&channel, Status::Open).await;
    let (_, deny) = h.world().overwrite(&channel, OPENER).unwrap();
    assert_eq!(deny & perms::SEND_MESSAGES, 0);
}

/// A lock a restart cut short after it muted people leaves their mutes and
/// its list behind (recovery reopens the ticket). The next Close inherits
/// them, so the reopen after it still gives everyone their voice back.
#[tokio::test]
async fn a_lock_run_again_after_a_restart_still_restores_everyone_it_muted() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    // The interrupted lock: the opener muted, the list written, then a restart.
    {
        let locked = perms::Grants::Full;
        let mut w = h.world();
        let c = w.channels.get_mut(&channel).unwrap();
        c.overwrites.retain(|o| o["id"] != OPENER);
        c.overwrites.push(json!({
            "id": OPENER, "type": 1,
            "allow": locked.locked_allow().to_string(),
            "deny": locked.locked_deny().to_string(),
        }));
    }
    let store = &h.state.store;
    store
        .transition(&channel, &[Status::Open], Status::Closing)
        .unwrap()
        .unwrap();
    assert!(store
        .set_lock_mutes(&channel, Some(&[OPENER.to_string()]), Status::Closing)
        .unwrap());
    assert_eq!(store.recover_interrupted().unwrap().reopened, 1);

    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&close, "Ticket closed").await;
    h.status_becomes(&channel, Status::Locked).await;
    let reopen = h
        .click(&format!("tickets:reopen:{panel}"), &channel, &staff())
        .await;
    h.outcome(&reopen).await;
    h.status_becomes(&channel, Status::Open).await;
    let (_, deny) = h.world().overwrite(&channel, OPENER).unwrap();
    assert_eq!(deny & perms::SEND_MESSAGES, 0, "the opener stayed muted");
}

/// An add that a close overtakes between the click and the write changes
/// nothing — it would otherwise let someone post in a locked ticket.
#[tokio::test]
async fn an_add_overtaken_by_a_close_changes_nothing() {
    let h = Harness::start().await;
    let panel = h.panel(json!({})).await;
    let channel = h.open(&panel, &opener()).await;
    h.world().channel_read_delay = Duration::from_millis(400);
    let add = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &channel,
            &staff(),
            &[GUEST],
        )
        .await;
    // A close starts while the add is still reading the channel.
    h.state
        .store
        .transition(&channel, &[Status::Open], Status::Closing)
        .unwrap()
        .unwrap();
    h.world().channel_read_delay = Duration::ZERO;
    let token = add.token.clone();
    let panel_text = h
        .eventually(move |w| {
            w.originals.get(&token)?.iter().find_map(|e| {
                let text = e.to_string();
                text.contains("Nothing changed").then_some(text)
            })
        })
        .await;
    assert!(panel_text.contains("being closed"), "{panel_text}");
    assert!(h.world().overwrite(&channel, GUEST).is_none());
}

/// A welcome Discord refuses is a problem with its text: the opener is told
/// to ask an admin, never to "try again" into the same refusal.
#[tokio::test]
async fn a_refused_welcome_names_the_welcome_not_a_blip() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "welcome": "Hello {user}, refuse me" }))
        .await;
    h.world().reject_posts_containing = Some("refuse me".into());
    let sent = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    let reply = h.outcome(&sent).await;
    assert!(reply.contains("welcome message"), "{reply}");
    assert!(!reply.contains("try again"), "{reply}");
    // The half-made channel is gone and the slot released.
    assert!(h
        .world()
        .live()
        .iter()
        .all(|(_, c)| !c.name.starts_with("ticket-")));
    h.world().reject_posts_containing = None;
    h.open(&panel, &opener()).await;
}

/// A lock-mode Delete that fails says the ticket stays *closed*.
#[tokio::test]
async fn a_failed_delete_of_a_locked_ticket_says_it_stays_closed() {
    let h = Harness::start().await;
    let panel = h
        .panel(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.outcome(&close).await;
    h.status_becomes(&channel, Status::Locked).await;
    h.world().refuse_delete = true;
    let delete = h
        .click(&format!("tickets:delete:{panel}"), &channel, &staff())
        .await;
    let reply = h.reply_containing(&delete, "stays closed").await;
    assert!(!reply.contains("stays open"), "{reply}");
    h.status_becomes(&channel, Status::Locked).await;
}

// ── thread mode ──────────────────────────────────────────────────────────────

/// A thread-mode panel: tickets open as private threads in SUPPORT, staff
/// mentioned in.
fn thread_panel(extra: Value) -> Value {
    let mut cfg = json!({ "mode": "thread", "thread_channel_id": SUPPORT, "ping_staff": true });
    for (k, v) in extra.as_object().unwrap() {
        cfg[k] = v.clone();
    }
    cfg
}

#[tokio::test]
async fn a_thread_panel_opens_a_private_thread_and_puts_the_opener_in_it() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    let thread = h.open(&panel, &opener()).await;

    {
        let w = h.world();
        let t = w.channel(&thread);
        assert!(t.is_thread(), "a channel was made instead");
        assert_eq!(t.parent.as_deref(), Some(SUPPORT));
        assert_eq!(t.name, "ticket-0001");
        // Members may not add others: only moderators can.
        assert_eq!(t.invitable, Some(false));
        assert!(
            t.members.contains(&OPENER.to_string()),
            "the opener isn't in it"
        );
        // No channel was made, and nothing was posted in the parent.
        assert!(w
            .live()
            .iter()
            .all(|(_, c)| c.is_thread() || !c.name.starts_with("ticket-")));
        assert!(w.channel(SUPPORT).messages.is_empty());
        // The welcome mentions the staff role in — that's how they get in.
        let welcome = &t.messages[0].body;
        assert!(welcome["content"]
            .as_str()
            .unwrap()
            .contains(&format!("<@&{STAFF_ROLE}>")));
        assert_eq!(welcome["allowed_mentions"]["roles"], json!([STAFF_ROLE]));
        assert_eq!(
            welcome["components"][0]["components"][0]["custom_id"],
            format!("tickets:close:{panel}")
        );
        let log = w.channel(LOG).messages[0].body["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(log.contains(&format!("<#{thread}>")), "{log}");
    }
    let ticket = h.state.store.get_ticket(&thread).unwrap().unwrap();
    assert_eq!(ticket.kind, crate::store::TicketKind::Thread);
    assert_eq!(ticket.status, Status::Open);
    // At the limit, the member is pointed at their thread.
    let again = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    assert!(Harness::text(&again).contains(&format!("<#{thread}>")));
}

#[tokio::test]
async fn closing_a_thread_ticket_files_the_transcript_and_deletes_the_thread() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    let thread = h.open(&panel, &opener()).await;
    let close = h
        .click(&format!("tickets:close:{panel}"), &thread, &opener())
        .await;
    assert_eq!(close.body["type"], 5);
    h.status_becomes(&thread, Status::Closed).await;
    h.transcript_filed().await;
    let w = h.world();
    let t = w.channel(&thread);
    assert!(t.deleted);
    assert!(t.messages.iter().any(|m| m.body["content"]
        .as_str()
        .unwrap_or("")
        .contains("This thread will be deleted")));
    let (transcript, _) = w.transcript_thread(LOG).expect("no transcript thread");
    let text = w.text_in(transcript);
    assert!(text.contains("will help"), "{text}");
}

#[tokio::test]
async fn a_thread_ticket_locks_reopens_and_deletes() {
    let h = Harness::start().await;
    let panel = h
        .panel(thread_panel(
            json!({ "close_mode": "lock", "transcripts": false }),
        ))
        .await;
    let thread = h.open(&panel, &opener()).await;
    let (welcome_id, welcome) = h.control_message(&thread);

    // Close → locked: the thread's own lock, then archived; the old controls
    // retired (before the archive — an archived thread refuses edits) and the
    // thread renamed; the opener still a member, so they can read it.
    let close = h
        .click_on(
            &format!("tickets:close:{panel}"),
            &thread,
            &staff(),
            message_ref(&welcome_id, &welcome),
        )
        .await;
    h.reply_containing(&close, "Ticket closed").await;
    h.status_becomes(&thread, Status::Locked).await;
    let banner_id = {
        let w = h.world();
        let t = w.channel(&thread);
        assert!(
            t.locked && t.archived,
            "locked {} archived {}",
            t.locked,
            t.archived
        );
        assert_eq!(t.name, "closed-0001");
        assert!(t.members.contains(&OPENER.to_string()));
        assert!(
            t.overwrites.is_empty(),
            "a thread has no overwrites to touch"
        );
        let old = t.messages.iter().find(|m| m.id == welcome_id).unwrap();
        assert_eq!(old.edits.last().unwrap()["components"], json!([]));
        t.messages.last().unwrap().id.clone()
    };
    // A stale Close does nothing.
    let stale = h
        .click(&format!("tickets:close:{panel}"), &thread, &opener())
        .await;
    assert!(Harness::text(&stale).contains("closed"), "{}", stale.body);

    // Reopen from the archived thread → unlocked and awake, fresh controls,
    // the banner's retired, the name back.
    let banner = h
        .world()
        .channel(&thread)
        .messages
        .last()
        .unwrap()
        .body
        .clone();
    let reopen = h
        .click_on(
            &format!("tickets:reopen:{panel}"),
            &thread,
            &staff(),
            message_ref(&banner_id, &banner),
        )
        .await;
    h.reply_containing(&reopen, "Ticket reopened").await;
    h.status_becomes(&thread, Status::Open).await;
    {
        let w = h.world();
        let t = w.channel(&thread);
        assert!(!t.locked && !t.archived);
        assert_eq!(t.name, "ticket-0001");
        let old = t.messages.iter().find(|m| m.id == banner_id).unwrap();
        assert_eq!(old.edits.last().unwrap()["components"], json!([]));
        let fresh = t.messages.last().unwrap();
        assert!(fresh.body["content"]
            .as_str()
            .unwrap()
            .contains("Reopened by"));
    }

    // Close again, then delete for good.
    let close = h
        .click(&format!("tickets:close:{panel}"), &thread, &staff())
        .await;
    h.reply_containing(&close, "Ticket closed").await;
    h.status_becomes(&thread, Status::Locked).await;
    h.click(&format!("tickets:delete:{panel}"), &thread, &staff())
        .await;
    h.status_becomes(&thread, Status::Closed).await;
    assert!(h.world().channel(&thread).deleted);
}

/// Without Manage Threads the bot can't lock a thread: the ticket stays open,
/// nothing is posted, and the reply names the permission.
#[tokio::test]
async fn a_thread_lock_without_manage_threads_leaves_the_ticket_open() {
    let h = Harness::start().await;
    let panel = h
        .panel(thread_panel(
            json!({ "close_mode": "lock", "transcripts": false }),
        ))
        .await;
    let thread = h.open(&panel, &opener()).await;
    let before = h.world().channel(&thread).messages.len();
    h.world().missing_bits = perms::MANAGE_THREADS;
    let close = h
        .click(&format!("tickets:close:{panel}"), &thread, &staff())
        .await;
    let reply = h.reply_containing(&close, "Manage Threads").await;
    assert!(reply.contains("stays open"), "{reply}");
    h.status_becomes(&thread, Status::Open).await;
    let w = h.world();
    let t = w.channel(&thread);
    assert!(!t.locked);
    assert_eq!(
        t.messages.len(),
        before,
        "a banner went up for a lock that failed"
    );
}

/// A lock whose closed banner can't be posted unlocks the thread again.
#[tokio::test]
async fn a_thread_lock_whose_banner_cannot_post_is_undone() {
    let h = Harness::start().await;
    let panel = h
        .panel(thread_panel(
            json!({ "close_mode": "lock", "transcripts": false }),
        ))
        .await;
    let thread = h.open(&panel, &opener()).await;
    h.world().fail_posts_containing = Some("Ticket closed by".into());
    let close = h
        .click(&format!("tickets:close:{panel}"), &thread, &staff())
        .await;
    h.reply_containing(&close, "didn't close").await;
    h.status_becomes(&thread, Status::Open).await;
    assert!(!h.world().channel(&thread).locked);
}

#[tokio::test]
async fn staff_add_and_remove_people_in_a_thread() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    let thread = h.open(&panel, &opener()).await;
    let add = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &thread,
            &staff(),
            &[GUEST, BOT],
        )
        .await;
    let reply = h.outcome(&add).await;
    assert!(reply.contains(&format!("Added <@{GUEST}>")), "{reply}");
    assert!(!reply.contains(&format!("<@{BOT}>")), "{reply}");
    {
        let w = h.world();
        assert!(w.channel(&thread).members.contains(&GUEST.to_string()));
        let note = &w.channel(&thread).messages.last().unwrap().body;
        assert_eq!(note["allowed_mentions"]["users"], json!([GUEST]));
    }
    let remove = h
        .pick(
            &format!("tickets:rmmember:{panel}"),
            &thread,
            &staff(),
            &[GUEST, OPENER],
        )
        .await;
    let reply = h.outcome(&remove).await;
    assert!(reply.contains(&format!("Removed <@{GUEST}>")), "{reply}");
    assert!(reply.contains("close it instead"), "{reply}");
    let w = h.world();
    let members = &w.channel(&thread).members;
    assert!(!members.contains(&GUEST.to_string()));
    assert!(members.contains(&OPENER.to_string()));
    assert!(members.contains(&BOT.to_string()));
}

/// Discord archives a ticket thread left idle a week, and an archived thread
/// refuses edits and member changes. A claim and a Members pick wake it first
/// — whether or not the interaction said it was archived.
#[tokio::test]
async fn claims_and_members_wake_an_archived_thread() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    let thread = h.open(&panel, &opener()).await;
    let (mid, body) = h.control_message(&thread);
    h.world().channels.get_mut(&thread).unwrap().archived = true;

    let claim = h
        .click_on(
            &format!("tickets:claim:{panel}"),
            &thread,
            &staff(),
            message_ref(&mid, &body),
        )
        .await;
    assert_eq!(claim.body["type"], 6, "{}", claim.body);
    let shown = h.outcome(&claim).await;
    assert!(shown.contains(&format!("Claimed by <@{STAFF}>")), "{shown}");
    assert!(!h.world().channel(&thread).archived);
    assert_eq!(
        h.state
            .store
            .get_ticket(&thread)
            .unwrap()
            .unwrap()
            .claimed_by
            .as_deref(),
        Some(STAFF)
    );

    // Archived again, and this time Discord doesn't say so up front.
    {
        let mut w = h.world();
        w.channels.get_mut(&thread).unwrap().archived = true;
        w.hide_thread_metadata = true;
    }
    let add = h
        .pick(
            &format!("tickets:addmember:{panel}"),
            &thread,
            &staff(),
            &[GUEST],
        )
        .await;
    let reply = h.outcome(&add).await;
    assert!(reply.contains(&format!("Added <@{GUEST}>")), "{reply}");
    assert!(h
        .world()
        .channel(&thread)
        .members
        .contains(&GUEST.to_string()));
}

#[tokio::test]
async fn a_thread_panel_must_open_threads_in_a_text_channel_of_its_own_server() {
    let h = Harness::start().await;
    h.panel(json!({})).await; // seeds this server's channels
    let hr = &h;
    let save = move |cfg: Value| async move {
        let resp = hr
            .http
            .post(format!("{}/api/instances", hr.plugin))
            .json(&Harness::panel_config(&cfg))
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.json::<Value>().await.unwrap())
    };
    // No channel to open threads in.
    let (status, _) = save(json!({ "mode": "thread" })).await;
    assert_eq!(status, 400);
    // An announcement channel can't hold private threads.
    let (status, body) = save(json!({ "mode": "thread", "thread_channel_id": NEWS })).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("plain text channel"));
    // A channel in another server.
    let (status, _) =
        save(json!({ "mode": "thread", "thread_channel_id": "999999999999999999" })).await;
    assert_eq!(status, 400);
    // A topic routed to another server's channel, too.
    let (status, _) = save(json!({
        "mode": "thread", "thread_channel_id": SUPPORT, "target": "string_select",
        "topics": [{ "id": "t1", "label": "Billing", "thread_channel_id": "888888888888888888" }],
    }))
    .await;
    assert_eq!(status, 400);
    // A thread panel doesn't need its old category to still exist.
    let (status, body) = save(json!({
        "mode": "thread", "thread_channel_id": SUPPORT, "category_id": "777777777777777777",
    }))
    .await;
    assert_eq!(status, 201, "{body}");
}

/// Switching a panel to threads changes what *new* tickets are: the channel
/// tickets already open keep closing the channel way.
#[tokio::test]
async fn a_panel_switched_to_threads_keeps_its_channel_tickets_working() {
    let h = Harness::start().await;
    let (panel, token) = h
        .panel_with_token(json!({ "close_mode": "lock", "transcripts": false }))
        .await;
    let channel = h.open(&panel, &opener()).await;
    h.update_panel(
        &panel,
        &token,
        thread_panel(json!({ "close_mode": "lock", "transcripts": false })),
    )
    .await;

    // The old channel ticket locks through its overwrites, as it always did.
    let close = h
        .click(&format!("tickets:close:{panel}"), &channel, &staff())
        .await;
    h.reply_containing(&close, "Ticket closed").await;
    h.status_becomes(&channel, Status::Locked).await;
    let (_, deny) = h.world().overwrite(&channel, OPENER).unwrap();
    assert_ne!(deny & perms::SEND_MESSAGES, 0);

    // A new one is a thread.
    let thread = h.open(&panel, &opener()).await;
    assert!(h.world().channel(&thread).is_thread());
}

#[tokio::test]
async fn a_server_out_of_active_threads_is_told_so_and_keeps_no_slot() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    h.world().thread_limit = true;
    let sent = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    let reply = h.outcome(&sent).await;
    assert!(reply.contains("limit on active threads"), "{reply}");
    h.world().thread_limit = false;
    h.open(&panel, &opener()).await;
}

/// A ticket thread the opener isn't in is no ticket: if they can't be added,
/// the thread is taken away again and the slot released.
#[tokio::test]
async fn an_opener_who_cannot_be_added_leaves_no_thread_behind() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    h.world().missing_bits = perms::MANAGE_THREADS;
    let sent = h
        .click(&format!("tickets:open:{panel}"), "999", &opener())
        .await;
    let reply = h.outcome(&sent).await;
    assert!(reply.contains("missing a permission"), "{reply}");
    assert!(reply.contains("ticket thread"), "{reply}");
    {
        // Deleting it needs Manage Threads too; it was archived instead.
        let w = h.world();
        let threads: Vec<_> = w
            .live()
            .into_iter()
            .filter(|(_, c)| c.is_thread())
            .collect();
        assert!(
            threads.iter().all(|(_, c)| c.archived),
            "a half-made thread was left active"
        );
    }
    h.world().missing_bits = 0;
    let thread = h.open(&panel, &opener()).await;
    assert!(h
        .world()
        .channel(&thread)
        .members
        .contains(&OPENER.to_string()));
}

#[tokio::test]
async fn a_topic_routes_its_threads_and_falls_back_to_the_panels_channel() {
    let h = Harness::start().await;
    let panel = h
        .panel(thread_panel(json!({
            "target": "string_select",
            "max_open_per_user": 0,
            "topics": [
                { "id": "billing", "label": "Billing", "thread_channel_id": BILLING_DESK,
                  "staff_roles": [{ "id": BILLING_ROLE, "name": "Billing team" }] },
            ],
        })))
        .await;
    let open_billing = |who: Who| {
        let h = &h;
        let panel = panel.clone();
        async move {
            let sent = h
                .pick(&format!("tickets:open:{panel}"), "999", &who, &["billing"])
                .await;
            let reply = h.outcome(&sent).await;
            reply[reply.find("<#").unwrap() + 2..reply.find('>').unwrap()].to_string()
        }
    };
    let thread = open_billing(opener()).await;
    {
        let w = h.world();
        let t = w.channel(&thread);
        assert_eq!(t.parent.as_deref(), Some(BILLING_DESK));
        // Both the panel's and the topic's staff are mentioned in.
        let roles = &t.messages[0].body["allowed_mentions"]["roles"];
        assert_eq!(*roles, json!([STAFF_ROLE, BILLING_ROLE]));
    }
    // The topic's channel is deleted: the next ticket opens in the panel's,
    // and the log says why.
    h.world().channels.get_mut(BILLING_DESK).unwrap().deleted = true;
    let thread = open_billing(member()).await;
    let w = h.world();
    assert_eq!(w.channel(&thread).parent.as_deref(), Some(SUPPORT));
    let log = w.channel(LOG).messages.last().unwrap().body["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(log.contains("panel's ticket channel"), "{log}");
}

#[tokio::test]
async fn a_thread_deleted_by_hand_releases_its_opener() {
    let h = Harness::start().await;
    let panel = h.panel(thread_panel(json!({}))).await;
    let thread = h.open(&panel, &opener()).await;
    h.world().channels.get_mut(&thread).unwrap().deleted = true;
    let second = h.open(&panel, &opener()).await;
    assert_ne!(second, thread);
    assert_eq!(
        h.state.store.get_ticket(&thread).unwrap().unwrap().status,
        Status::Closed
    );
}

//! HTTP surface: registry, config iframe, config API, and the Discord
//! interactions endpoint.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Response},
};
use serde_json::{json, Value};

use crate::config::Config;
use crate::discord;
use crate::store::{EditLookup, InstanceConfig, MaskedInstance, Store};
use crate::validate;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub http: reqwest::Client,
    pub config: Arc<Config>,
    pub primary_key: ed25519_dalek::VerifyingKey,
}

pub async fn health() -> &'static str {
    "ok"
}

/// The DWEEB plugin registry payload — points at this service's own config UI.
pub async fn registry(State(state): State<AppState>) -> Json<Value> {
    let base = &state.config.public_base_url;
    Json(json!({
        "schemaVersion": 1,
        "plugins": [{
            "schemaVersion": 1,
            "id": "modal-form",
            "name": "Modal Form",
            "description": "Pop up a form on click, forward the answers to a channel (named or anonymous), and reply privately. Optional one-response-per-person.",
            "version": env!("CARGO_PKG_VERSION"),
            "publisher": "DWEEB",
            "homepage": "https://github.com/FaizoKen/DWEEB/tree/main/plugins/modal-form",
            "targets": ["button"],
            "resources": ["savedWebhooks", "savedWebhook"],
            "configUrl": format!("{base}/config.html"),
            "customIdPrefix": "modalform:",
            "apiVersion": 2
        }]
    }))
}

/// The configuration iframe, embedded in the binary so the deploy is one file.
pub async fn config_html() -> Html<&'static str> {
    Html(include_str!("../static/config.html"))
}

/// Create a new instance. The edit credential is returned exactly once here;
/// SQLite stores only its SHA-256 digest.
/// `custom_id = "modalform:<id>"`.
pub async fn create_instance(
    State(state): State<AppState>,
    Json(cfg): Json<InstanceConfig>,
) -> Response {
    if let Err(e) = validate::validate_config(&cfg) {
        return bad_request(e);
    }
    let id = new_instance_id();
    let edit_token = new_edit_token();
    match state.store.create(&id, &edit_token, &cfg) {
        Ok(()) => (
            StatusCode::CREATED,
            Json(json!({ "id": id, "managementToken": edit_token })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "create instance");
            storage_error()
        }
    }
}

/// Replace an instance's config. An empty `forward_webhook` means "keep the
/// existing one" — the browser never receives the secret to echo back.
pub async fn update_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(mut cfg): Json<InstanceConfig>,
) -> Response {
    let Some(edit_token) = edit_token_from_headers(&headers) else {
        return edit_forbidden();
    };
    let existing = match state.store.get_for_edit(&id, edit_token) {
        Ok(EditLookup::Authorized(existing)) => existing,
        Ok(EditLookup::Unknown) => return not_found(),
        Ok(EditLookup::Forbidden) => return edit_forbidden(),
        Err(e) => {
            tracing::error!(error = %e, "update authorization lookup");
            return storage_error();
        }
    };
    if cfg.forward_webhook.trim().is_empty() {
        cfg.forward_webhook = existing.forward_webhook;
    }
    if let Err(e) = validate::validate_config(&cfg) {
        return bad_request(e);
    }
    match state.store.update(&id, edit_token, &cfg) {
        Ok(true) => Json(json!({ "id": id })).into_response(),
        Ok(false) => edit_forbidden(),
        Err(e) => {
            tracing::error!(error = %e, "update instance");
            storage_error()
        }
    }
}

/// Read an instance for the config UI, with the webhook secret masked out.
pub async fn get_instance(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.get(&id) {
        Ok(Some(cfg)) => Json(MaskedInstance {
            id,
            modal: cfg.modal,
            reply: cfg.reply,
            forward_webhook_set: !cfg.forward_webhook.trim().is_empty(),
            forward_username: cfg.forward_username,
            include_submitter: cfg.include_submitter,
            limit_one: cfg.limit_one,
        })
        .into_response(),
        Ok(None) => not_found(),
        Err(e) => {
            tracing::error!(error = %e, "get instance");
            storage_error()
        }
    }
}

/// Discord interactions webhook. Verifies the signature on the raw body, then
/// dispatches: PING → pong, button click → modal, modal submit → forward+reply.
pub async fn interactions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signature = headers
        .get("X-Signature-Ed25519")
        .and_then(|v| v.to_str().ok());
    let timestamp = headers
        .get("X-Signature-Timestamp")
        .and_then(|v| v.to_str().ok());
    let (Some(signature), Some(timestamp)) = (signature, timestamp) else {
        return (StatusCode::UNAUTHORIZED, "missing signature").into_response();
    };
    let attested =
        discord::attested_key(&headers, state.config.dispatcher_forward_secret.as_deref());
    let verified = match attested {
        Some(key) if !key.eq_ignore_ascii_case(&state.config.discord_public_key) => {
            discord::verify_signature(key, signature, timestamp, &body)
        }
        _ => discord::verify_signature_with_key(&state.primary_key, signature, timestamp, &body),
    };
    if !verified {
        return (StatusCode::UNAUTHORIZED, "invalid signature").into_response();
    }

    let interaction: discord::Interaction = match serde_json::from_slice(&body) {
        Ok(i) => i,
        Err(_) => return (StatusCode::BAD_REQUEST, "malformed interaction").into_response(),
    };

    match interaction.kind {
        discord::TYPE_PING => Json(discord::pong()).into_response(),
        discord::TYPE_MESSAGE_COMPONENT => handle_component(&state, &interaction),
        discord::TYPE_MODAL_SUBMIT => handle_modal_submit(&state, &interaction).await,
        _ => Json(discord::ephemeral_text("Unsupported interaction.")).into_response(),
    }
}

/// Button click → respond with the configured modal, unless this form is
/// one-response-per-person and the member already submitted (turned away here,
/// before the modal opens, so they never fill in a form that would be rejected).
fn handle_component(state: &AppState, interaction: &discord::Interaction) -> Response {
    let custom_id = interaction
        .data
        .as_ref()
        .and_then(|d| d.custom_id.as_deref())
        .unwrap_or_default();
    let Some(id) = custom_id.strip_prefix("modalform:") else {
        return Json(discord::ephemeral_text("Unknown action.")).into_response();
    };
    let cfg = match state.store.get(id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Json(discord::ephemeral_text("This form is no longer available."))
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "component lookup");
            return Json(discord::ephemeral_text("Something went wrong.")).into_response();
        }
    };

    if cfg.limit_one {
        if let Some(uid) = interaction.actor_id() {
            // Fail *open* on a storage hiccup: better to let a member submit
            // (perhaps twice) than to wall off a working form behind a DB blip.
            match state.store.has_submitted(id, uid) {
                Ok(true) => return Json(discord::ephemeral_text(
                    "You've already submitted this form — only one response per person is allowed.",
                ))
                .into_response(),
                Ok(false) => {}
                Err(e) => tracing::warn!(error = %e, "has_submitted check"),
            }
        }
    }

    // Keep the submit id under the plugin's own `modalform:` prefix so the
    // dispatcher routes it back here (it matches on prefix, and a plugin owns
    // exactly one custom_id namespace). The interaction *type* — not this id —
    // is what tells a click apart from a submit.
    let submit_id = format!("modalform:submit:{id}");
    Json(discord::modal_response(&submit_id, &cfg.modal)).into_response()
}

/// Modal submit → forward the answers to the webhook, then reply with the
/// configured message. The forward runs on a short timeout so the user-facing
/// reply always lands within Discord's ~3s window — but when it *fails*, the
/// reply says so (never the configured "thanks" — that would silently swallow
/// the submission). For a one-response-per-person form, the member's one
/// response is claimed atomically *before* forwarding (so a second modal
/// opened before the first was submitted is turned away here, not forwarded
/// too) and given back if the forward fails, so a transient failure can't lock
/// the member out forever.
async fn handle_modal_submit(state: &AppState, interaction: &discord::Interaction) -> Response {
    let Some(data) = interaction.data.as_ref() else {
        return Json(discord::ephemeral_text("Empty submission.")).into_response();
    };
    let custom_id = data.custom_id.as_deref().unwrap_or_default();
    let Some(id) = custom_id.strip_prefix("modalform:submit:") else {
        return Json(discord::ephemeral_text("Unknown form.")).into_response();
    };
    let cfg = match state.store.get(id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Json(discord::ephemeral_text("This form is no longer available."))
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "submit lookup");
            return Json(discord::ephemeral_text("Something went wrong.")).into_response();
        }
    };

    // One response per person: claim it before anything is forwarded. Fails
    // *open* on a storage hiccup, like the click-time check — better a rare
    // second response than a working form walled off behind a DB blip.
    let mut claimed: Option<&str> = None;
    if cfg.limit_one {
        if let Some(uid) = interaction.actor_id() {
            match state.store.reserve_submission(id, uid) {
                Ok(true) => claimed = Some(uid),
                Ok(false) => return Json(discord::ephemeral_text(
                    "You've already submitted this form — only one response per person is allowed.",
                ))
                .into_response(),
                Err(e) => tracing::warn!(error = %e, "reserve submission"),
            }
        }
    }

    let values = discord::collect_modal_values(data, &cfg.modal);
    let forward = discord::build_forward_message(&cfg, &values, interaction.actor());

    // `with_components=true` is required for Discord to respect the V2
    // components on the execute (without it they're silently dropped).
    let failure = match state
        .http
        .post(&cfg.forward_webhook)
        .query(&[("with_components", "true")])
        .json(&forward)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => None,
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            let failure = classify_forward_refusal(status, &body);
            tracing::warn!(
                form = %id,
                status,
                ?failure,
                "forward webhook returned non-2xx"
            );
            Some(failure)
        }
        Err(e) => {
            let kind = if e.is_timeout() {
                "timeout"
            } else if e.is_connect() {
                "connect"
            } else {
                "transport"
            };
            tracing::warn!(form = %id, kind, "forward webhook failed");
            Some(ForwardFailure::Transient)
        }
    };

    // A failed forward means the answers went nowhere — say so instead of
    // sending the configured "thanks, recorded" reply, which would silently
    // swallow the submission. The one-per-person claim is given back, so
    // trying again is safe and honest.
    if let Some(failure) = failure {
        if let Some(uid) = claimed {
            if let Err(e) = state.store.release_submission(id, uid) {
                tracing::warn!(error = %e, "release submission");
            }
        }
        return Json(discord::ephemeral_text(failure.member_notice())).into_response();
    }

    Json(discord::build_reply(&cfg.reply)).into_response()
}

/// Why a forward to the form's destination webhook didn't land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardFailure {
    /// The webhook no longer exists (deleted, or its token reset). Every
    /// submission fails the same way until staff point the form at a new one,
    /// so "try again in a moment" only sends the member round a loop.
    Gone,
    /// Anything else: Discord busy, a timeout, a refused body.
    Transient,
}

impl ForwardFailure {
    fn member_notice(self) -> &'static str {
        match self {
            ForwardFailure::Gone => {
                "\u{26A0}\u{FE0F} Your answers couldn't be delivered: the channel this form \
                 sends them to has been removed, so nothing was recorded. Please let the \
                 server's staff know."
            }
            ForwardFailure::Transient => {
                "\u{26A0}\u{FE0F} Your answers couldn't be delivered just now, so nothing was \
                 recorded — please submit the form again in a moment."
            }
        }
    }
}

/// Read Discord's refusal of a webhook execute: `404 Unknown Webhook` (10015)
/// is a deleted webhook, and a `401` is a webhook whose token was reset
/// (50027 Invalid Webhook Token). Both are permanent; nothing else is.
fn classify_forward_refusal(status: u16, body: &str) -> ForwardFailure {
    let code = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("code").and_then(Value::as_u64));
    match (status, code) {
        (404, Some(10015)) | (401, _) => ForwardFailure::Gone,
        _ => ForwardFailure::Transient,
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

fn new_instance_id() -> String {
    // The id is an opaque public binding, not the edit credential.
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).expect("CSPRNG unavailable");
    hex::encode(bytes)
}

fn new_edit_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("CSPRNG unavailable");
    hex::encode(bytes)
}

const EDIT_TOKEN_HEADER: &str = "x-dweeb-plugin-edit-token";

fn edit_token_from_headers(headers: &HeaderMap) -> Option<&str> {
    let token = headers.get(EDIT_TOKEN_HEADER)?.to_str().ok()?;
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())).then_some(token)
}

fn bad_request(message: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Unknown instance." })),
    )
        .into_response()
}

fn edit_forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "This browser does not have edit access. Save again to create a replacement instance."
        })),
    )
        .into_response()
}

fn storage_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "Storage error." })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ModalDef, ModalField, ReplyDef};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A forward destination that counts what it receives and answers with
    /// `status`, plus the plugin state pointing a one-response form at it.
    async fn form_forwarding_to(status: StatusCode) -> (AppState, Arc<AtomicUsize>) {
        form_answered_with(status, "").await
    }

    /// [`form_forwarding_to`], with the destination answering `body` too.
    async fn form_answered_with(
        status: StatusCode,
        body: &'static str,
    ) -> (AppState, Arc<AtomicUsize>) {
        let forwards = Arc::new(AtomicUsize::new(0));
        let counter = forwards.clone();
        let capture = axum::Router::new().route(
            "/api/webhooks/1/x",
            axum::routing::post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (status, body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, capture).await.unwrap() });

        let store = Store::open(":memory:").unwrap();
        let cfg = InstanceConfig {
            modal: ModalDef {
                title: "Application".into(),
                intro: None,
                fields: vec![ModalField {
                    id: "f1".into(),
                    label: "Why".into(),
                    required: true,
                    ..ModalField::default()
                }],
            },
            // Stored directly (validation would demand discord.com) so the
            // forward lands on the local capture server.
            forward_webhook: format!("http://{addr}/api/webhooks/1/x"),
            forward_username: None,
            include_submitter: true,
            limit_one: true,
            reply: ReplyDef {
                payload: None,
                text: Some("Thanks".into()),
            },
        };
        store.create("inst", &"a".repeat(64), &cfg).unwrap();
        let state = AppState {
            store: Arc::new(store),
            http: reqwest::Client::new(),
            config: Arc::new(Config {
                port: 0,
                public_base_url: String::new(),
                discord_public_key: "00".repeat(32),
                dispatcher_forward_secret: None,
                database_path: String::new(),
            }),
            primary_key: ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]).verifying_key(),
        };
        (state, forwards)
    }

    fn submit() -> discord::Interaction {
        serde_json::from_value(json!({
            "type": 5,
            "member": { "user": { "id": "42", "username": "ada" } },
            "data": {
                "custom_id": "modalform:submit:inst",
                "components": [{ "components": [{ "custom_id": "f1", "value": "first" }] }]
            }
        }))
        .unwrap()
    }

    async fn reply_text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body.to_string()
    }

    /// The click-time check only stops someone who already *finished*: a
    /// member with two modals open (two devices, or a second click before
    /// submitting) used to get both answers forwarded.
    #[tokio::test]
    async fn one_response_per_person_is_enforced_at_submit_time() {
        let (state, forwards) = form_forwarding_to(StatusCode::NO_CONTENT).await;
        let first = reply_text(handle_modal_submit(&state, &submit()).await).await;
        assert!(first.contains("Thanks"), "{first}");
        assert!(state.store.has_submitted("inst", "42").unwrap());

        let second = reply_text(handle_modal_submit(&state, &submit()).await).await;
        assert!(second.contains("already submitted"), "{second}");
        assert_eq!(
            forwards.load(Ordering::SeqCst),
            1,
            "only one answer went out"
        );
    }

    /// The Label-shaped submission Discord sends for the upgraded modal: the
    /// answer reaches the destination.
    #[tokio::test]
    async fn a_label_submission_is_forwarded_with_its_answer() {
        let (state, forwards) = form_forwarding_to(StatusCode::NO_CONTENT).await;
        let interaction: discord::Interaction = serde_json::from_value(json!({
            "type": 5,
            "member": { "user": { "id": "43", "username": "lin" } },
            "data": {
                "custom_id": "modalform:submit:inst",
                "components": [
                    { "type": 18, "id": 1, "component": { "type": 4, "id": 2, "custom_id": "f1", "value": "second" } }
                ]
            }
        }))
        .unwrap();
        let data = interaction.data.as_ref().unwrap();
        let cfg = state.store.get("inst").unwrap().unwrap();
        assert_eq!(
            discord::collect_modal_values(data, &cfg.modal),
            vec![("f1".to_string(), "second".to_string())]
        );
        let reply = reply_text(handle_modal_submit(&state, &interaction).await).await;
        assert!(reply.contains("Thanks"), "{reply}");
        assert_eq!(forwards.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_forward_gives_the_claim_back() {
        let (state, forwards) = form_forwarding_to(StatusCode::INTERNAL_SERVER_ERROR).await;
        let reply = reply_text(handle_modal_submit(&state, &submit()).await).await;
        assert!(reply.contains("couldn't be delivered"), "{reply}");
        // Nothing reached the destination, so the member isn't locked out…
        assert!(!state.store.has_submitted("inst", "42").unwrap());
        // …and trying again really does try again.
        let _ = handle_modal_submit(&state, &submit()).await;
        assert_eq!(forwards.load(Ordering::SeqCst), 2);
    }

    /// A deleted destination isn't "just now": the member is told the form
    /// can't deliver and to tell staff, instead of being sent to retry a form
    /// that fails the same way every time.
    #[tokio::test]
    async fn a_deleted_destination_says_so_instead_of_asking_for_a_retry() {
        let (state, forwards) = form_answered_with(
            StatusCode::NOT_FOUND,
            r#"{"message": "Unknown Webhook", "code": 10015}"#,
        )
        .await;
        let reply = reply_text(handle_modal_submit(&state, &submit()).await).await;
        assert!(reply.contains("has been removed"), "{reply}");
        assert!(reply.contains("staff"), "{reply}");
        assert!(!reply.contains("in a moment"), "{reply}");
        assert_eq!(forwards.load(Ordering::SeqCst), 1);
        // Nothing was recorded, so the one response stays theirs.
        assert!(!state.store.has_submitted("inst", "42").unwrap());
    }

    #[test]
    fn only_a_gone_webhook_reads_as_permanent() {
        use ForwardFailure::*;
        let unknown = r#"{"message": "Unknown Webhook", "code": 10015}"#;
        assert_eq!(classify_forward_refusal(404, unknown), Gone);
        assert_eq!(
            classify_forward_refusal(401, r#"{"code": 50027}"#),
            Gone,
            "a reset token"
        );
        // A 404 that isn't Discord's Unknown Webhook (a proxy's page, another
        // code) and every other refusal stay retryable.
        assert_eq!(classify_forward_refusal(404, "<html>"), Transient);
        assert_eq!(
            classify_forward_refusal(404, r#"{"code": 10003}"#),
            Transient
        );
        assert_eq!(classify_forward_refusal(429, ""), Transient);
        assert_eq!(classify_forward_refusal(500, unknown), Transient);
        assert_eq!(
            classify_forward_refusal(400, r#"{"code": 50035}"#),
            Transient
        );
    }
}

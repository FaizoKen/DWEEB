//! DWEEB "Tickets" plugin.
//!
//! Attach it to a **button** ("Open a ticket") or a **string select** (a topic
//! menu) in DWEEB and members can open a private support ticket — no moderator
//! in the loop to create the channel. One small Rust service that is, all at
//! once:
//!   • the plugin **registry** DWEEB reads (`GET /registry.json`),
//!   • the **config iframe** DWEEB embeds (`GET /config.html`),
//!   • the config **API** that iframe talks to (`/api/instances`, `/api/connect`),
//!   • the Discord **interactions** endpoint (`POST /interactions`).
//!
//! Like self-role, this one calls the Discord REST API with a deployment-wide
//! shared bot (`BOT_TOKEN`) — here to create the per-ticket channel, set its
//! permission overwrites (only the opener + staff can see it), post the welcome
//! and controls, and write a transcript on close. That token lives only in the
//! process environment, never per instance and never in the database, and is
//! only ever sent to `discord.com`, so there is no SSRF surface. State (panel
//! configs + open tickets) is a single SQLite file.

mod config;
mod discord;
#[cfg(test)]
mod flow_tests;
mod perms;
mod replay;
mod rest;
mod routes;
mod store;
mod tasks;
mod timefmt;
mod trace;
mod transcript;
mod validate;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    routing::{get, post},
    Router,
};
use tokio::sync::OnceCell;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::rest::Discord;
use crate::routes::AppState;
use crate::store::Store;

fn main() {
    // Right-size the async runtime: this service is I/O-bound and low-QPS, so
    // the default of one worker per CPU just reserves idle thread stacks and
    // per-thread allocator arenas. Default to a single worker; set
    // TOKIO_WORKER_THREADS in the environment to scale up without a rebuild.
    let worker_threads = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(1);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
        .expect("failed to build Tokio runtime")
        .block_on(run());
}

async fn run() {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(1);
        }
    };

    let primary_key = discord::parse_verifying_key(&config.discord_public_key)
        .expect("DISCORD_PUBLIC_KEY must encode a valid Ed25519 point");
    let store = Store::open(&config.database_path).expect("failed to open database");
    // Whatever a restart cut short goes back to where it was: an open in
    // flight is dropped, a close or delete in flight can simply be clicked
    // again. See `Store::recover_interrupted`.
    match store.recover_interrupted() {
        Ok(r) if r != store::Recovery::default() => {
            tracing::info!(?r, "recovered ticket work interrupted by the last shutdown")
        }
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "recover interrupted ticket work"),
    }
    // One client for the config-time probes and the click-time channel work.
    // 2.2s keeps any single call inside Discord's ~3s window even after the
    // dispatcher hop; the multi-call flows defer off that path and give each
    // call longer (see `rest.rs`). It is deliberately SHORTER than the
    // dispatcher's 2.5s forward budget: both were 2.5s, and since this clock
    // starts later the outer one always expired first — a slow Discord then
    // surfaced as the dispatcher's nonspecific "the plugin didn't respond" plus
    // a paging alert, instead of this plugin's own accurate reply. Keep it
    // under FORWARD_BUDGET (plugins/dispatcher/src/main.rs).
    let http = reqwest::Client::builder()
        .timeout(Duration::from_millis(2200))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(16)
        .user_agent(concat!(
            "dweeb-tickets/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/FaizoKen/DWEEB)"
        ))
        .build()
        .expect("failed to build HTTP client");

    let port = config.port;
    let discord = Discord::new(
        http,
        &discord_api_base(),
        config.default_bot_token.as_deref(),
    );
    let state = AppState {
        store: Arc::new(store),
        discord,
        config: Arc::new(config),
        primary_key,
        bot: Arc::new(OnceCell::new()),
        message_content: Arc::new(routes::IntentCache::default()),
        seen_channels: Arc::new(Mutex::new(HashMap::new())),
        delete_grace: Duration::from_secs(discord::DELETE_GRACE_SECS as u64),
        tasks: tasks::Tasks::default(),
    };
    // Learn up front whether transcripts can hold message text, so the first
    // config UI to open can already say. Best-effort; `/api/meta` retries.
    if state.discord.has_token() {
        let st = state.clone();
        tokio::spawn(async move { routes::refresh_message_content(&st).await });
    }

    let tasks = state.tasks.clone();
    let app = app(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind");
    tracing::info!(%addr, "tickets plugin listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");

    // The requests are done; the flows they deferred may not be. Let them
    // finish (a lock half-applied is worse than a deploy a few seconds slower).
    let running = tasks.running();
    if running > 0 {
        tracing::info!(running, "waiting for ticket work to finish before exiting");
        let left = tasks.drain(tasks::DRAIN_DEADLINE).await;
        if left > 0 {
            tracing::warn!(
                left,
                "exiting with ticket work unfinished; the next start recovers it"
            );
        }
    }
}

/// The whole HTTP surface. Its own function so the end-to-end tests drive
/// exactly what production serves.
fn app(state: AppState) -> Router {
    Router::new()
        .route("/health", get(routes::health))
        .route("/registry.json", get(routes::registry))
        .route("/config.html", get(routes::config_html))
        .route("/api/meta", get(routes::meta))
        .route("/api/connect", post(routes::connect))
        .route("/api/instances", post(routes::create_instance))
        .route(
            "/api/instances/:id",
            get(routes::get_instance).put(routes::update_instance),
        )
        .route("/interactions", post(routes::interactions))
        // Unroutable paths answer 404 after draining the body (see `not_found`).
        .fallback(not_found)
        .with_state(state)
        // The registry is fetched cross-origin by DWEEB; the config API is hit
        // by the iframe. Both are public/capability-gated, so a permissive
        // (credential-less) CORS policy is fine.
        .layer(CorsLayer::permissive())
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024))
        .layer(TraceLayer::new_for_http().on_failure(trace::on_failure))
}

/// The Discord API base. Always `discord.com` in a release build; a debug build
/// (`cargo run`) may point `DISCORD_API_BASE` at a local fake Discord to drive
/// the whole plugin by hand. Release builds ignore the variable entirely, so
/// no deployment can be talked into sending the bot token anywhere else.
fn discord_api_base() -> String {
    #[cfg(debug_assertions)]
    if let Ok(base) = std::env::var("DISCORD_API_BASE") {
        let base = base.trim();
        if !base.is_empty() {
            tracing::warn!(%base, "debug build: talking to a Discord stand-in, not discord.com");
            return base.to_string();
        }
    }
    rest::API_BASE.to_string()
}

/// Fallback for a path this service doesn't route: 404 — but only *after* the
/// request body has been read and dropped.
///
/// The drain is the entire point. Axum's default fallback answers without
/// touching the body, so hyper can't reuse the connection and closes it; Caddy,
/// still streaming that body upstream, sees the close as `write: broken pipe`,
/// throws our 404 away, and synthesises a **502** for the client. Caddy logs
/// that at ERROR, and ERROR is the paging channel (`dweeb-alerts`) — so an
/// internet vulnerability scanner POSTing a body at a path we don't serve
/// (`POST /`) paged the maintainer over a request we had already answered
/// correctly. The house rule holds here too: a status code is an alerting
/// decision, and 5xx must mean *our* fault.
///
/// Reading the body first keeps the connection reusable, so the honest 404
/// reaches the client and nothing is logged anywhere. Buffering via `Bytes`
/// rather than streaming the drain is deliberate: it's bounded by the router's
/// `DefaultBodyLimit`, and a body past that limit is one we *want* to hang up on
/// instead of read to the end.
async fn not_found(_drained: axum::body::Bytes) -> impl axum::response::IntoResponse {
    (axum::http::StatusCode::NOT_FOUND, "Not found")
}

/// Resolve on Ctrl-C or (on Unix) SIGTERM. Docker sends SIGTERM on
/// `stop`/`compose down`, so without the SIGTERM arm a redeploy would hard-kill
/// this service after the grace timeout instead of letting it drain.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutting down");
}

//! ClownNotes server: REST API, realtime sync, MCP endpoint and the web app's files.
//!
//! Configuration is read from the environment:
//!
//! - `CLOWN_BIND` — address to listen on (default `0.0.0.0:8787`).
//! - `CLOWN_DATA_DIR` — where the database lives (default `./data`).
//! - `CLOWN_WEB_DIR` — the built web app to serve (default `./web`).
//! - `CLOWN_MAX_UPLOAD_MB` — the largest file that can be uploaded (default 1024).
//! - `CLOWN_ADMIN_USER`, `CLOWN_ADMIN_PASSWORD` — the first administrator,
//!   created only while there are no users. Without them a random password is
//!   generated and printed once.
//! - `CLOWN_GITHUB_CLIENT_ID`, `CLOWN_GITHUB_CLIENT_SECRET`, `CLOWN_PUBLIC_URL`,
//!   `CLOWN_CLIENT_ORIGINS`, `CLOWN_GITHUB_URL`, `CLOWN_GITHUB_API_URL` —
//!   signing in with GitHub, see [`github`].

mod api;
mod auth;
mod blobs;
mod comments;
mod inbox;
mod error;
mod export;
mod github;
mod hub;
mod import;
mod import_md;
mod mcp;
mod ops;
mod store;
mod tasks;
mod ws;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::post;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::hub::Hub;
use crate::store::Store;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub hub: Arc<Hub>,
    pub blobs: Arc<blobs::BlobStore>,
    /// Set when GitHub sign-in is configured.
    pub github: Option<Arc<github::Github>>,
}

pub fn app(state: AppState, web_dir: Option<PathBuf>) -> Router {
    let mut router = Router::new()
        .nest("/api", api::router())
        .route("/mcp", post(mcp::handler).get(mcp::no_stream));
    if let Some(dir) = web_dir {
        let index = ServeFile::new(dir.join("index.html"));
        let files = Router::new()
            .fallback_service(ServeDir::new(dir).precompressed_gzip().fallback(index))
            .layer(axum::middleware::map_response(web_cache_control));
        router = router.fallback_service(files);
    }
    // A client served from somewhere else (a static host, a desktop webview)
    // may talk to this server. That is safe to allow from any origin because
    // nothing here is authorised by cookies: every request carries its token.
    let cors = CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any);
    router.layer(cors).layer(TraceLayer::new_for_http()).with_state(state)
}

/// The app's own files are checked with the server on every load, so a new
/// version is picked up at once; unchanged files cost a 304 and no download.
/// Icons never change under the same name and may be kept for a day.
async fn web_cache_control(
    uri: axum::http::Uri,
    mut response: axum::response::Response,
) -> axum::response::Response {
    let value = if uri.path().starts_with("/assets/") { "public, max-age=86400" } else { "no-cache" };
    if response.status().is_success() || response.status() == axum::http::StatusCode::NOT_MODIFIED {
        response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static(value));
    }
    response
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn bootstrap_admin(store: &Store) -> anyhow::Result<()> {
    if store.user_count().map_err(|e| anyhow::anyhow!("{e:?}"))? > 0 {
        return Ok(());
    }
    let username = env("CLOWN_ADMIN_USER").unwrap_or_else(|| "admin".to_owned());
    let (password, generated) = match env("CLOWN_ADMIN_PASSWORD") {
        Some(password) => (password, false),
        None => (store::new_id(), true),
    };
    let hash = auth::hash_password(&password).map_err(|e| anyhow::anyhow!(e.message()))?;
    store.create_user(&username, "Administrator", &hash, true).map_err(|e| anyhow::anyhow!(e.message()))?;
    if generated {
        // Printed once, on first start only; it is not stored anywhere readable.
        eprintln!("\n  Created the first administrator.\n    username: {username}\n    password: {password}\n  Sign in and change it.\n");
    } else {
        tracing::info!("created the first administrator \"{username}\"");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_max_level(tracing::Level::INFO).init();

    let data_dir = PathBuf::from(env("CLOWN_DATA_DIR").unwrap_or_else(|| "data".to_owned()));
    std::fs::create_dir_all(&data_dir)?;
    let store = Arc::new(Store::open(&data_dir.join("clownnotes.db")).map_err(|e| anyhow::anyhow!("{e:?}"))?);
    bootstrap_admin(&store)?;

    let max_upload_mb: u64 = env("CLOWN_MAX_UPLOAD_MB").and_then(|v| v.parse().ok()).unwrap_or(1024);
    let blobs = Arc::new(blobs::BlobStore::new(data_dir.join("blobs"), max_upload_mb * 1024 * 1024)?);
    blobs.sweep(&store);

    let hub = Arc::new(Hub::new(store.clone()));
    tokio::spawn({
        let hub = hub.clone();
        async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tick.tick().await;
                let hub = hub.clone();
                let _ = tokio::task::spawn_blocking(move || hub.flush()).await;
            }
        }
    });

    tokio::spawn({
        let hub = hub.clone();
        async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tick.tick().await;
                hub.tell_tasks_changed();
            }
        }
    });

    // Pages stay in the trash for TRASH_KEEP_DAYS, then go for good.
    tokio::spawn({
        let (store, hub) = (store.clone(), hub.clone());
        async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tick.tick().await;
                let (store, hub) = (store.clone(), hub.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    let before = store::now_ms() - clown_core::TRASH_KEEP_MS;
                    match store.purge_trash(None, Some(before)) {
                        Ok(gone) if !gone.is_empty() => {
                            hub.forget(&gone);
                            tracing::info!(
                                "pages deleted for good after {} days in the trash: {}",
                                clown_core::TRASH_KEEP_DAYS,
                                gone.len()
                            );
                        }
                        Ok(_) => {}
                        Err(e) => tracing::error!("emptying old trash failed: {e:?}"),
                    }
                })
                .await;
            }
        }
    });

    let web_dir = PathBuf::from(env("CLOWN_WEB_DIR").unwrap_or_else(|| "web".to_owned()));
    let web_dir = if web_dir.join("index.html").is_file() {
        Some(web_dir)
    } else {
        tracing::warn!("no web app at {}; serving the API only", web_dir.display());
        None
    };

    let github = github::GithubConfig::from_env(env).map_err(|e| anyhow::anyhow!(e))?.map(|config| {
        tracing::info!("GitHub sign-in is on; its callback is {}/api/auth/github/callback", config.public_url);
        Arc::new(github::Github::new(config))
    });

    let addr: SocketAddr = env("CLOWN_BIND").unwrap_or_else(|| "0.0.0.0:8787".to_owned()).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("listening on http://{addr}");
    let state = AppState { store, hub: hub.clone(), blobs, github };
    axum::serve(listener, app(state, web_dir))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    hub.flush();
    Ok(())
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM (what `docker stop` sends).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

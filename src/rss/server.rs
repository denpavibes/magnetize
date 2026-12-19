//! Minimal `axum` server exposing `GET /feed/{token}`.
//!
//! A wrong or missing token answers `404 Not Found` with an empty body —
//! byte-identical to the unknown-route case, so the route leaks neither
//! authentication hints nor the token. The success path renders the live job
//! table through [`crate::rss::xml::render_feed`].

use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{
    config::RssConfig,
    error::{MagnetizeError, Result},
    manager::JobManager,
    rss::{auth::verify_token, xml::render_feed},
};

/// Shared state handed to the route handler.
#[derive(Clone)]
struct AppState {
    manager: Arc<JobManager>,
    cfg: RssConfig,
    allowed_user_ids: Vec<i64>,
}

/// Builds the feed router serving `GET /feed/{token}`.
///
/// `axum` 0.8 (`matchit` 0.8) path parameters use the `{token}` brace
/// syntax, not `:token`.
pub fn router(manager: Arc<JobManager>, cfg: RssConfig, allowed_user_ids: Vec<i64>) -> Router {
    Router::new()
        .route(
            "/feed/{token}",
            get(
                |Path(token): Path<String>, State(state): State<AppState>| async move {
                    serve_feed(&state, &token).await
                },
            ),
        )
        .with_state(AppState {
            manager,
            cfg,
            allowed_user_ids,
        })
}

/// Binds the feed listener upfront so startup errors surface before the
/// Telegram dispatcher starts.
pub async fn bind(bind_addr: &str) -> Result<TcpListener> {
    TcpListener::bind(bind_addr)
        .await
        .map_err(|err| MagnetizeError::io(bind_addr, err))
}

/// Serves `app` on `listener` until `shutdown` is cancelled, then drains
/// gracefully.
pub async fn serve(listener: TcpListener, app: Router, shutdown: CancellationToken) -> Result<()> {
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .map_err(|err| MagnetizeError::Http(format!("rss server failed: {err}")))
}

/// Serves a single feed request: 404 (empty body) on a bad token, otherwise
/// the rendered feed with strict cache and sniffing headers.
async fn serve_feed(state: &AppState, token: &str) -> Response {
    if !verify_token(&state.cfg.secret, &state.allowed_user_ids, token) {
        return not_found();
    }
    let jobs = state.manager.list_jobs().await;
    let body = render_feed(&state.cfg.public_url, &jobs, state.cfg.max_items);
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/rss+xml; charset=utf-8"),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    (StatusCode::OK, headers, body).into_response()
}

/// The 404 answer for unknown or unauthenticated feed paths. A bare
/// `StatusCode` (no body part) keeps the response header-identical to the
/// router's unknown-route 404 — `(status, "").into_response()` would inject
/// a `content-type: text/plain; charset=utf-8` header the router omits.
fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

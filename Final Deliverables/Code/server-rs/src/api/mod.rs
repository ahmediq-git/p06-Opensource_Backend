//! Router assembly.
//!
//! Mirrors `src/index.ts`: everything under `/api`, permissive CORS, static
//! files served from `dist/`, then the routers.
//!
//! The one structural change is where authorisation lives. The original ran a
//! single global middleware that guessed at intent from the request URL. Here
//! the administrative routers carry a `require_admin` layer, so a route added
//! to one of them is protected by construction, and the record and collection
//! routes call `AppState::authorize` with an explicit collection and action.

use axum::Router;
use axum::http::{HeaderValue, Method, header};
use axum::routing::get;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;

use crate::middleware;
use crate::state::AppState;

pub mod admin_ui;
pub mod auth;
pub mod collections;
pub mod files;
pub mod misc;
pub mod record;
pub mod rules;

pub fn build(state: AppState) -> Router {
    // `origin: '*'` with `credentials: false`, as in the original.
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_headers(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::OPTIONS,
            Method::DELETE,
            Method::PUT,
            Method::PATCH,
        ])
        .expose_headers(Any)
        .max_age(std::time::Duration::from_secs(600));

    // Routers reachable only by an administrator. Grouping them means the
    // check cannot be forgotten when a route is added.
    let admin_only = Router::new()
        .nest("/admin_ui", admin_ui::router())
        .nest("/rules", rules::router())
        .nest("/schema", misc::schema_router())
        .nest("/index", misc::index_router())
        .nest("/functions", misc::functions_router())
        .layer(axum::middleware::from_fn(middleware::require_admin));

    let api = Router::new()
        .route("/", get(|| async { "Hello world" }))
        .nest("/record", record::router())
        .nest("/collections", collections::router())
        .nest("/auth", auth::router())
        .nest("/files", files::router())
        .nest("/mail", misc::mail_router())
        .nest("/stress", misc::stress_router())
        .merge(admin_only)
        // Applied bottom-up: identity is resolved first, then the request is
        // logged around the handler.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::log_requests,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::parse_auth_header,
        ));

    // The admin UI's built assets. The original rewrote `/api/...` prefixes on
    // the way through; `ServeDir` under the same nest does the same job.
    let static_dir = std::env::var("EZBASE_STATIC_DIR").unwrap_or_else(|_| "dist".into());

    Router::new()
        .nest("/api", api)
        // Hono's `basePath("/api")` answered the trailing-slash form too;
        // axum's `nest` only matches `/api`, so it is registered explicitly.
        .route("/api/", get(|| async { "Hello world" }))
        .fallback_service(ServeDir::new(static_dir).append_index_html_on_directories(true))
        .layer(cors)
        .with_state(state)
}

/// `Content-Type: application/json` for handlers that build responses by hand.
pub fn json_content_type() -> HeaderValue {
    HeaderValue::from_static("application/json")
}

/// Re-exported so `main` can log the header name it accepts.
pub const AUTHORIZATION: header::HeaderName = header::AUTHORIZATION;

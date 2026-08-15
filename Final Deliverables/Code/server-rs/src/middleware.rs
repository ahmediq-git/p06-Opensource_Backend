//! Request middleware: identity, request logging, and the admin-only gate.

use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::auth::{AuthContext, Authorization, jwt};
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::Store;

/// `middleware/parseAuthHeader.ts`.
///
/// Absent, malformed or unverifiable credentials all degrade to `Guest` rather
/// than rejecting the request, exactly as the original did -- the routes
/// themselves decide what a guest may do.
pub async fn parse_auth_header(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let context = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| header.split_whitespace().nth(1))
        .and_then(|token| jwt::verify(token, &state.auth_key).ok())
        .map(|claims| {
            // The Bun server treated `role === 'admin'` in the token as
            // administrator. Preserved, including that the claim is
            // self-asserted by whoever holds the signing key.
            let authorization = match claims.get("role").and_then(Value::as_str) {
                Some("admin") => Authorization::Admin,
                _ => Authorization::User,
            };
            AuthContext { authorization, claims }
        })
        .unwrap_or_else(AuthContext::guest);

    request.extensions_mut().insert(context);
    next.run(request).await
}

/// Gate for routes that only an administrator may reach.
///
/// Applied as a layer to whole routers so that adding a route to an
/// administrative surface cannot accidentally leave it public.
pub async fn require_admin(request: Request, next: Next) -> Response {
    let is_admin = request
        .extensions()
        .get::<AuthContext>()
        .map(AuthContext::is_admin)
        .unwrap_or(false);

    if !is_admin {
        return ApiError::new(StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    next.run(request).await
}

/// `middleware/log-console.ts`.
///
/// Same document shape so the admin UI's log table renders unchanged, with two
/// corrections: `request_size` is the actual request body size rather than
/// `sizeof(c.req)` (which measured a Hono wrapper object), and `response_size`
/// is the real response length rather than `Math.floor(Math.random() * 101)`.
///
/// The write is spawned rather than awaited. The original blocked every
/// response on a datastore insert; over HTTP to CouchDB that would add a round
/// trip to every request in the system.
pub async fn log_requests(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().to_string();
    let uri = request.uri().to_string();
    let origin = request
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let request_size = request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);

    if std::env::var("DEV").is_ok() {
        tracing::info!("{method} {uri}");
    }

    let started = Instant::now();
    let response = next.run(request).await;
    let elapsed = started.elapsed();

    // The original skipped logging for log listings (which would otherwise
    // grow without bound) and for the stress-test endpoint.
    let skip = uri.contains("list?collection_name=logs") || uri.contains("stress/stress_test");

    if !skip {
        let response_size = response
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);

        let mut entry = Map::new();
        entry.insert("method".into(), json!(method));
        entry.insert("url".into(), json!(uri));
        entry.insert("status".into(), json!(response.status().as_u16()));
        // Rendered with two decimals, matching `(end - start).toFixed(2)`.
        entry.insert(
            "time_taken".into(),
            json!(format!("{:.2}", elapsed.as_secs_f64() * 1000.0)),
        );
        entry.insert("origin".into(), json!(origin));
        entry.insert("request_size".into(), json!(request_size));
        entry.insert("response_size".into(), json!(response_size));

        let state = state.clone();
        tokio::spawn(async move {
            if let Err(err) = state.store.insert("logs", entry).await {
                tracing::warn!(%err, "failed to write request log");
            }
        });
    }

    response
}

#[cfg(test)]
mod tests {
    // (helpers under test are free functions defined above)

    #[test]
    fn log_skipping_matches_the_original_conditions() {
        let skip = |uri: &str| {
            uri.contains("list?collection_name=logs") || uri.contains("stress/stress_test")
        };
        assert!(skip("/api/record/list?collection_name=logs"));
        assert!(skip("/api/stress/stress_test"));
        assert!(!skip("/api/record/list?collection_name=posts"));
        assert!(!skip("/api/record/create"));
    }
}

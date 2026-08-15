//! `/api/admin_ui/*` -- `routers/admin-ui.ts`.
//!
//! Every route here is administrator-only. In the original none of them were:
//! the permission middleware matched only a handful of `/api/record/*` URLs,
//! so `GET /api/admin_ui/settings` handed the SMTP password, the Azure account
//! key and connection string, the Google OAuth client secret and every admin's
//! password hash to any unauthenticated caller. Responses are also redacted
//! independently of the permission check, so a regression in one is not enough
//! to leak credentials.

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::admins;
use crate::config::{merge_redactions, redacted_settings};
use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/settings", get(get_settings).put(put_settings))
        .route("/settings/{setting_name}", get(get_setting))
}

/// The whole configuration document, with credentials replaced by a
/// placeholder and `admins` populated from `ezsys_admins` without hashes.
async fn get_settings(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let mut settings = state.config.snapshot().await;
    settings.insert(
        "admins".into(),
        Value::Array(admins::redacted_list(&state.store).await),
    );
    settings.remove("_rev");

    ok(Value::Object(redacted_settings(&settings)))
}

async fn get_setting(
    State(state): State<AppState>,
    Path(setting_name): Path<String>,
) -> ApiResult<ApiOk<Value>> {
    if setting_name == "admins" {
        return ok(Value::Array(admins::redacted_list(&state.store).await));
    }

    let mut settings = state.config.snapshot().await;
    settings.remove("_rev");
    let redacted = redacted_settings(&settings);

    // The original treated any falsy value as "Failed to get setting".
    match redacted.get(&setting_name) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {
            Err(ApiError::soft("Failed to get setting"))
        }
        Some(value) => ok(value.clone()),
    }
}

#[derive(Deserialize)]
struct SettingUpdate {
    setting_name: Option<String>,
    value: Option<Value>,
}

async fn put_settings(
    State(state): State<AppState>,
    Json(body): Json<SettingUpdate>,
) -> ApiResult<ApiOk<Value>> {
    let name = body
        .setting_name
        .ok_or_else(|| ApiError::soft("Failed to get setting"))?;
    let mut value = body
        .value
        .ok_or_else(|| ApiError::soft("Failed to get setting"))?;

    let current = state.config.snapshot().await;

    // Only keys that already exist may be written, as in the original.
    if !current.contains_key(&name) {
        return Err(ApiError::soft("Failed to get setting"));
    }

    // `collections` is maintained by the collection routes; letting it be
    // overwritten here would desynchronise the config document from the
    // databases that actually exist.
    if name == "collections" || name == "admins" {
        return Err(ApiError::soft("Setting is not directly writable"));
    }

    // A client that GETs settings and PUTs them back sends the redaction
    // placeholder; swap the real secrets back in rather than destroying them.
    if let Some(existing) = current.get(&name).and_then(Value::as_object) {
        merge_redactions(existing, &mut value);
    }

    state
        .config
        .mutate(&json!({ "$set": { &name: value } }))
        .await
        .map_err(|err| ApiError::soft(err.to_string()))?;

    ok(json!("Settings updated"))
}

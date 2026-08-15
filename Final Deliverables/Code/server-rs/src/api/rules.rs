//! `/api/rules/*` -- `routers/rules.ts`. Administrator-only.

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};

use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::query::Query;
use crate::rules::{RulesSpec, construct_rules_memory_object};
use crate::state::AppState;
use crate::store::{FindOptions, Store, UpdateOptions};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/get_rules", get(get_rules))
        .route("/update_rules", post(update_rules))
}

async fn get_rules(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let spec = state.rules.spec().await;
    ok(Value::Object(spec.to_document()))
}

/// Replaces the rule specification and recomputes the `user_rules` rows.
///
/// The recomputation is kept because the collection is part of the observable
/// surface, but authorisation no longer reads it -- rules are evaluated from
/// memory per request -- so a partial failure here can no longer leave a user
/// authorised against a stale matrix. The rows are also written in one bulk
/// operation rather than one HTTP request per user.
async fn update_rules(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> ApiResult<ApiOk<Value>> {
    let Some(document) = body.as_object() else {
        return Err(ApiError::unauthorized("Invalid Rules provided"));
    };

    let spec = RulesSpec::from_document(document);
    state
        .rules
        .replace(spec.clone())
        .await
        .map_err(|_| ApiError::internal("Internal server Error"))?;

    // Recompute every user's cached matrix.
    let users = state
        .store
        .find("users", &Query::All, &FindOptions::default())
        .await
        .map_err(|_| ApiError::internal("Internal server Error"))?
        .docs;

    let by_email: Map<String, Value> = users
        .iter()
        .filter_map(|user| {
            let email = user.get("email")?.as_str()?.to_string();
            let metadata = user.get("user_metadata").cloned().unwrap_or(json!({}));
            Some((email, metadata))
        })
        .collect();

    let existing = state
        .store
        .find("user_rules", &Query::All, &FindOptions::default())
        .await
        .map_err(|_| ApiError::internal("Internal server Error"))?
        .docs;

    let mut updated = Vec::new();
    for mut row in existing {
        let Some(email) = row.get("email").and_then(Value::as_str) else { continue };
        let Some(metadata) = by_email.get(email) else { continue };

        row.insert(
            "permission".into(),
            Value::Object(construct_rules_memory_object(metadata, &spec)),
        );
        row.insert("updatedAt".into(), json!(crate::config::now_iso()));
        updated.push(row);
    }

    if !updated.is_empty() {
        let db = state.store.db_for("user_rules");
        if let Err(err) = state.store.client().bulk_docs(&db, updated).await {
            tracing::warn!(%err, "failed to recompute user_rules rows");
        }
    }

    ok(json!("Updated Rules successfully"))
}

/// Kept for parity with the original's option plumbing.
#[allow(dead_code)]
fn default_update_options() -> UpdateOptions {
    UpdateOptions::default()
}

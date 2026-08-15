//! `/api/collections/*` -- `routers/collection-crud.ts`.

use axum::Extension;
use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::AuthContext;
use crate::config::CollectionType;
use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::rules::{Action, RulesSpec};
use crate::state::AppState;
use crate::store::{Store, StoreError, names};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/create", post(create))
        // Two segments, so this does not collide with `/{collection_name}`.
        .route("/force/{name}", delete(force_delete))
        .route("/{collection_name}", delete(remove))
}

/// `GET /api/collections` -- every collection except the system ones the admin
/// UI does not show. `users` is deliberately *not* filtered, matching the
/// original.
async fn list(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let names: Vec<Value> = state
        .config
        .collection_names()
        .await
        .into_iter()
        .filter(|name| !names::HIDDEN_COLLECTIONS.contains(&name.as_str()))
        .map(Value::String)
        .collect();

    ok(Value::Array(names))
}

#[derive(Deserialize)]
struct CreateBody {
    collection_name: Option<String>,
}

async fn create(
    State(state): State<AppState>,
    Json(body): Json<CreateBody>,
) -> ApiResult<ApiOk<Value>> {
    let name = body
        .collection_name
        .ok_or_else(|| ApiError::internal("Failed to create collection"))?;

    if let Err(reason) = names::validate_collection_name(&name) {
        return Err(ApiError::internal(reason));
    }

    match state.store.create_collection(&name).await {
        Ok(()) => {}
        Err(StoreError::CollectionExists(_)) => {
            return Err(ApiError::internal("Collection already exists"));
        }
        Err(err) => return Err(ApiError::internal(err.to_string())),
    }

    if state.config.has_collection(&name).await {
        return Err(ApiError::internal("Collection already exists"));
    }

    state
        .config
        .add_collection(&name, CollectionType::User)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    // "when collection is created, we need an entry in rules"
    let mut spec = state.rules.spec().await;
    spec.user_rules.insert(name.clone(), RulesSpec::seed_user_rule());
    spec.default_rule_object
        .insert(name.clone(), RulesSpec::default_permissions_for_new_collection());
    state
        .rules
        .replace(spec)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(json!("Collection created successfully"))
}

async fn remove(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(collection_name): Path<String>,
) -> ApiResult<ApiOk<Value>> {
    state
        .authorize(&auth, &collection_name, Action::DeleteCollection)
        .await?;
    drop_collection(&state, &collection_name).await
}

/// `DELETE /api/collections/force/{name}`.
///
/// This route threw on every call in the original: its handler referenced an
/// undefined `collection_name` while the path parameter was named `name`, so
/// it always fell into the catch and answered "Failed to delete collection".
/// Implemented here as the name implies.
async fn force_delete(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(name): Path<String>,
) -> ApiResult<ApiOk<Value>> {
    state.authorize(&auth, &name, Action::DeleteCollection).await?;
    drop_collection(&state, &name).await
}

async fn drop_collection(state: &AppState, name: &str) -> ApiResult<ApiOk<Value>> {
    if names::HIDDEN_COLLECTIONS.contains(&name) || name == "users" {
        // The original would happily unlink `config.json` out from under
        // itself; system collections are not deletable here.
        return Err(ApiError::internal("Failed to delete collection"));
    }

    if !state.config.has_collection(name).await {
        return Err(ApiError::internal("Failed to delete collection"));
    }

    state
        .store
        .drop_collection(name)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    state
        .config
        .remove_collection(name)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    let mut spec = state.rules.spec().await;
    spec.user_rules.remove(name);
    spec.default_rule_object.remove(name);
    state
        .rules
        .replace(spec)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(json!(true))
}

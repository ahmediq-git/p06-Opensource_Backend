//! `/api/record/*` -- `routers/record-crud.ts`.

use std::collections::HashMap;

use axum::Extension;
use axum::extract::{Query as UrlQuery, State};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::query::{Query, SortSpec};
use crate::rules::Action;
use crate::state::AppState;
use crate::store::{FindOptions, Store, UpdateOptions};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/create", post(create))
        .route("/read", get(read))
        .route("/sdk-update", patch(sdk_update))
        .route("/update", patch(update))
        .route("/delete", delete(remove))
        .route("/list", get(list))
        .route("/count", get(count))
}

/// CouchDB's `_rev` has no NeDB equivalent, so it is stripped on the way out
/// and record documents look exactly as they did before. Set
/// `EZBASE_EXPOSE_REV=1` to keep it, which is what a client wanting optimistic
/// concurrency would want.
fn strip_rev(mut doc: Map<String, Value>) -> Map<String, Value> {
    if std::env::var("EZBASE_EXPOSE_REV").as_deref() != Ok("1") {
        doc.remove("_rev");
    }
    doc
}

fn strip_revs(docs: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
    docs.into_iter().map(strip_rev).collect()
}

/// An optional ceiling on `list` responses. Unset by default, because the
/// original returned everything and a silent truncation would be a behaviour
/// change; operators who want the guard rail can opt in.
fn default_list_limit() -> Option<u64> {
    std::env::var("EZBASE_DEFAULT_LIST_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
}

// ---------------------------------------------------------------------------
// create
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateBody {
    collection_name: Option<String>,
    query: Option<Value>,
}

async fn create(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<CreateBody>,
) -> ApiResult<ApiOk<Value>> {
    // Validation order and messages follow the original, though every failure
    // there collapsed to the same "Failed to create record" 500.
    let failed = |_: ApiError| ApiError::internal("Failed to create record");

    let collection = body
        .collection_name
        .ok_or_else(|| ApiError::internal("Failed to create record"))?;
    let record = body
        .query
        .ok_or_else(|| ApiError::internal("Failed to create record"))?;
    let Some(record) = record.as_object().cloned() else {
        return Err(ApiError::internal("Failed to create record"));
    };

    if AppState::is_protected_collection(&collection) {
        return Err(ApiError::forbidden("Collection is not writable"));
    }

    state
        .authorize(&auth, &collection, Action::CreateRecord)
        .await?;

    // "check if collection exists, if not, deny the request"
    if !state.config.has_collection(&collection).await {
        return Err(ApiError::internal("Failed to create record"));
    }

    let created = state
        .store
        .insert(&collection, record)
        .await
        .map_err(|err| failed(err.into()))?;

    // The Bun server emitted the realtime event here. The CouchDB `_changes`
    // feed reports it instead, so no explicit broadcast is needed -- and a
    // write that bypasses this route is no longer invisible to subscribers.

    ok(Value::Object(strip_rev(created)))
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ReadParams {
    collection_name: Option<String>,
    query: Option<String>,
    #[serde(default)]
    embed: Option<String>,
}

async fn read(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    UrlQuery(params): UrlQuery<ReadParams>,
) -> ApiResult<ApiOk<Value>> {
    let raw_query = params
        .query
        .ok_or_else(|| ApiError::internal("No query provided"))?;
    let collection = params
        .collection_name
        .ok_or_else(|| ApiError::internal("No collection name provided"))?;

    state.authorize(&auth, &collection, Action::ReadRecord).await?;

    let parsed: Value = serde_json::from_str(&raw_query)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let query = Query::parse(&parsed).map_err(|err| ApiError::internal(err.to_string()))?;

    let found = state
        .store
        .find_one(&collection, &query)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    let Some(record) = found else {
        return ok(Value::Null);
    };

    let mut record = strip_rev(record);

    // The original iterated `record[i]` over a single document here, so
    // `embed=true` silently did nothing on this route. Implemented as
    // intended; `/list` behaves the same way it always did.
    if params.embed.as_deref() == Some("true") {
        embed_foreign_keys(&state, std::slice::from_mut(&mut record)).await;
    }

    ok(Value::Object(record))
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SdkUpdateBody {
    collection_name: Option<String>,
    query: Option<Value>,
    new_record: Option<Value>,
    #[serde(default)]
    options: Option<Value>,
}

async fn sdk_update(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<SdkUpdateBody>,
) -> ApiResult<ApiOk<Value>> {
    let collection = body
        .collection_name
        .ok_or_else(|| ApiError::internal("No collection name provided"))?;
    let raw_query = body.query.unwrap_or_else(|| json!({}));

    // "check if query object is empty" -- the original compared the
    // stringified body against "{}".
    if raw_query.as_object().map(|o| o.is_empty()).unwrap_or(false) {
        return Err(ApiError::internal("No query provided"));
    }

    // This route was not covered by the original permission middleware at all;
    // it is checked here like every other write.
    if AppState::is_protected_collection(&collection) {
        return Err(ApiError::forbidden("Collection is not writable"));
    }
    state.authorize(&auth, &collection, Action::UpdateRecord).await?;

    let new_record = body
        .new_record
        .ok_or_else(|| ApiError::internal("No new record provided"))?;

    let query = Query::parse(&raw_query).map_err(|err| ApiError::internal(err.to_string()))?;
    let options: UpdateOptions = body
        .options
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();

    state
        .store
        .update(&collection, &query, &new_record, options)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    // The original echoed the request's `new_record` rather than the stored
    // document. Preserved.
    ok(new_record)
}

#[derive(Deserialize)]
struct UpdateBody {
    collection_name: Option<String>,
    id: Option<Value>,
    new_record: Option<Value>,
}

async fn update(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<UpdateBody>,
) -> ApiResult<ApiOk<Value>> {
    let collection = body
        .collection_name
        .ok_or_else(|| ApiError::internal("No collection name provided"))?;
    let id = body.id.ok_or_else(|| ApiError::internal("No id provided"))?;
    let new_record = body
        .new_record
        .ok_or_else(|| ApiError::internal("New record must be an object"))?;

    if !new_record.is_object() {
        return Err(ApiError::internal("New record must be an object"));
    }

    if AppState::is_protected_collection(&collection) {
        return Err(ApiError::forbidden("Collection is not writable"));
    }
    state.authorize(&auth, &collection, Action::UpdateRecord).await?;

    // The original read `id._id`, so callers send `{ id: { _id: "..." } }`.
    // A bare string is accepted too, since that is what the parameter name
    // suggests and it costs nothing.
    let document_id = match &id {
        Value::String(value) => value.clone(),
        Value::Object(map) => map
            .get("_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("No id provided"))?
            .to_string(),
        _ => return Err(ApiError::internal("No id provided")),
    };

    let query = Query::parse(&json!({ "_id": document_id }))
        .map_err(|err| ApiError::internal(err.to_string()))?;

    state
        .store
        .update(&collection, &query, &new_record, UpdateOptions::default())
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(new_record)
}

// ---------------------------------------------------------------------------
// delete
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct DeleteBody {
    collection_name: Option<String>,
    query: Option<Value>,
    #[serde(default)]
    #[serde(rename = "queryOptions")]
    query_options: Option<Value>,
}

async fn remove(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<DeleteBody>,
) -> ApiResult<ApiOk<Value>> {
    let collection = body
        .collection_name
        .ok_or_else(|| ApiError::internal("No collection name provided"))?;
    let raw_query = body
        .query
        .ok_or_else(|| ApiError::internal("No query provided"))?;
    if !raw_query.is_object() {
        return Err(ApiError::internal("Query must be an object"));
    }

    if AppState::is_protected_collection(&collection) {
        return Err(ApiError::forbidden("Collection is not writable"));
    }
    state.authorize(&auth, &collection, Action::DeleteRecord).await?;

    // The SDK sends `queryOptions` as a bare boolean, which NeDB read as an
    // options object whose `.multi` was `undefined` -- so `deleteRecord(...,
    // true)` never actually deleted more than one document. Reproduced: only
    // an object with `multi: true` enables a multi-delete.
    let multi = body
        .query_options
        .as_ref()
        .and_then(|options| options.get("multi"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let query = Query::parse(&raw_query).map_err(|err| ApiError::internal(err.to_string()))?;

    let removed = state
        .store
        .remove(&collection, &query, multi)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(json!(removed))
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ListParams {
    collection_name: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default, rename = "queryOptions")]
    query_options: Option<String>,
    #[serde(default)]
    embed: Option<String>,
}

#[derive(Deserialize, Default)]
struct ListOptions {
    #[serde(default)]
    sort: Option<Value>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    offset: Option<u64>,
}

async fn list(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    UrlQuery(params): UrlQuery<ListParams>,
) -> ApiResult<ApiOk<Value>> {
    let collection = params
        .collection_name
        .ok_or_else(|| ApiError::internal("No collection name provided"))?;

    state.authorize(&auth, &collection, Action::ReadRecord).await?;

    let raw_query: Value = match params.query.as_deref() {
        Some(text) if !text.is_empty() => {
            serde_json::from_str(text).map_err(|err| ApiError::internal(err.to_string()))?
        }
        _ => json!({}),
    };
    let options: ListOptions = match params.query_options.as_deref() {
        Some(text) if !text.is_empty() => {
            serde_json::from_str(text).map_err(|err| ApiError::internal(err.to_string()))?
        }
        _ => ListOptions::default(),
    };

    let query = Query::parse(&raw_query).map_err(|err| ApiError::internal(err.to_string()))?;

    let sort = match &options.sort {
        Some(sort) => Some(SortSpec::parse(sort).map_err(|err| ApiError::internal(err.to_string()))?),
        None => None,
    };

    // NeDB treats `limit: 0` as "no limit" (its cursor only applies a limit
    // when the value is truthy), and the admin UI relies on that.
    let limit = match options.limit {
        Some(0) | None => default_list_limit(),
        Some(limit) => Some(limit),
    };
    let offset = match options.offset {
        Some(0) | None => None,
        Some(offset) => Some(offset),
    };

    let page = state
        .store
        .find(
            &collection,
            &query,
            &FindOptions { sort, limit, skip: offset, ..Default::default() },
        )
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    let mut records = strip_revs(page.docs);

    if params.embed.as_deref() == Some("true") {
        embed_foreign_keys(&state, &mut records).await;
    }

    ok(Value::Array(records.into_iter().map(Value::Object).collect()))
}

// ---------------------------------------------------------------------------
// count
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CountParams {
    collection_name: Option<String>,
    #[serde(default)]
    query: Option<String>,
}

async fn count(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    UrlQuery(params): UrlQuery<CountParams>,
) -> ApiResult<ApiOk<Value>> {
    // The original returned HTTP 200 with a non-null `error` on failure here,
    // unlike its siblings. Preserved via `ApiError::soft`.
    let collection = params
        .collection_name
        .ok_or_else(|| ApiError::soft("Failed to count records"))?;

    // Not checked at all in the original -- `/api/record/count` matched none
    // of the middleware's URL substrings.
    state.authorize(&auth, &collection, Action::ReadRecord).await?;

    let raw_query: Value = match params.query.as_deref() {
        Some(text) if !text.is_empty() => {
            serde_json::from_str(text).map_err(|_| ApiError::soft("Failed to count records"))?
        }
        _ => json!({}),
    };

    let query =
        Query::parse(&raw_query).map_err(|_| ApiError::soft("Failed to count records"))?;

    let total = state
        .store
        .count(&collection, &query)
        .await
        .map_err(|_| ApiError::soft("Failed to count records"))?;

    ok(json!({ "query": raw_query, "count": total }))
}

// ---------------------------------------------------------------------------
// foreign key embedding
// ---------------------------------------------------------------------------

/// Expands `{ type: "foreign_key", collection, ref }` fields into the
/// referenced documents.
///
/// The original ran one query per foreign-key field per record -- O(rows x
/// fields) round trips. This groups references by collection and issues one
/// `_bulk_get` per collection instead.
///
/// The result shape is preserved exactly, quirks included: a resolved
/// reference becomes a one-element **array** (the original called `readRecord`,
/// which returns an array), a dangling reference becomes an empty array, and a
/// reference into a collection that does not exist becomes `null`.
async fn embed_foreign_keys(state: &AppState, records: &mut [Map<String, Value>]) {
    // (collection, ref) pairs to resolve.
    let mut wanted: HashMap<String, Vec<String>> = HashMap::new();

    for record in records.iter() {
        for value in record.values() {
            if let Some((collection, reference)) = as_foreign_key(value) {
                wanted.entry(collection).or_default().push(reference);
            }
        }
    }

    let mut resolved: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut missing_collections: Vec<String> = Vec::new();

    for (collection, mut ids) in wanted {
        ids.sort();
        ids.dedup();

        match state.store.bulk_get(&collection, &ids).await {
            Ok(docs) => {
                let mut by_id = HashMap::new();
                for doc in docs {
                    if let Some(id) = doc.get("_id").and_then(Value::as_str) {
                        by_id.insert(id.to_string(), Value::Object(strip_rev(doc)));
                    }
                }
                resolved.insert(collection, by_id);
            }
            // A missing collection is what produced `null` in the original.
            Err(_) => missing_collections.push(collection),
        }
    }

    for record in records.iter_mut() {
        let keys: Vec<String> = record.keys().cloned().collect();
        for key in keys {
            let Some((collection, reference)) = record.get(&key).and_then(as_foreign_key) else {
                continue;
            };

            if missing_collections.contains(&collection) {
                record.insert(key, Value::Null);
                continue;
            }

            let embedded = resolved
                .get(&collection)
                .and_then(|by_id| by_id.get(&reference))
                .cloned();

            record.insert(
                key,
                match embedded {
                    Some(doc) => Value::Array(vec![doc]),
                    None => Value::Array(Vec::new()),
                },
            );
        }
    }
}

fn as_foreign_key(value: &Value) -> Option<(String, String)> {
    let object = value.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("foreign_key") {
        return None;
    }
    let collection = object.get("collection")?.as_str()?.to_string();
    let reference = object.get("ref")?.as_str()?.to_string();
    Some((collection, reference))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_keys_are_recognised_by_shape() {
        assert_eq!(
            as_foreign_key(&json!({ "type": "foreign_key", "collection": "users", "ref": "abc" })),
            Some(("users".into(), "abc".into()))
        );
        assert!(as_foreign_key(&json!({ "type": "something_else" })).is_none());
        assert!(as_foreign_key(&json!({ "collection": "users", "ref": "abc" })).is_none());
        assert!(as_foreign_key(&json!("plain string")).is_none());
        // Missing `ref` is not a usable reference.
        assert!(as_foreign_key(&json!({ "type": "foreign_key", "collection": "users" })).is_none());
    }

    #[test]
    fn sdk_delete_boolean_does_not_enable_multi() {
        // The SDK sends `queryOptions: true`; NeDB read `.multi` off it and
        // got `undefined`. Reproducing that is the faithful behaviour.
        let boolean = json!(true);
        let multi = boolean.get("multi").and_then(Value::as_bool).unwrap_or(false);
        assert!(!multi);

        let explicit = json!({ "multi": true });
        assert_eq!(explicit.get("multi").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn zero_limit_means_unlimited() {
        let none_for_zero = |limit: Option<u64>| matches!(limit, Some(0) | None);
        assert!(none_for_zero(Some(0)));
        assert!(none_for_zero(None));
        assert!(!none_for_zero(Some(25)));
    }

    #[test]
    fn rev_is_hidden_by_default() {
        let doc = json!({ "_id": "a", "_rev": "1-x", "n": 1 })
            .as_object()
            .unwrap()
            .clone();
        let stripped = strip_rev(doc);
        assert!(!stripped.contains_key("_rev"));
        assert_eq!(stripped["_id"], json!("a"));
        assert_eq!(stripped["n"], json!(1));
    }
}

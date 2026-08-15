//! `/api/schema`, `/api/index`, `/api/functions`, `/api/mail` and
//! `/api/stress` -- the remaining routers.
//!
//! All of these were unauthenticated in the original; the schema and index
//! routes in particular disclose the shape of every collection and let any
//! caller create or drop indexes. They are administrator-only here, except
//! the mail and stress routes which keep their original reachability.

use axum::extract::{Query as UrlQuery, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::query::Query;
use crate::state::AppState;
use crate::store::{FindOptions, IndexSpec, Store, names};

// ---------------------------------------------------------------------------
// schema
// ---------------------------------------------------------------------------

pub fn schema_router() -> Router<AppState> {
    Router::new().route("/get_schema", get(get_schema))
}

/// `GET /api/schema/get_schema`.
///
/// Reports, per collection, which field signatures appear on *every* document
/// ("concrete") and which appear on only some ("loose").
///
/// Two notes on fidelity:
///
/// * The original computed a field's type as `typeof key` -- the type of the
///   field *name*, which is always `"string"` -- rather than `typeof
///   record[key]`. Every entry therefore reads `<field> : string`. That is the
///   string the admin UI renders and the shape any consumer parses, so it is
///   reproduced exactly rather than quietly corrected. Correcting it is a
///   one-line change in `field_signature` if that is wanted.
/// * The original loaded every document of every collection into memory on
///   each call. This uses a CouchDB map-reduce view, which CouchDB maintains
///   incrementally, and falls back to a scan if the view is unavailable.
async fn get_schema(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let collections = state.config.collection_names().await;
    let mut schemas = Vec::new();

    for collection in collections {
        let schema = match schema_via_view(&state, &collection).await {
            Ok(schema) => schema,
            Err(err) => {
                tracing::debug!(collection, %err, "schema view unavailable; scanning");
                schema_via_scan(&state, &collection).await?
            }
        };
        schemas.push(json!([collection, schema]));
    }

    ok(Value::Array(schemas))
}

const SCHEMA_DDOC: &str = "ezbase_schema";

/// The map function mirrors the original's field walk, including the
/// `typeof key` quirk and the `field ---> collection` rendering of foreign
/// keys.
fn schema_design_doc() -> Value {
    json!({
        "language": "javascript",
        "views": {
            "fields": {
                "map": "function (doc) { \
                    if (doc._id.indexOf('_design/') === 0) { return; } \
                    for (var key in doc) { \
                      if (key === '_id' || key === '_rev') { continue; } \
                      var value = doc[key]; \
                      if (value !== null && value !== undefined && typeof value === 'object' \
                          && value.type === 'foreign_key') { \
                        if (value.collection === undefined || value.collection === null) { continue; } \
                        emit(key + ' ---> ' + value.collection, 1); \
                      } else { \
                        emit(key + ' : ' + (typeof key), 1); \
                      } \
                    } \
                  }",
                "reduce": "_count"
            },
            "documents": {
                "map": "function (doc) { \
                    if (doc._id.indexOf('_design/') === 0) { return; } \
                    emit(null, 1); \
                  }",
                "reduce": "_count"
            }
        }
    })
}

async fn schema_via_view(state: &AppState, collection: &str) -> anyhow::Result<Value> {
    let db = state.store.db_for(collection);
    let client = state.store.client();

    client
        .put_design_doc(&db, SCHEMA_DDOC, &schema_design_doc())
        .await?;

    let totals = client
        .query_view(&db, SCHEMA_DDOC, "documents", &[("reduce", "true".into())])
        .await?;
    let total = totals
        .get("rows")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("value"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let fields = client
        .query_view(
            &db,
            SCHEMA_DDOC,
            "fields",
            &[("reduce", "true".into()), ("group", "true".into())],
        )
        .await?;

    let mut concrete = Vec::new();
    let mut loose = Vec::new();

    for row in fields.get("rows").and_then(Value::as_array).unwrap_or(&vec![]) {
        let (Some(key), Some(count)) = (
            row.get("key").and_then(Value::as_str),
            row.get("value").and_then(Value::as_u64),
        ) else {
            continue;
        };
        if count == total && total > 0 {
            concrete.push(json!(key));
        } else {
            loose.push(json!(key));
        }
    }

    Ok(json!({ "concrete": concrete, "loose": loose }))
}

async fn schema_via_scan(state: &AppState, collection: &str) -> ApiResult<Value> {
    let docs = state
        .store
        .find(collection, &Query::All, &FindOptions::default())
        .await
        .map_err(|_| ApiError::soft("Error generating schema"))?
        .docs;

    let total = docs.len() as u64;
    let mut counts: Map<String, Value> = Map::new();

    for doc in &docs {
        for (key, value) in doc {
            if key == "_id" || key == "_rev" {
                continue;
            }
            let signature = field_signature(key, value);
            let entry = counts.entry(signature).or_insert(json!(0));
            let next = entry.as_u64().unwrap_or(0) + 1;
            *entry = json!(next);
        }
    }

    let mut concrete = Vec::new();
    let mut loose = Vec::new();
    for (signature, count) in counts {
        if count.as_u64().unwrap_or(0) == total && total > 0 {
            concrete.push(json!(signature));
        } else {
            loose.push(json!(signature));
        }
    }

    Ok(json!({ "concrete": concrete, "loose": loose }))
}

/// See the note on `get_schema`: `typeof key` is always `"string"`.
fn field_signature(key: &str, value: &Value) -> String {
    if let Some(object) = value.as_object()
        && object.get("type").and_then(Value::as_str) == Some("foreign_key")
        && let Some(referenced) = object.get("collection").and_then(Value::as_str)
    {
        return format!("{key} ---> {referenced}");
    }
    format!("{key} : string")
}

// ---------------------------------------------------------------------------
// indexing
// ---------------------------------------------------------------------------

pub fn index_router() -> Router<AppState> {
    Router::new()
        .route("/get_all_indices", get(get_all_indices))
        .route("/get_all_indices_of_collection", get(get_indices_of_collection))
        .route("/create_index", post(create_index))
        .route("/remove_index", delete(remove_index))
}

fn index_to_json(spec: &IndexSpec) -> Value {
    json!({ "collection": spec.collection, "on": spec.field, "unique": spec.unique })
}

async fn get_all_indices(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let indexes = state
        .store
        .list_indexes(None)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    ok(Value::Array(indexes.iter().map(index_to_json).collect()))
}

#[derive(Deserialize)]
struct CollectionParam {
    collection_name: Option<String>,
}

async fn get_indices_of_collection(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<CollectionParam>,
) -> ApiResult<ApiOk<Value>> {
    let collection = params
        .collection_name
        .ok_or_else(|| ApiError::internal("No collection name provided"))?;
    let indexes = state
        .store
        .list_indexes(Some(&collection))
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    ok(Value::Array(indexes.iter().map(index_to_json).collect()))
}

#[derive(Deserialize)]
struct CreateIndexBody {
    collection_name: Option<String>,
    field: Option<String>,
    #[serde(default)]
    unique: bool,
}

async fn create_index(
    State(state): State<AppState>,
    Json(body): Json<CreateIndexBody>,
) -> ApiResult<ApiOk<Value>> {
    let (Some(collection), Some(field)) = (body.collection_name, body.field) else {
        return Err(ApiError::soft("Index already exists"));
    };

    let existing = state
        .store
        .list_indexes(Some(&collection))
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    if existing
        .iter()
        .any(|spec| spec.field == field && spec.unique == body.unique)
    {
        return Err(ApiError::soft("Index already exists"));
    }

    let spec = IndexSpec { collection, field, unique: body.unique };
    state
        .store
        .ensure_index(&spec)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(json!("Index created successfully"))
}

#[derive(Deserialize)]
struct RemoveIndexBody {
    collection_name: Option<String>,
    field: Option<String>,
}

async fn remove_index(
    State(state): State<AppState>,
    Json(body): Json<RemoveIndexBody>,
) -> ApiResult<ApiOk<Value>> {
    let (Some(collection), Some(field)) = (body.collection_name, body.field) else {
        return Err(ApiError::soft("Index does not exist"));
    };

    let existing = state
        .store
        .list_indexes(Some(&collection))
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    if !existing.iter().any(|spec| spec.field == field) {
        return Err(ApiError::soft("Index does not exist"));
    }

    state
        .store
        .drop_index(&collection, &field)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(json!("Index removed"))
}

// ---------------------------------------------------------------------------
// functions
// ---------------------------------------------------------------------------

pub fn functions_router() -> Router<AppState> {
    Router::new()
        .route("/register_function", post(register_function))
        .route("/registered_functions", get(registered_functions))
        .route("/delete_function", delete(delete_function))
}

#[derive(Deserialize)]
struct RegisterFunctionBody {
    new_function: Option<Value>,
}

async fn register_function(
    State(state): State<AppState>,
    Json(body): Json<RegisterFunctionBody>,
) -> ApiResult<ApiOk<Value>> {
    let Some(new_function) = body.new_function.and_then(|f| f.as_object().cloned()) else {
        return Err(ApiError::soft("Failed to register function"));
    };

    // Scheduled functions copy database files and write exports to disk, so
    // their parameters are validated before they are stored rather than at
    // execution time. See `jobs`.
    if let Err(reason) = crate::jobs::validate_function(&new_function) {
        return Err(ApiError::soft(reason));
    }

    let stored = state
        .store
        .insert("functions", new_function)
        .await
        .map_err(|_| ApiError::soft("Failed to register function"))?;

    ok(Value::Object(stored))
}

/// Renders each registered function as the description string and log line the
/// admin UI displays.
async fn registered_functions(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let functions = state
        .store
        .find("functions", &Query::All, &FindOptions::default())
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?
        .docs;

    let rendered: Vec<Value> = functions
        .iter()
        .map(|function| {
            let id = function.get("_id").cloned().unwrap_or(Value::Null);
            let time = function
                .get("updatedAt")
                .and_then(Value::as_str)
                .and_then(format_timestamp)
                .unwrap_or_else(|| "Unspecified".to_string());

            let operation = function.get("op").and_then(Value::as_str).unwrap_or("");
            let run_after = function.get("runAfter").cloned().unwrap_or(Value::Null);

            let (data, log) = match operation {
                "export" => {
                    let source = render(function.get("toExport"));
                    let out = render(function.get("outName"));
                    (
                        format!("Export {source} to {out}.txt every {run_after} seconds"),
                        format!("{time}: Export {source} to {out}.txt has occured"),
                    )
                }
                "backup" => {
                    let source = render(function.get("toBackup"));
                    let out = render(function.get("outName"));
                    (
                        format!("Backup {source} every {run_after} seconds"),
                        format!("{time}: Backup {source} to {out}.txt has occured"),
                    )
                }
                _ => (String::new(), String::new()),
            };

            json!({ "id": id, "data": data, "function_log": log })
        })
        .collect();

    ok(Value::Array(rendered))
}

/// JavaScript renders an array in string concatenation as comma-joined
/// elements; matched so the descriptions read the same.
fn render(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(other) => other.to_string(),
    }
}

/// `YYYY-MM-DD HH:MM:SS` in local time, as the original built by hand from
/// `Date` getters.
fn format_timestamp(iso: &str) -> Option<String> {
    let parsed = chrono::DateTime::parse_from_rfc3339(iso).ok()?;
    let local = parsed.with_timezone(&chrono::Local);
    Some(local.format("%Y-%m-%d %H:%M:%S").to_string())
}

#[derive(Deserialize)]
struct DeleteFunctionBody {
    id: Option<String>,
}

async fn delete_function(
    State(state): State<AppState>,
    Json(body): Json<DeleteFunctionBody>,
) -> ApiResult<ApiOk<Value>> {
    let id = body
        .id
        .ok_or_else(|| ApiError::soft("Failed to delete function"))?;

    let query = Query::parse(&json!({ "_id": id }))
        .map_err(|_| ApiError::soft("Failed to delete function"))?;

    state
        .store
        .remove("functions", &query, false)
        .await
        .map_err(|_| ApiError::soft("Failed to delete function"))?;

    // The original never actually responded here: it called `c.json(...)`
    // inside a NeDB callback after the handler had already returned, so the
    // request hung until it timed out. It answers now.
    ok(Value::Null)
}

// ---------------------------------------------------------------------------
// mail
// ---------------------------------------------------------------------------

pub fn mail_router() -> Router<AppState> {
    Router::new()
        .route("/sendTextMail", post(send_text_mail))
        .route("/sendHtmlMail", post(send_html_mail))
}

#[derive(Deserialize)]
struct MailBody {
    to: Option<String>,
    subject: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    html: Option<String>,
}

async fn send_text_mail(
    State(state): State<AppState>,
    Json(body): Json<MailBody>,
) -> ApiResult<ApiOk<Value>> {
    send(state, body.to, body.subject, body.text, None).await
}

async fn send_html_mail(
    State(state): State<AppState>,
    Json(body): Json<MailBody>,
) -> ApiResult<ApiOk<Value>> {
    send(state, body.to, body.subject, None, body.html).await
}

async fn send(
    state: AppState,
    to: Option<String>,
    subject: Option<String>,
    text: Option<String>,
    html: Option<String>,
) -> ApiResult<ApiOk<Value>> {
    let (Some(to), Some(subject)) = (to, subject) else {
        return Err(ApiError::internal("Invalid mail request"));
    };

    let smtp = state
        .config
        .setting("smtp")
        .await
        .ok_or_else(|| ApiError::internal("No smtp configuration found"))?;

    let info = crate::mailer::send_email(
        &smtp,
        &to,
        &subject,
        text.as_deref().unwrap_or(""),
        html.as_deref().unwrap_or(""),
    )
    .await
    .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(info)
}

// ---------------------------------------------------------------------------
// stress
// ---------------------------------------------------------------------------

pub fn stress_router() -> Router<AppState> {
    Router::new().route("/stress_test", post(stress_test))
}

#[derive(Deserialize)]
struct StressBody {
    obj: Option<Value>,
}

/// Writes into a `stress` collection, used by the benchmark harness.
async fn stress_test(
    State(state): State<AppState>,
    Json(body): Json<StressBody>,
) -> ApiResult<ApiOk<Value>> {
    let Some(record) = body.obj.and_then(|value| value.as_object().cloned()) else {
        return Err(ApiError::soft("Failed to register function"));
    };

    // The collection is created on demand; the original relied on NeDB
    // materialising a datastore for any name it was handed.
    if !state.store.collection_exists("stress").await.unwrap_or(false) {
        let _ = state.store.create_collection("stress").await;
    }

    state
        .store
        .insert("stress", record)
        .await
        .map_err(|_| ApiError::soft("Failed to register function"))?;

    ok(Value::Null)
}

/// Re-exported for the router assembly.
pub use names::HIDDEN_COLLECTIONS;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_signatures_reproduce_the_typeof_key_quirk() {
        // Every non-foreign-key field reports `string`, whatever it holds --
        // the original computed `typeof key`, not `typeof value`.
        assert_eq!(field_signature("age", &json!(42)), "age : string");
        assert_eq!(field_signature("name", &json!("ada")), "name : string");
        assert_eq!(field_signature("ok", &json!(true)), "ok : string");
    }

    #[test]
    fn foreign_key_signatures_render_the_reference() {
        let value = json!({ "type": "foreign_key", "collection": "users", "ref": "abc" });
        assert_eq!(field_signature("author", &value), "author ---> users");
    }

    #[test]
    fn foreign_keys_without_a_collection_fall_back_to_a_plain_signature() {
        let value = json!({ "type": "foreign_key", "ref": "abc" });
        assert_eq!(field_signature("author", &value), "author : string");
    }

    #[test]
    fn arrays_render_comma_joined_like_javascript() {
        assert_eq!(render(Some(&json!(["a", "b"]))), "a,b");
        assert_eq!(render(Some(&json!("solo"))), "solo");
        assert_eq!(render(None), "");
    }

    #[test]
    fn timestamps_render_in_the_original_format() {
        let formatted = format_timestamp("2024-06-21T10:30:00.000Z").unwrap();
        assert_eq!(formatted.len(), 19);
        assert!(formatted.contains('-') && formatted.contains(':'));
        assert!(format_timestamp("not-a-date").is_none());
    }
}

//! NeDB -> CouchDB migration.
//!
//! # The NeDB on-disk format
//!
//! Each `./data/<collection>.json` is an append-only log of newline-delimited
//! JSON, not a JSON document. Semantics, which are not documented anywhere
//! convenient and which this parser depends on:
//!
//! * A line that is a document inserts or **replaces** any earlier line with
//!   the same `_id`. The last occurrence wins.
//! * `{"$$deleted": true, "_id": "..."}` removes that id.
//! * `{"$$indexCreated": {"fieldName": ..., "unique": ..., "sparse": ...}}`
//!   and `{"$$indexRemoved": "<field>"}` carry index metadata inline.
//! * Dates are `{"$$date": <milliseconds>}`. These **must** be converted to
//!   ISO-8601 strings: leaving them as objects would silently break every
//!   range query on `createdAt`, because comparing an object to a string
//!   matches nothing.
//!
//! # Structural changes applied during migration
//!
//! * `config.admins[]` is split out into `ezsys_admins`, one document per
//!   admin keyed by email.
//! * `./files-metadata/*.json` sidecars are folded into `ezsys_files`.
//! * Each collection entry in the config document gains its backing database
//!   name.
//! * Unique index declarations are replayed so reservations exist for the
//!   documents already present.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::store::couch::CouchStore;
use crate::store::{IndexSpec, Store, StoreResult, names};

#[derive(Debug, Default)]
pub struct MigrationReport {
    pub collections: Vec<(String, usize)>,
    pub admins: usize,
    pub files: usize,
    pub indexes: usize,
    pub skipped: Vec<String>,
}

impl std::fmt::Display for MigrationReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "migration complete")?;
        for (collection, count) in &self.collections {
            writeln!(f, "  {collection:<24} {count} documents")?;
        }
        writeln!(f, "  {:<24} {}", "admins", self.admins)?;
        writeln!(f, "  {:<24} {}", "file metadata", self.files)?;
        writeln!(f, "  {:<24} {}", "indexes", self.indexes)?;
        for note in &self.skipped {
            writeln!(f, "  skipped: {note}")?;
        }
        Ok(())
    }
}

/// One parsed NeDB datastore.
#[derive(Debug, Default)]
pub struct ParsedDatastore {
    pub documents: Vec<Map<String, Value>>,
    pub indexes: Vec<IndexSpec>,
}

/// Replays a NeDB append log into its final state.
pub fn parse_nedb(contents: &str, collection: &str) -> ParsedDatastore {
    // Insertion order is preserved so the migrated collection keeps the
    // original's document order where anything depends on it.
    let mut order: Vec<String> = Vec::new();
    let mut live: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut indexes: Vec<IndexSpec> = Vec::new();

    for (number, line) in contents.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<Value>(line) else {
            // NeDB itself tolerates a torn final line after a crash.
            tracing::warn!(collection, line = number + 1, "skipping unparsable line");
            continue;
        };

        let Some(object) = value.as_object() else { continue };

        if let Some(index) = object.get("$$indexCreated") {
            if let Some(field) = index.get("fieldName").and_then(Value::as_str) {
                indexes.retain(|spec| spec.field != field);
                indexes.push(IndexSpec {
                    collection: collection.to_string(),
                    field: field.to_string(),
                    unique: index.get("unique").and_then(Value::as_bool).unwrap_or(false),
                });
            }
            continue;
        }

        if let Some(field) = object.get("$$indexRemoved").and_then(Value::as_str) {
            indexes.retain(|spec| spec.field != field);
            continue;
        }

        let Some(id) = object.get("_id").and_then(Value::as_str) else { continue };
        let id = id.to_string();

        if object.get("$$deleted").and_then(Value::as_bool) == Some(true) {
            live.remove(&id);
            order.retain(|existing| existing != &id);
            continue;
        }

        let mut document = object.clone();
        convert_dates_in_place(&mut document);

        if !live.contains_key(&id) {
            order.push(id.clone());
        }
        live.insert(id, document);
    }

    let documents = order
        .into_iter()
        .filter_map(|id| live.remove(&id))
        .collect();

    ParsedDatastore { documents, indexes }
}

/// Rewrites `{"$$date": ms}` into an ISO-8601 string, recursively.
fn convert_dates(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(millis) = map.get("$$date").and_then(Value::as_i64)
            {
                *value = json!(iso_from_millis(millis));
                return;
            }
            for nested in map.values_mut() {
                convert_dates(nested);
            }
        }
        Value::Array(items) => {
            for item in items {
                convert_dates(item);
            }
        }
        _ => {}
    }
}

fn convert_dates_in_place(document: &mut Map<String, Value>) {
    for value in document.values_mut() {
        convert_dates(value);
    }
}

fn iso_from_millis(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Runs the migration against a live CouchDB.
pub async fn run(
    store: Arc<CouchStore>,
    data_dir: &Path,
    metadata_dir: &Path,
) -> StoreResult<MigrationReport> {
    let mut report = MigrationReport::default();

    let entries = std::fs::read_dir(data_dir)
        .map_err(|err| crate::store::StoreError::Other(format!("reading {data_dir:?}: {err}")))?;

    let mut config_document: Option<Map<String, Value>> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(collection) = path.file_stem().and_then(|s| s.to_str()) else { continue };

        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(err) => {
                report.skipped.push(format!("{collection}: {err}"));
                continue;
            }
        };

        let parsed = parse_nedb(&contents, collection);

        if collection == "config" {
            config_document = parsed.documents.first().cloned();
            continue; // written last, after admins are split out
        }

        let count = load_documents(&store, collection, parsed.documents).await?;
        report.collections.push((collection.to_string(), count));

        for spec in parsed.indexes {
            if store.ensure_index(&spec).await.is_ok() {
                report.indexes += 1;
            }
        }
    }

    if let Some(mut config) = config_document {
        report.admins = migrate_admins(&store, &mut config).await?;
        annotate_collections(&store, &mut config);
        config.insert("_id".into(), json!(crate::config::CONFIG_DOC_ID));
        config.remove("_rev");
        upsert(&store, names::SYS_CONFIG, crate::config::CONFIG_DOC_ID, config).await?;
        report.collections.push(("config".into(), 1));
    }

    report.files = migrate_file_metadata(&store, metadata_dir).await?;

    Ok(report)
}

/// Bulk-loads documents, preserving `_id` so existing references stay valid.
async fn load_documents(
    store: &Arc<CouchStore>,
    collection: &str,
    documents: Vec<Map<String, Value>>,
) -> StoreResult<usize> {
    let db = store.db_for(collection);
    store.client().create_database(&db).await?;

    if documents.is_empty() {
        return Ok(0);
    }

    let mut loaded = 0;
    for chunk in documents.chunks(500) {
        let batch: Vec<Map<String, Value>> = chunk
            .iter()
            .map(|document| {
                let mut document = document.clone();
                document.remove("_rev");
                document
            })
            .collect();

        let acks = store.client().bulk_docs(&db, batch).await?;
        loaded += acks.iter().filter(|ack| ack.error.is_none()).count();

        for ack in acks.iter().filter(|ack| ack.error.is_some()) {
            tracing::warn!(
                collection,
                id = ack.id,
                error = ack.error.as_deref().unwrap_or_default(),
                "document rejected during migration"
            );
        }
    }

    Ok(loaded)
}

/// Splits `config.admins[]` into `ezsys_admins`.
async fn migrate_admins(
    store: &Arc<CouchStore>,
    config: &mut Map<String, Value>,
) -> StoreResult<usize> {
    store.client().create_database(names::SYS_ADMINS).await?;

    let Some(Value::Array(admins)) = config.get("admins").cloned() else {
        return Ok(0);
    };

    let mut migrated = 0;
    for admin in &admins {
        let Some(email) = admin.get("email").and_then(Value::as_str) else { continue };
        let id = format!("admin:{}", email.trim().to_lowercase());

        let mut document = admin.as_object().cloned().unwrap_or_default();
        convert_dates_in_place(&mut document);
        document.remove("_id");
        document.remove("_rev");

        upsert(store, names::SYS_ADMINS, &id, document).await?;
        migrated += 1;
    }

    // The array is kept in the config document but emptied of hashes; the
    // settings endpoint serves the list from `ezsys_admins` instead.
    config.insert("admins".into(), json!([]));

    Ok(migrated)
}

/// Records each collection's backing database name on its config entry.
fn annotate_collections(store: &Arc<CouchStore>, config: &mut Map<String, Value>) {
    let Some(Value::Array(collections)) = config.get_mut("collections") else { return };
    for entry in collections.iter_mut() {
        let Some(object) = entry.as_object_mut() else { continue };
        let Some(name) = object.get("name").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        object.insert("db".into(), json!(store.db_for(&name)));
    }
}

/// Folds `./files-metadata/<id>.json` into `ezsys_files`.
async fn migrate_file_metadata(
    store: &Arc<CouchStore>,
    metadata_dir: &Path,
) -> StoreResult<usize> {
    store.client().create_database(names::SYS_FILES).await?;

    let Ok(entries) = std::fs::read_dir(metadata_dir) else {
        return Ok(0); // nothing to migrate
    };

    let mut migrated = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }

        let Ok(contents) = std::fs::read_to_string(&path) else { continue };
        let Ok(Value::Object(mut document)) = serde_json::from_str::<Value>(&contents) else {
            continue;
        };

        convert_dates_in_place(&mut document);

        let id = document
            .get("_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| path.file_stem().and_then(|s| s.to_str()).map(str::to_string));

        let Some(id) = id else { continue };
        document.insert("_id".into(), json!(id));
        document.remove("_rev");

        upsert(store, names::SYS_FILES, &id, document).await?;
        migrated += 1;
    }

    Ok(migrated)
}

/// Writes a document, carrying forward the current `_rev` if one exists so the
/// migration is re-runnable.
async fn upsert(
    store: &Arc<CouchStore>,
    db: &str,
    id: &str,
    mut document: Map<String, Value>,
) -> StoreResult<()> {
    if let Some(existing) = store.client().get_doc(db, id).await?
        && let Some(rev) = existing.get("_rev")
    {
        document.insert("_rev".into(), rev.clone());
    }
    document.remove("_id");
    store.client().put_doc(db, id, &document).await?;
    Ok(())
}

pub fn default_data_dir() -> PathBuf {
    std::env::var("EZBASE_NEDB_DATA_DIR")
        .unwrap_or_else(|_| "./data".into())
        .into()
}

pub fn default_metadata_dir() -> PathBuf {
    std::env::var("EZBASE_NEDB_METADATA_DIR")
        .unwrap_or_else(|_| "./files-metadata".into())
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_lines_supersede_earlier_ones_by_id() {
        let log = r#"
{"_id":"a","n":1}
{"_id":"b","n":2}
{"_id":"a","n":99}
"#;
        let parsed = parse_nedb(log, "test");
        assert_eq!(parsed.documents.len(), 2);
        let a = parsed.documents.iter().find(|d| d["_id"] == json!("a")).unwrap();
        assert_eq!(a["n"], json!(99));
    }

    #[test]
    fn deletion_markers_remove_documents() {
        let log = r#"
{"_id":"a","n":1}
{"_id":"b","n":2}
{"$$deleted":true,"_id":"a"}
"#;
        let parsed = parse_nedb(log, "test");
        assert_eq!(parsed.documents.len(), 1);
        assert_eq!(parsed.documents[0]["_id"], json!("b"));
    }

    #[test]
    fn a_document_can_be_reinserted_after_deletion() {
        let log = r#"
{"_id":"a","n":1}
{"$$deleted":true,"_id":"a"}
{"_id":"a","n":7}
"#;
        let parsed = parse_nedb(log, "test");
        assert_eq!(parsed.documents.len(), 1);
        assert_eq!(parsed.documents[0]["n"], json!(7));
    }

    #[test]
    fn index_metadata_is_collected() {
        let log = r#"
{"$$indexCreated":{"fieldName":"email","unique":true,"sparse":false}}
{"$$indexCreated":{"fieldName":"name","unique":false,"sparse":false}}
{"$$indexRemoved":"name"}
{"_id":"a"}
"#;
        let parsed = parse_nedb(log, "users");
        assert_eq!(parsed.indexes.len(), 1);
        assert_eq!(parsed.indexes[0].field, "email");
        assert!(parsed.indexes[0].unique);
        assert_eq!(parsed.indexes[0].collection, "users");
    }

    #[test]
    fn dates_become_iso_strings() {
        // 1705836456087 ms -> 2024-01-21T11:27:36.087Z
        let log = r#"{"_id":"a","today":{"$$date":1705836456087}}"#;
        let parsed = parse_nedb(log, "test");
        let today = parsed.documents[0]["today"].as_str().unwrap();
        assert!(today.starts_with("2024-01-21T"), "got {today}");
        assert!(today.ends_with('Z'));
    }

    #[test]
    fn nested_and_arrayed_dates_are_converted() {
        let log = r#"{"_id":"a","meta":{"at":{"$$date":0}},"list":[{"$$date":0}]}"#;
        let parsed = parse_nedb(log, "test");
        assert!(parsed.documents[0]["meta"]["at"].is_string());
        assert!(parsed.documents[0]["list"][0].is_string());
    }

    #[test]
    fn an_object_that_merely_contains_a_date_key_is_not_converted() {
        let log = r#"{"_id":"a","v":{"$$date":1,"other":2}}"#;
        let parsed = parse_nedb(log, "test");
        assert!(parsed.documents[0]["v"].is_object(), "only a lone $$date is a date");
    }

    #[test]
    fn a_torn_final_line_is_tolerated() {
        let log = "{\"_id\":\"a\",\"n\":1}\n{\"_id\":\"b\",\"n\":";
        let parsed = parse_nedb(log, "test");
        assert_eq!(parsed.documents.len(), 1);
    }

    #[test]
    fn real_benchmark_data_parses() {
        // The shape sitting in the repository's `server/data.json`.
        let log = r#"{"$$indexCreated":{"fieldName":"hello","unique":false,"sparse":false}}
{"hello":"world","n":5,"today":{"$$date":1705836456087},"nedbIsAwesome":true,"notthere":null,"fruits":["apple","orange","pear"],"infos":{"name":"nedb"},"_id":"M5nUfdDEw3KCRiBm"}"#;
        let parsed = parse_nedb(log, "data");
        assert_eq!(parsed.documents.len(), 1);
        assert_eq!(parsed.indexes.len(), 1);
        let doc = &parsed.documents[0];
        assert_eq!(doc["_id"], json!("M5nUfdDEw3KCRiBm"));
        assert!(doc["today"].is_string());
        assert_eq!(doc["fruits"], json!(["apple", "orange", "pear"]));
        assert_eq!(doc["infos"]["name"], json!("nedb"));
        assert_eq!(doc["notthere"], Value::Null);
    }

    #[test]
    fn document_order_is_preserved() {
        let log = r#"
{"_id":"c","n":3}
{"_id":"a","n":1}
{"_id":"b","n":2}
"#;
        let parsed = parse_nedb(log, "test");
        let ids: Vec<&str> = parsed
            .documents
            .iter()
            .map(|d| d["_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["c", "a", "b"]);
    }
}

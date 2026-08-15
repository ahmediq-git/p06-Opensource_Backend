//! Scheduled work: log retention and the user-registered function runner.
//!
//! `core/init.ts` ran both on `toad-scheduler` -- log culling every 600
//! seconds and the function runner every 10. The cadences are preserved.

use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::query::Query;
use crate::state::AppState;
use crate::store::{FindOptions, Store};

const LOG_CULL_INTERVAL: Duration = Duration::from_secs(600);
const FUNCTION_INTERVAL: Duration = Duration::from_secs(10);

/// Documents deleted per batch when culling logs.
const CULL_BATCH: u64 = 5_000;

pub fn spawn_all(state: AppState) {
    spawn_log_culler(state.clone());
    spawn_function_runner(state);
}

// ---------------------------------------------------------------------------
// log retention
// ---------------------------------------------------------------------------

/// Deletes log documents older than the configured retention.
///
/// A note on the design I would still recommend changing: CouchDB keeps a
/// tombstone for every deleted document, so a high-volume log collection
/// culled this way accumulates revisions and needs compaction. Rolling the
/// logs into one database per day and dropping whole databases past retention
/// would make this O(1) with no tombstones. That changes where `logs` lives,
/// though, and the admin UI reads logs through `/api/record/list?collection_name=logs`
/// like any other collection -- so it stays a single collection here, and
/// compaction is triggered after each cull to keep the cost bounded.
fn spawn_log_culler(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(LOG_CULL_INTERVAL);
        // The original used `runImmediately: false`.
        ticker.tick().await;

        loop {
            ticker.tick().await;
            if let Err(err) = cull_logs(&state).await {
                tracing::warn!(%err, "log cull failed");
            }
        }
    });
}

async fn cull_logs(state: &AppState) -> anyhow::Result<()> {
    let retention_days = state.config.log_retention_days().await;
    if retention_days <= 0 {
        return Ok(());
    }

    let cutoff = chrono::Utc::now() - chrono::Duration::days(retention_days);
    let cutoff = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    // Timestamps are stored as UTC ISO-8601 with a fixed layout, so a string
    // range is equivalent to a chronological one.
    let query = Query::parse(&json!({ "createdAt": { "$lte": cutoff } }))?;

    let mut total = 0u64;
    loop {
        let page = state
            .store
            .find(
                "logs",
                &query,
                &FindOptions { limit: Some(CULL_BATCH), ..Default::default() },
            )
            .await?;

        if page.docs.is_empty() {
            break;
        }

        let batch = page.docs.len() as u64;
        let removed = state.store.remove("logs", &query, true).await?;
        total += removed;

        if batch < CULL_BATCH || removed == 0 {
            break;
        }
    }

    if total > 0 {
        tracing::info!(removed = total, "culled expired logs");
        // Reclaim the space the tombstones occupy.
        let _ = state.store.compact("logs").await;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// registered functions
// ---------------------------------------------------------------------------

fn spawn_function_runner(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(FUNCTION_INTERVAL);
        ticker.tick().await;

        loop {
            ticker.tick().await;
            if let Err(err) = run_due_functions(&state).await {
                tracing::warn!(%err, "function runner failed");
            }
        }
    });
}

async fn run_due_functions(state: &AppState) -> anyhow::Result<()> {
    let functions = state
        .store
        .find("functions", &Query::All, &FindOptions::default())
        .await?
        .docs;

    let now = chrono::Utc::now();

    for function in functions {
        let last_run = function
            .get("lastRun")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc));

        let run_after = function
            .get("runAfter")
            .and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            })
            .unwrap_or(0);

        let elapsed = match last_run {
            // A function that has never run is treated as due, matching the
            // original's `functLastRun = 0`.
            None => i64::MAX,
            Some(last) => (now - last).num_seconds(),
        };

        if elapsed <= run_after {
            continue;
        }

        let outcome = match function.get("op").and_then(Value::as_str) {
            Some("export") => run_export(state, &function).await,
            Some("backup") => run_backup(state, &function).await,
            _ => Ok(()),
        };

        match outcome {
            Ok(()) => {
                if let Some(id) = function.get("_id").and_then(Value::as_str) {
                    let query = Query::parse(&json!({ "_id": id }))?;
                    let update = json!({ "$set": {
                        "lastRun": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    }});
                    state
                        .store
                        .update("functions", &query, &update, Default::default())
                        .await?;
                }
            }
            Err(err) => tracing::warn!(%err, "scheduled function failed"),
        }
    }

    Ok(())
}

async fn run_export(state: &AppState, function: &Map<String, Value>) -> anyhow::Result<()> {
    let source = function
        .get("toExport")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("export function has no `toExport`"))?;
    let out_name = function
        .get("outName")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("export function has no `outName`"))?;

    if !is_safe_component(out_name) || !is_safe_component(source) {
        anyhow::bail!("unsafe export parameters");
    }

    let docs = state
        .store
        .find(source, &Query::All, &FindOptions::default())
        .await?
        .docs;

    let directory = std::path::Path::new("./exports");
    tokio::fs::create_dir_all(directory).await?;

    let payload = serde_json::to_string(&docs)?;
    tokio::fs::write(directory.join(format!("{out_name}.txt")), payload).await?;

    Ok(())
}

/// The original copied `./data/<collection>.json` -- the NeDB backing file --
/// into `./backups`. There is no such file now, so the collection's documents
/// are serialised to `./backups/<collection>.json`, which is the same thing in
/// effect: a restorable point-in-time dump.
async fn run_backup(state: &AppState, function: &Map<String, Value>) -> anyhow::Result<()> {
    let sources = match function.get("toBackup") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>(),
        Some(Value::String(single)) => vec![single.clone()],
        _ => return Err(anyhow::anyhow!("backup function has no `toBackup`")),
    };

    let directory = std::path::Path::new("./backups");
    tokio::fs::create_dir_all(directory).await?;

    for source in sources {
        if !is_safe_component(&source) {
            tracing::warn!(source, "skipping backup of an unsafe collection name");
            continue;
        }

        let docs = state
            .store
            .find(&source, &Query::All, &FindOptions::default())
            .await?
            .docs;

        let payload = serde_json::to_string(&docs)?;
        tokio::fs::write(directory.join(format!("{source}.json")), payload).await?;
    }

    Ok(())
}

/// Validates a function definition before it is stored.
///
/// The original interpolated `outName` straight into a path
/// (`./exports/${out_name}.txt`) and `toBackup` entries into
/// `./data/${name}.json`, both from an unauthenticated request body, so a
/// registered function could read or write anywhere the process could reach.
pub fn validate_function(function: &Map<String, Value>) -> Result<(), String> {
    let operation = function
        .get("op")
        .and_then(Value::as_str)
        .ok_or("Function must declare an `op`")?;

    match operation {
        "export" => {
            let out_name = function
                .get("outName")
                .and_then(Value::as_str)
                .ok_or("Export functions require `outName`")?;
            let source = function
                .get("toExport")
                .and_then(Value::as_str)
                .ok_or("Export functions require `toExport`")?;
            if !is_safe_component(out_name) {
                return Err("`outName` must be a plain file name".into());
            }
            if !is_safe_component(source) {
                return Err("`toExport` must be a plain collection name".into());
            }
        }
        "backup" => {
            let sources = function
                .get("toBackup")
                .and_then(Value::as_array)
                .ok_or("Backup functions require `toBackup` to be an array")?;
            if sources.is_empty() {
                return Err("`toBackup` must not be empty".into());
            }
            for source in sources {
                let name = source.as_str().ok_or("`toBackup` entries must be strings")?;
                if !is_safe_component(name) {
                    return Err("`toBackup` entries must be plain collection names".into());
                }
            }
        }
        _ => return Err("`op` must be `export` or `backup`".into()),
    }

    let run_after = function.get("runAfter").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    });
    if run_after.is_none_or(|seconds| seconds < 0) {
        return Err("`runAfter` must be a non-negative number of seconds".into());
    }

    Ok(())
}

/// A single path component with no traversal, separators or leading dot.
fn is_safe_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_components_reject_traversal() {
        assert!(!is_safe_component("../../etc/passwd"));
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component(".hidden"));
        assert!(!is_safe_component(""));
        assert!(is_safe_component("orders_backup"));
        assert!(is_safe_component("export-1"));
    }

    #[test]
    fn export_functions_are_validated() {
        let good = json!({ "op": "export", "toExport": "orders", "outName": "dump", "runAfter": 60 });
        assert!(validate_function(good.as_object().unwrap()).is_ok());

        let traversal =
            json!({ "op": "export", "toExport": "orders", "outName": "../../.env", "runAfter": 60 });
        assert!(validate_function(traversal.as_object().unwrap()).is_err());

        let missing = json!({ "op": "export", "runAfter": 60 });
        assert!(validate_function(missing.as_object().unwrap()).is_err());
    }

    #[test]
    fn backup_functions_are_validated() {
        let good = json!({ "op": "backup", "toBackup": ["orders"], "runAfter": 3600 });
        assert!(validate_function(good.as_object().unwrap()).is_ok());

        let traversal = json!({ "op": "backup", "toBackup": ["../config"], "runAfter": 3600 });
        assert!(validate_function(traversal.as_object().unwrap()).is_err());

        let empty = json!({ "op": "backup", "toBackup": [], "runAfter": 3600 });
        assert!(validate_function(empty.as_object().unwrap()).is_err());
    }

    #[test]
    fn unknown_operations_are_rejected() {
        let evil = json!({ "op": "exec", "runAfter": 1 });
        assert!(validate_function(evil.as_object().unwrap()).is_err());
    }

    #[test]
    fn run_after_must_be_a_non_negative_number() {
        let negative = json!({ "op": "backup", "toBackup": ["a"], "runAfter": -5 });
        assert!(validate_function(negative.as_object().unwrap()).is_err());

        let textual = json!({ "op": "backup", "toBackup": ["a"], "runAfter": "60" });
        assert!(validate_function(textual.as_object().unwrap()).is_ok());
    }
}

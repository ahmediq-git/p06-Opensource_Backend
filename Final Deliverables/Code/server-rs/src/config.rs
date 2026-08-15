//! The application configuration document.
//!
//! The Bun server kept a single document in the `config` collection holding
//! everything: application name and URL, the admin list (with password
//! hashes), SMTP credentials, blob storage credentials, OAuth secrets, log
//! retention, and the authoritative list of collections. `getSettings()` and
//! `getAllCollections()` read it, which meant nearly every request paid for a
//! datastore lookup.
//!
//! Two changes here:
//!
//! * The document is cached in memory and invalidated from the config
//!   database's `_changes` feed, so a request costs no round trip. Over HTTP
//!   to CouchDB the original access pattern would have been a per-request tax.
//! * Admins move out into `ezsys_admins`, keyed by email. That gets uniqueness
//!   from CouchDB's `_id` instead of the manual scan in `createAdmin.ts`, and
//!   stops every admin change from rewriting the whole config document (which
//!   under MVCC would be a conflict magnet).
//!
//! The document is still stored and served with an `admins` key so the shape
//! the admin UI sees is unchanged -- but populated from `ezsys_admins`, and
//! with password hashes stripped. See [`redacted_settings`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::RwLock;

use crate::store::couch::CouchStore;
use crate::store::{Document, Store, StoreResult, names};

/// `_id` of the singleton configuration document.
pub const CONFIG_DOC_ID: &str = "app_config";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectionType {
    User,
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: CollectionType,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    /// Backing CouchDB database. Absent on documents written by the Bun
    /// server; derived on demand when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,
}

/// Keys whose values must never leave the server. `admin_ui.get("/settings")`
/// returned all of these to any caller, authenticated or not.
const SECRET_KEYS: [(&str, &[&str]); 3] = [
    ("smtp", &["password"]),
    (
        "blobStorage",
        &["serviceKey", "storageConnectionString", "sas"],
    ),
    ("oauth", &["client_secret"]),
];

const REDACTED: &str = "__redacted__";

pub struct ConfigStore {
    store: Arc<CouchStore>,
    cached: RwLock<Document>,
}

impl ConfigStore {
    /// Loads the configuration document, creating it with defaults on first
    /// boot exactly as `LoadConfig()` did.
    pub async fn load(store: Arc<CouchStore>) -> StoreResult<Arc<Self>> {
        let existing = store.get("config", CONFIG_DOC_ID).await?;

        let document = match existing {
            Some(doc) => doc,
            None => {
                let mut seed = default_config();
                seed.insert("_id".into(), json!(CONFIG_DOC_ID));
                store.insert("config", seed).await?
            }
        };

        Ok(Arc::new(Self { store, cached: RwLock::new(document) }))
    }

    pub async fn snapshot(&self) -> Document {
        self.cached.read().await.clone()
    }

    /// `getSettings(name)` -- returns the named top-level setting, or an error
    /// if it is absent or falsy, matching the original's behaviour of throwing
    /// "Failed to get setting".
    pub async fn setting(&self, name: &str) -> Option<Value> {
        let config = self.cached.read().await;
        match config.get(name) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => None,
            Some(value) => Some(value.clone()),
        }
    }

    pub async fn application_url(&self) -> String {
        self.setting("application")
            .await
            .and_then(|app| app.get("url").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| "http://localhost:3690".to_string())
    }

    pub async fn log_retention_days(&self) -> i64 {
        self.setting("logs")
            .await
            .and_then(|logs| logs.get("retention").and_then(Value::as_i64))
            .unwrap_or(30)
    }

    /// The authoritative collection list, as `getAllCollections()` returned it.
    pub async fn collection_names(&self) -> Vec<String> {
        self.collections()
            .await
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    pub async fn collections(&self) -> Vec<CollectionEntry> {
        let config = self.cached.read().await;
        config
            .get("collections")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn has_collection(&self, name: &str) -> bool {
        self.collection_names().await.iter().any(|c| c == name)
    }

    /// Applies a mutation to the config document and refreshes the cache.
    pub async fn mutate(&self, update: &Value) -> StoreResult<()> {
        let query = crate::query::Query::parse(&json!({ "_id": CONFIG_DOC_ID }))
            .map_err(|e| crate::store::StoreError::Other(e.to_string()))?;
        self.store
            .update("config", &query, update, crate::store::UpdateOptions::default())
            .await?;
        self.refresh().await
    }

    pub async fn refresh(&self) -> StoreResult<()> {
        if let Some(document) = self.store.get("config", CONFIG_DOC_ID).await? {
            *self.cached.write().await = document;
        }
        Ok(())
    }

    pub async fn add_collection(&self, name: &str, kind: CollectionType) -> StoreResult<()> {
        let now = now_iso();
        let entry = CollectionEntry {
            name: name.to_string(),
            kind,
            created_at: now.clone(),
            updated_at: now,
            db: Some(self.store.db_for(name)),
        };
        self.mutate(&json!({ "$push": { "collections": entry } })).await
    }

    pub async fn remove_collection(&self, name: &str) -> StoreResult<()> {
        self.mutate(&json!({ "$pull": { "collections": { "name": name } } })).await
    }

    /// Spawns a task that keeps the cache in step with the config database.
    ///
    /// Without this the cache would be stale whenever configuration is changed
    /// by another process -- including the migration tool, or a second server
    /// instance.
    pub fn watch(self: &Arc<Self>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let stream = match this.store.client().changes_stream(names::SYS_CONFIG, "now").await
                {
                    Ok(stream) => stream,
                    Err(err) => {
                        tracing::warn!(%err, "config changes feed unavailable; retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };

                tokio::pin!(stream);
                use futures_util::StreamExt;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(event) if event.id == CONFIG_DOC_ID => {
                            if let Err(err) = this.refresh().await {
                                tracing::warn!(%err, "failed to refresh config cache");
                            } else {
                                tracing::debug!("config cache refreshed");
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(%err, "config changes feed error; reconnecting");
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    }
}

/// Strips credentials out of a configuration document before it is served.
///
/// `admin_ui.get("/settings")` in the Bun server returned the raw document --
/// SMTP password, Azure account key and connection string, Google OAuth client
/// secret, and every admin's password hash -- to any caller, because the
/// permission middleware only matched a handful of `/api/record/*` URLs. The
/// route is admin-only here, and the response is redacted regardless so a
/// mistake in the permission layer cannot become a credential disclosure.
pub fn redacted_settings(config: &Document) -> Document {
    let mut redacted = config.clone();

    for (section, secrets) in SECRET_KEYS {
        let Some(Value::Object(values)) = redacted.get_mut(section) else { continue };
        for secret in secrets {
            if let Some(value) = values.get_mut(*secret)
                && !value.is_null()
                && value.as_str() != Some("")
            {
                *value = json!(REDACTED);
            }
        }
    }

    // Admins are served from `ezsys_admins`; never echo hashes even if a
    // legacy document still carries them inline.
    if let Some(Value::Array(admins)) = redacted.get_mut("admins") {
        for admin in admins.iter_mut() {
            if let Some(object) = admin.as_object_mut() {
                object.remove("password");
            }
        }
    }

    redacted
}

/// Was this value produced by [`redacted_settings`]? Used by the settings
/// writer so a round-tripped document does not overwrite a real secret with
/// the placeholder.
pub fn is_redacted(value: &Value) -> bool {
    value.as_str() == Some(REDACTED)
}

/// Replaces redaction placeholders in `incoming` with the real values from
/// `current`, so an admin UI that GETs settings and PUTs them back does not
/// wipe the credentials it was never shown.
pub fn merge_redactions(current: &Document, incoming: &mut Value) {
    let Some(object) = incoming.as_object_mut() else { return };
    for (key, value) in object.iter_mut() {
        match value {
            Value::String(_) if is_redacted(value) => {
                if let Some(original) = current.get(key) {
                    *value = original.clone();
                }
            }
            Value::Object(_) => {
                if let Some(Value::Object(original)) = current.get(key) {
                    let mut nested = value.take();
                    merge_redactions(original, &mut nested);
                    *value = nested;
                }
            }
            _ => {}
        }
    }
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The default document written on first boot, matching `LoadConfig()`.
fn default_config() -> Document {
    let now = now_iso();
    let system = |name: &str, kind: CollectionType| {
        json!({
            "name": name,
            "type": kind,
            "createdAt": now,
            "updatedAt": now,
            "db": names::db_name_for(name),
        })
    };

    let mut config = Map::new();
    config.insert(
        "application".into(),
        json!({
            "name": "Ezbase",
            "url": std::env::var("URL").unwrap_or_else(|_| "http://localhost:3690".into()),
        }),
    );
    config.insert("admins".into(), json!([]));
    config.insert("blobStorage".into(), Value::Null);
    config.insert("smtp".into(), Value::Null);
    config.insert(
        "backup".into(),
        json!({ "auto": false, "to_s3": false, "backups": [] }),
    );
    config.insert("logs".into(), json!({ "retention": 30, "ip_enabled": false }));
    config.insert("oauth".into(), json!({ "client_id": "", "client_secret": "" }));
    config.insert(
        "collections".into(),
        json!([
            system("users", CollectionType::System),
            system("logs", CollectionType::System),
            system("config", CollectionType::System),
            system("functions", CollectionType::User),
            system("rules", CollectionType::User),
        ]),
    );
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(value: Value) -> Document {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn defaults_match_the_original_bootstrap() {
        let config = default_config();
        assert_eq!(config["application"]["name"], json!("Ezbase"));
        assert_eq!(config["logs"]["retention"], json!(30));
        assert_eq!(config["blobStorage"], Value::Null);
        let names: Vec<&str> = config["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["users", "logs", "config", "functions", "rules"]);
    }

    #[test]
    fn redaction_hides_every_credential() {
        let config = doc(json!({
            "smtp": { "host": "mail", "username": "u", "password": "hunter2" },
            "blobStorage": {
                "serviceName": "acct",
                "serviceKey": "KEY",
                "storageConnectionString": "CONN",
                "sas": "SAS",
                "containerName": "c",
            },
            "oauth": { "client_id": "id", "client_secret": "SECRET" },
            "admins": [{ "email": "a@b.c", "password": "$argon2id$..." }],
        }));

        let safe = redacted_settings(&config);
        assert_eq!(safe["smtp"]["password"], json!(REDACTED));
        assert_eq!(safe["blobStorage"]["serviceKey"], json!(REDACTED));
        assert_eq!(safe["blobStorage"]["storageConnectionString"], json!(REDACTED));
        assert_eq!(safe["blobStorage"]["sas"], json!(REDACTED));
        assert_eq!(safe["oauth"]["client_secret"], json!(REDACTED));
        assert!(safe["admins"][0].get("password").is_none());

        // Non-secret fields survive so the UI still renders.
        assert_eq!(safe["smtp"]["host"], json!("mail"));
        assert_eq!(safe["blobStorage"]["serviceName"], json!("acct"));
        assert_eq!(safe["oauth"]["client_id"], json!("id"));
        assert_eq!(safe["admins"][0]["email"], json!("a@b.c"));
    }

    #[test]
    fn empty_secrets_are_not_replaced_with_a_placeholder() {
        // A blank client_secret should read as blank, not as "something is
        // configured but hidden".
        let config = doc(json!({ "oauth": { "client_id": "", "client_secret": "" } }));
        let safe = redacted_settings(&config);
        assert_eq!(safe["oauth"]["client_secret"], json!(""));
    }

    #[test]
    fn round_tripping_redacted_settings_preserves_the_real_secret() {
        let current = doc(json!({ "smtp": { "host": "mail", "password": "hunter2" } }));
        let mut incoming = json!({ "smtp": { "host": "newmail", "password": REDACTED } });
        merge_redactions(&current, &mut incoming);
        assert_eq!(incoming["smtp"]["password"], json!("hunter2"));
        assert_eq!(incoming["smtp"]["host"], json!("newmail"));
    }
}

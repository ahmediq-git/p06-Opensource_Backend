//! In-memory rule specification, refreshed from the rules database.
//!
//! The Bun server precomputed every user's permission matrix into the
//! `user_rules` collection because evaluating the DSL per request in
//! JavaScript was too slow, and recomputed *all* of them on every rules update
//! (`routers/rules.ts` loops over every user and writes a document each).
//!
//! Evaluating the DSL here takes microseconds, so authorisation reads the spec
//! from memory and evaluates on demand. `user_rules` is still written on user
//! creation and deletion, and still recomputed by `POST /api/rules/update_rules`,
//! so anything observing that collection sees what it always did -- but the
//! authorisation path no longer depends on it, which removes the window where
//! a user's cached matrix disagreed with the live rules.

use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::sync::RwLock;

use super::RulesSpec;
use crate::store::couch::CouchStore;
use crate::store::{Store, StoreResult, names};

/// `_id` of the singleton rules document.
pub const RULES_DOC_ID: &str = "rules";

pub struct RulesCache {
    store: Arc<CouchStore>,
    cached: RwLock<RulesSpec>,
}

impl RulesCache {
    pub async fn load(store: Arc<CouchStore>) -> StoreResult<Arc<Self>> {
        let document = match store.get("rules", RULES_DOC_ID).await? {
            Some(document) => document,
            None => {
                // `LoadRules()` seeds `{userRules: {}, defaultRuleObject: {}}`.
                let mut seed = RulesSpec::default().to_document();
                seed.insert("_id".into(), Value::String(RULES_DOC_ID.into()));
                store.insert("rules", seed).await?
            }
        };

        Ok(Arc::new(Self {
            store,
            cached: RwLock::new(RulesSpec::from_document(&document)),
        }))
    }

    pub async fn spec(&self) -> RulesSpec {
        self.cached.read().await.clone()
    }

    /// The permission matrix for a user's metadata, evaluated fresh.
    pub async fn permissions_for(&self, auth_metadata: &Value) -> Map<String, Value> {
        let spec = self.cached.read().await;
        super::construct_rules_memory_object(auth_metadata, &spec)
    }

    pub async fn replace(&self, spec: RulesSpec) -> StoreResult<()> {
        let mut document = spec.to_document();
        document.insert("_id".into(), Value::String(RULES_DOC_ID.into()));

        let query = crate::query::Query::parse(&serde_json::json!({ "_id": RULES_DOC_ID }))
            .map_err(|e| crate::store::StoreError::Other(e.to_string()))?;

        self.store
            .update(
                "rules",
                &query,
                &Value::Object(document),
                crate::store::UpdateOptions { upsert: true, ..Default::default() },
            )
            .await?;

        *self.cached.write().await = spec;
        Ok(())
    }

    pub async fn refresh(&self) -> StoreResult<()> {
        if let Some(document) = self.store.get("rules", RULES_DOC_ID).await? {
            *self.cached.write().await = RulesSpec::from_document(&document);
        }
        Ok(())
    }

    /// Keeps the cache in step with the rules database.
    pub fn watch(self: &Arc<Self>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let stream = match this.store.client().changes_stream(names::SYS_RULES, "now").await
                {
                    Ok(stream) => stream,
                    Err(err) => {
                        tracing::warn!(%err, "rules changes feed unavailable; retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };

                tokio::pin!(stream);
                use futures_util::StreamExt;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(event) if event.id == RULES_DOC_ID => {
                            if let Err(err) = this.refresh().await {
                                tracing::warn!(%err, "failed to refresh rules cache");
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(%err, "rules changes feed error; reconnecting");
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    }
}

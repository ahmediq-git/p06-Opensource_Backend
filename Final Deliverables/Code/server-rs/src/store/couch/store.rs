//! [`Store`] over CouchDB.
//!
//! Three things here are not simple pass-throughs and are worth knowing about:
//!
//! * **Post-filtering.** Mango selectors are sound over-approximations (see
//!   [`crate::query::mango`]). When a selector is not exact, results are paged
//!   out of CouchDB and re-filtered with the exact NeDB matcher, so the answer
//!   is always NeDB's answer.
//! * **Read-modify-write.** CouchDB has no update operators, so `update` reads
//!   the matching documents, applies the modifiers in-process and writes them
//!   back, retrying on `409 Conflict`.
//! * **Unique indexes.** CouchDB has no unique constraint. Declared unique
//!   fields are enforced with reservation documents in `ezsys_unique`, whose
//!   `_id` encodes collection/field/value; CouchDB's own `_id` uniqueness does
//!   the work.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::RwLock;

use super::client::{CouchClient, FindRequest};
use crate::query::{Query, mango, matcher, update as update_ops};
use crate::store::{
    Document, FindOptions, FindPage, IndexSpec, Store, StoreError, StoreResult, UpdateOptions,
    UpdateOutcome, names,
};

/// Documents fetched per round trip when post-filtering.
const PAGE_SIZE: u64 = 1_000;

/// Hard ceiling on documents examined for one query, so a pathological
/// unindexed filter cannot pin the process indefinitely.
const MAX_SCAN: u64 = 200_000;

/// Attempts before giving up on a write that keeps losing a conflict race.
const CONFLICT_RETRIES: usize = 5;

pub struct CouchStore {
    client: CouchClient,
    policy: mango::Policy,
    /// collection -> unique field names, cached so the write path does not
    /// query `ezsys_indices` on every insert.
    unique_fields: Arc<RwLock<HashMap<String, Vec<String>>>>,
}

impl CouchStore {
    pub async fn connect(client: CouchClient) -> StoreResult<Self> {
        client.ping().await?;

        let store = Self {
            client,
            policy: mango::Policy::default(),
            unique_fields: Arc::new(RwLock::new(HashMap::new())),
        };

        for db in [
            names::SYS_CONFIG,
            names::SYS_ADMINS,
            names::SYS_RULES,
            names::SYS_INDICES,
            names::SYS_FUNCTIONS,
            names::SYS_FILES,
            names::SYS_UNIQUE,
        ] {
            store.client.create_database(db).await?;
        }

        store.reload_unique_cache().await?;
        Ok(store)
    }

    pub fn client(&self) -> &CouchClient {
        &self.client
    }

    /// Collection name -> database name. System collections that the Bun
    /// server kept in `./data/<name>.json` alongside user data get the
    /// `ezsys_` namespace; everything else is an ordinary user collection.
    pub fn db_for(&self, collection: &str) -> String {
        match collection {
            "config" => names::SYS_CONFIG.to_string(),
            "rules" => names::SYS_RULES.to_string(),
            "functions" => names::SYS_FUNCTIONS.to_string(),
            "indices" => names::SYS_INDICES.to_string(),
            other => names::db_name_for(other),
        }
    }

    async fn reload_unique_cache(&self) -> StoreResult<()> {
        let specs = self.list_indexes(None).await?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for spec in specs.into_iter().filter(|s| s.unique) {
            map.entry(spec.collection).or_default().push(spec.field);
        }
        *self.unique_fields.write().await = map;
        Ok(())
    }

    async fn unique_fields_for(&self, collection: &str) -> Vec<String> {
        self.unique_fields
            .read()
            .await
            .get(collection)
            .cloned()
            .unwrap_or_default()
    }

    // -- unique-value reservations ------------------------------------------

    /// Claims one reservation per declared unique field. Returns the claimed
    /// ids so they can be released if the subsequent write fails.
    async fn claim_unique(
        &self,
        collection: &str,
        doc: &Document,
        owner: &str,
    ) -> StoreResult<Vec<String>> {
        let fields = self.unique_fields_for(collection).await;
        let mut claimed = Vec::new();

        for field in fields {
            // NeDB's unique indexes ignore documents where the field is absent
            // (sparse behaviour), which is why `users` can hold OAuth records
            // with no username.
            let Some(value) = doc.get(&field) else { continue };
            if value.is_null() {
                continue;
            }

            let key = names::unique_key(collection, &field, value);
            let mut reservation = Map::new();
            reservation.insert("owner".into(), json!(owner));
            reservation.insert("collection".into(), json!(collection));
            reservation.insert("field".into(), json!(field));

            match self.client.put_doc(names::SYS_UNIQUE, &key, &reservation).await {
                Ok(_) => claimed.push(key),
                Err(StoreError::Conflict { .. }) => {
                    // Someone holds it. If it is this very document (an update
                    // that did not change the value) that is fine.
                    let existing = self.client.get_doc(names::SYS_UNIQUE, &key).await?;
                    let held_by = existing
                        .as_ref()
                        .and_then(|d| d.get("owner"))
                        .and_then(Value::as_str);
                    if held_by == Some(owner) {
                        continue;
                    }
                    self.release_unique(&claimed).await;
                    return Err(StoreError::UniqueViolation {
                        collection: collection.to_string(),
                        field,
                    });
                }
                Err(err) => {
                    self.release_unique(&claimed).await;
                    return Err(err);
                }
            }
        }

        Ok(claimed)
    }

    async fn release_unique(&self, keys: &[String]) {
        for key in keys {
            if let Ok(Some(doc)) = self.client.get_doc(names::SYS_UNIQUE, key).await
                && let Some(rev) = doc.get("_rev").and_then(Value::as_str)
            {
                let _ = self.client.delete_doc(names::SYS_UNIQUE, key, rev).await;
            }
        }
    }

    /// Drops reservations held by a document that is being removed or whose
    /// unique values changed.
    async fn release_for_document(&self, collection: &str, doc: &Document) {
        let fields = self.unique_fields_for(collection).await;
        let mut keys = Vec::new();
        for field in fields {
            if let Some(value) = doc.get(&field)
                && !value.is_null()
            {
                keys.push(names::unique_key(collection, &field, value));
            }
        }
        self.release_unique(&keys).await;
    }

    // -- querying ------------------------------------------------------------

    /// Runs a query, post-filtering when the Mango selector is not exact.
    ///
    /// `collect_all` forces every match to be gathered (needed when sorting in
    /// memory); otherwise the scan stops as soon as enough matches exist to
    /// satisfy `skip + limit`.
    async fn scan(
        &self,
        db: &str,
        query: &Query,
        opts: &FindOptions,
        collect_all: bool,
    ) -> StoreResult<Vec<Document>> {
        let translated = mango::translate(query, self.policy);
        let needed = match (collect_all, opts.limit) {
            (false, Some(limit)) => Some(limit + opts.skip.unwrap_or(0)),
            _ => None,
        };

        // A projection cannot be pushed down when the results still have to be
        // re-filtered: the matcher would be handed documents stripped of the
        // very fields the query asks about, and would reject all of them.
        // Project in memory afterwards instead.
        let push_projection = translated.exact;
        let projection = opts.fields.clone();

        let mut collected: Vec<Document> = Vec::new();
        let mut bookmark: Option<String> = None;
        let mut scanned: u64 = 0;

        loop {
            let request = FindRequest {
                selector: translated.selector.clone(),
                limit: Some(PAGE_SIZE),
                bookmark: bookmark.clone(),
                fields: push_projection.then(|| projection.clone()).flatten(),
                ..Default::default()
            };

            let response = self.client.find(db, &request).await?;
            let returned = response.docs.len() as u64;
            scanned += returned;

            for doc in response.docs {
                if translated.exact || matcher::matches_map(&doc, query) {
                    collected.push(doc);
                }
            }

            bookmark = response.bookmark;

            if returned < PAGE_SIZE {
                break; // exhausted
            }
            if let Some(needed) = needed
                && collected.len() as u64 >= needed
            {
                break;
            }
            if scanned >= MAX_SCAN {
                tracing::warn!(
                    db,
                    scanned,
                    "query hit the scan ceiling; results may be incomplete -- add an index"
                );
                break;
            }
        }

        // Honour the requested projection that could not be pushed down.
        if !push_projection
            && let Some(fields) = &projection
        {
            for document in &mut collected {
                document.retain(|key, _| key == "_id" || fields.iter().any(|f| f == key));
            }
        }

        Ok(collected)
    }

    /// The fast path: an exact selector with a pushable sort lets CouchDB do
    /// the whole job, including `limit`/`skip`.
    async fn find_pushed_down(
        &self,
        db: &str,
        query: &Query,
        opts: &FindOptions,
    ) -> StoreResult<Option<FindPage>> {
        let translated = mango::translate(query, self.policy);
        if !translated.exact {
            return Ok(None);
        }

        let sort = opts.sort.as_ref().and_then(mango::sort_to_mango);

        // `_find` defaults `limit` to 25 when the field is absent, so an
        // unbounded request must page explicitly rather than omit it. NeDB
        // returned every matching document, and the admin UI's document list
        // asks for exactly that -- omitting the field silently truncated every
        // collection to its first 25 rows.
        let page_size = opts.limit.unwrap_or(PAGE_SIZE).min(PAGE_SIZE);

        let mut collected: Vec<Document> = Vec::new();
        let mut bookmark = opts.bookmark.clone();
        let mut skip = opts.skip;

        loop {
            let remaining = opts.limit.map(|limit| limit - collected.len() as u64);
            let request = FindRequest {
                selector: translated.selector.clone(),
                sort: sort.clone(),
                limit: Some(remaining.map(|r| r.min(page_size)).unwrap_or(page_size)),
                // `skip` applies to the first page only; subsequent pages
                // continue from the bookmark.
                skip: skip.take(),
                fields: opts.fields.clone(),
                bookmark: bookmark.clone(),
                ..Default::default()
            };

            let response = match self.client.find(db, &request).await {
                Ok(response) => response,
                // CouchDB refuses to sort without a covering index. That is a
                // routine situation here because collections are created on
                // demand and the Bun server never required an index to sort,
                // so fall back to sorting in memory rather than failing.
                Err(StoreError::Couch { status: 400, .. }) if sort.is_some() => return Ok(None),
                Err(err) => return Err(err),
            };

            let returned = response.docs.len() as u64;
            collected.extend(response.docs);
            bookmark = response.bookmark;

            // Exhausted, or the caller's limit is satisfied.
            if returned < page_size {
                break;
            }
            if let Some(limit) = opts.limit
                && collected.len() as u64 >= limit
            {
                break;
            }
            if collected.len() as u64 >= MAX_SCAN {
                tracing::warn!(db, "list hit the scan ceiling; results may be incomplete");
                break;
            }
        }

        Ok(Some(FindPage { docs: collected, bookmark }))
    }
}

#[async_trait]
impl Store for CouchStore {
    // -- collection lifecycle ------------------------------------------------

    async fn create_collection(&self, collection: &str) -> StoreResult<()> {
        names::validate_collection_name(collection)
            .map_err(|_| StoreError::InvalidCollectionName(collection.to_string()))?;

        let db = self.db_for(collection);
        let created = self.client.create_database(&db).await?;
        if !created {
            return Err(StoreError::CollectionExists(collection.to_string()));
        }

        // Every collection gets timestamp indexes up front: the admin UI sorts
        // by `createdAt` on essentially every screen, and an unindexed Mango
        // sort would otherwise fall back to an in-memory sort of the whole
        // collection.
        for field in ["createdAt", "updatedAt"] {
            let _ = self
                .client
                .create_index(&db, &[field.to_string()], &format!("idx_{field}"))
                .await;
        }

        Ok(())
    }

    async fn drop_collection(&self, collection: &str) -> StoreResult<()> {
        let db = self.db_for(collection);
        self.client.delete_database(&db).await?;

        // Drop the collection's index registry entries and unique reservations.
        let registry = Query::parse(&json!({ "collection": collection }))
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let stale = self
            .scan(names::SYS_INDICES, &registry, &FindOptions::default(), true)
            .await
            .unwrap_or_default();
        let tombstones: Vec<Document> = stale
            .into_iter()
            .filter_map(|doc| {
                let mut doc = doc;
                doc.insert("_deleted".into(), json!(true));
                doc.contains_key("_rev").then_some(doc)
            })
            .collect();
        let _ = self.client.bulk_docs(names::SYS_INDICES, tombstones).await;

        self.unique_fields.write().await.remove(collection);
        Ok(())
    }

    async fn collection_exists(&self, collection: &str) -> StoreResult<bool> {
        self.client.database_exists(&self.db_for(collection)).await
    }

    // -- documents -----------------------------------------------------------

    async fn insert(&self, collection: &str, mut doc: Document) -> StoreResult<Document> {
        let db = self.db_for(collection);

        // NeDB-shaped ids: 16 alphanumeric characters. Keeping the format
        // means migrated and newly created records look alike, and any client
        // that pattern-matches on ids keeps working.
        let id = match doc.get("_id").and_then(Value::as_str) {
            Some(existing) => existing.to_string(),
            None => nedb_style_id(),
        };
        doc.insert("_id".into(), json!(id));

        // `timestampData: true` was set on every datastore in the original.
        // NeDB stored Date objects, which JSON-serialised to ISO-8601 on the
        // way out, so ISO-8601 on disk is wire-compatible.
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        doc.entry("createdAt".to_string()).or_insert(json!(now));
        doc.insert("updatedAt".into(), json!(now));

        let claimed = self.claim_unique(collection, &doc, &id).await?;

        match self.client.put_doc(&db, &id, &doc).await {
            Ok(ack) => {
                doc.insert("_rev".into(), json!(ack.rev));
                Ok(doc)
            }
            Err(err) => {
                self.release_unique(&claimed).await;
                Err(err)
            }
        }
    }

    async fn get(&self, collection: &str, id: &str) -> StoreResult<Option<Document>> {
        self.client.get_doc(&self.db_for(collection), id).await
    }

    async fn bulk_get(&self, collection: &str, ids: &[String]) -> StoreResult<Vec<Document>> {
        self.client.bulk_get(&self.db_for(collection), ids).await
    }

    async fn find(
        &self,
        collection: &str,
        query: &Query,
        opts: &FindOptions,
    ) -> StoreResult<FindPage> {
        let db = self.db_for(collection);

        if let Some(page) = self.find_pushed_down(&db, query, opts).await? {
            return Ok(page);
        }

        // Sorting in memory needs the complete match set.
        let needs_full = opts.sort.as_ref().map(|s| !s.is_empty()).unwrap_or(false);
        let mut docs = self.scan(&db, query, opts, needs_full).await?;

        if let Some(sort) = &opts.sort {
            matcher::sort_docs(&mut docs, sort);
        }

        let skip = opts.skip.unwrap_or(0) as usize;
        let docs: Vec<Document> = match opts.limit {
            Some(limit) => docs.into_iter().skip(skip).take(limit as usize).collect(),
            None => docs.into_iter().skip(skip).collect(),
        };

        Ok(FindPage { docs, bookmark: None })
    }

    async fn find_one(&self, collection: &str, query: &Query) -> StoreResult<Option<Document>> {
        let opts = FindOptions { limit: Some(1), ..Default::default() };
        Ok(self.find(collection, query, &opts).await?.docs.into_iter().next())
    }

    async fn count(&self, collection: &str, query: &Query) -> StoreResult<u64> {
        let db = self.db_for(collection);

        // `{}` is answered from database metadata in constant time, which is
        // strictly better than NeDB's full scan.
        if matches!(query, Query::All) {
            let total = self.client.doc_count(&db).await?;
            // `doc_count` includes the design documents backing Mango indexes.
            let design = self.client.list_indexes(&db).await.map(count_design_docs)?;
            return Ok(total.saturating_sub(design));
        }

        let opts = FindOptions {
            fields: Some(vec!["_id".into()]),
            ..Default::default()
        };
        Ok(self.scan(&db, query, &opts, true).await?.len() as u64)
    }

    async fn update(
        &self,
        collection: &str,
        query: &Query,
        update: &Value,
        opts: UpdateOptions,
    ) -> StoreResult<UpdateOutcome> {
        let db = self.db_for(collection);

        let find_opts = FindOptions {
            limit: if opts.multi { None } else { Some(1) },
            ..Default::default()
        };
        let targets = self.find(collection, query, &find_opts).await?.docs;

        if targets.is_empty() {
            if !opts.upsert {
                return Ok(UpdateOutcome::default());
            }
            // NeDB builds the upserted document from the query's equality
            // clauses, then applies the modifiers on top.
            let mut seed = seed_from_query(query);
            if update_ops::is_modifier_update(update) {
                seed = update_ops::apply(&seed, update).map_err(|e| StoreError::Other(e.to_string()))?;
            } else if let Some(object) = update.as_object() {
                seed = object.clone();
            }
            seed.remove("_rev");
            let inserted = self.insert(collection, seed).await?;
            return Ok(UpdateOutcome {
                num_replaced: 1,
                upserted: Some(inserted),
                docs: Vec::new(),
            });
        }

        let mut replaced = 0u64;
        let mut written = Vec::new();

        for target in targets {
            let id = target
                .get("_id")
                .and_then(Value::as_str)
                .ok_or_else(|| StoreError::Other("document without _id".into()))?
                .to_string();

            let mut current = target;
            let mut attempt = 0;

            loop {
                let mut next = update_ops::apply(&current, update)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
                next.insert("_id".into(), json!(id));
                if let Some(rev) = current.get("_rev") {
                    next.insert("_rev".into(), rev.clone());
                }
                next.insert(
                    "updatedAt".into(),
                    json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                );

                // Re-claim uniqueness only if a unique value actually changed.
                let claimed = if unique_values_changed(&current, &next, &self.unique_fields_for(collection).await) {
                    self.claim_unique(collection, &next, &id).await?
                } else {
                    Vec::new()
                };

                match self.client.put_doc(&db, &id, &next).await {
                    Ok(ack) => {
                        next.insert("_rev".into(), json!(ack.rev));
                        replaced += 1;
                        if opts.return_updated_docs {
                            written.push(next);
                        }
                        break;
                    }
                    Err(StoreError::Conflict { .. }) if attempt < CONFLICT_RETRIES => {
                        self.release_unique(&claimed).await;
                        attempt += 1;
                        match self.client.get_doc(&db, &id).await? {
                            Some(fresh) => current = fresh,
                            // Deleted underneath us; nothing left to update.
                            None => break,
                        }
                    }
                    Err(err) => {
                        self.release_unique(&claimed).await;
                        return Err(err);
                    }
                }
            }
        }

        Ok(UpdateOutcome { num_replaced: replaced, upserted: None, docs: written })
    }

    async fn remove(&self, collection: &str, query: &Query, multi: bool) -> StoreResult<u64> {
        let db = self.db_for(collection);
        let find_opts = FindOptions {
            limit: if multi { None } else { Some(1) },
            ..Default::default()
        };
        let targets = self.find(collection, query, &find_opts).await?.docs;
        if targets.is_empty() {
            return Ok(0);
        }

        let mut tombstones = Vec::with_capacity(targets.len());
        for doc in &targets {
            let (Some(id), Some(rev)) = (
                doc.get("_id").and_then(Value::as_str),
                doc.get("_rev").and_then(Value::as_str),
            ) else {
                continue;
            };
            let mut tombstone = Map::new();
            tombstone.insert("_id".into(), json!(id));
            tombstone.insert("_rev".into(), json!(rev));
            tombstone.insert("_deleted".into(), json!(true));
            tombstones.push(tombstone);
        }

        let acks = self.client.bulk_docs(&db, tombstones).await?;
        let removed = acks.iter().filter(|ack| ack.error.is_none()).count() as u64;

        for doc in &targets {
            self.release_for_document(collection, doc).await;
        }

        Ok(removed)
    }

    // -- indexes -------------------------------------------------------------

    async fn ensure_index(&self, spec: &IndexSpec) -> StoreResult<()> {
        let db = self.db_for(&spec.collection);
        self.client
            .create_index(&db, std::slice::from_ref(&spec.field), &format!("idx_{}", spec.field))
            .await?;

        // Record the declared intent. `unique` has no CouchDB equivalent, so
        // the registry is the only place the write path can learn about it.
        let existing = self
            .find_one(
                "indices",
                &Query::parse(&json!({ "collection": &spec.collection, "on": &spec.field }))
                    .map_err(|e| StoreError::Other(e.to_string()))?,
            )
            .await?;

        if existing.is_none() {
            let mut doc = Map::new();
            doc.insert("collection".into(), json!(spec.collection));
            doc.insert("on".into(), json!(spec.field));
            doc.insert("unique".into(), json!(spec.unique));
            self.insert("indices", doc).await?;
        }

        if spec.unique {
            // Backfill reservations for documents already present, so an index
            // added after the fact still rejects future duplicates.
            let existing_docs = self
                .scan(&db, &Query::All, &FindOptions::default(), true)
                .await?;
            for doc in existing_docs {
                if let Some(id) = doc.get("_id").and_then(Value::as_str)
                    && let Some(value) = doc.get(&spec.field)
                    && !value.is_null()
                {
                    let key = names::unique_key(&spec.collection, &spec.field, value);
                    let mut reservation = Map::new();
                    reservation.insert("owner".into(), json!(id));
                    reservation.insert("collection".into(), json!(spec.collection));
                    reservation.insert("field".into(), json!(spec.field));
                    let _ = self.client.put_doc(names::SYS_UNIQUE, &key, &reservation).await;
                }
            }
        }

        self.unique_fields
            .write()
            .await
            .entry(spec.collection.clone())
            .or_default()
            .retain(|f| f != &spec.field);
        if spec.unique {
            self.unique_fields
                .write()
                .await
                .entry(spec.collection.clone())
                .or_default()
                .push(spec.field.clone());
        }

        Ok(())
    }

    async fn drop_index(&self, collection: &str, field: &str) -> StoreResult<()> {
        let db = self.db_for(collection);
        for index in self.client.list_indexes(&db).await? {
            let name = index.get("name").and_then(Value::as_str).unwrap_or_default();
            let ddoc = index.get("ddoc").and_then(Value::as_str).unwrap_or_default();
            let covers = index
                .get("def")
                .and_then(|def| def.get("fields"))
                .and_then(Value::as_array)
                .map(|fields| {
                    fields.len() == 1
                        && fields[0].as_object().is_some_and(|f| f.contains_key(field))
                })
                .unwrap_or(false);
            if covers && !ddoc.is_empty() {
                self.client.delete_index(&db, ddoc, name).await?;
            }
        }

        let registry_query =
            Query::parse(&json!({ "collection": collection, "on": field }))
                .map_err(|e| StoreError::Other(e.to_string()))?;
        self.remove("indices", &registry_query, true).await?;

        if let Some(fields) = self.unique_fields.write().await.get_mut(collection) {
            fields.retain(|f| f != field);
        }
        Ok(())
    }

    async fn list_indexes(&self, collection: Option<&str>) -> StoreResult<Vec<IndexSpec>> {
        let query = match collection {
            Some(name) => Query::parse(&json!({ "collection": name }))
                .map_err(|e| StoreError::Other(e.to_string()))?,
            None => Query::All,
        };
        let docs = self
            .scan(names::SYS_INDICES, &query, &FindOptions::default(), true)
            .await?;

        Ok(docs
            .into_iter()
            .filter_map(|doc| {
                Some(IndexSpec {
                    collection: doc.get("collection")?.as_str()?.to_string(),
                    field: doc.get("on")?.as_str()?.to_string(),
                    unique: doc.get("unique").and_then(Value::as_bool).unwrap_or(false),
                })
            })
            .collect())
    }

    async fn compact(&self, collection: &str) -> StoreResult<()> {
        self.client.compact(&self.db_for(collection)).await
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// NeDB's `customUtils.uid(16)`: 16 characters of URL-safe randomness.
pub fn nedb_style_id() -> String {
    use rand::prelude::*;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..16)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

fn count_design_docs(indexes: Vec<Value>) -> u64 {
    let mut ddocs: Vec<&str> = indexes
        .iter()
        .filter_map(|index| index.get("ddoc").and_then(Value::as_str))
        .collect();
    ddocs.sort_unstable();
    ddocs.dedup();
    ddocs.len() as u64
}

fn unique_values_changed(before: &Document, after: &Document, fields: &[String]) -> bool {
    fields.iter().any(|field| before.get(field) != after.get(field))
}

/// NeDB seeds an upserted document from the query's equality clauses.
fn seed_from_query(query: &Query) -> Document {
    fn collect(query: &Query, into: &mut Document) {
        match query {
            Query::And(branches) => branches.iter().for_each(|b| collect(b, into)),
            Query::Field { path, cond: crate::query::FieldCond::Eq(value) }
                if path.0.len() == 1 =>
            {
                into.insert(path.0[0].clone(), value.clone());
            }
            _ => {}
        }
    }
    let mut seed = Map::new();
    collect(query, &mut seed);
    seed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_look_like_nedb_ids() {
        let id = nedb_style_id();
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(id, nedb_style_id(), "ids must differ");
    }

    #[test]
    fn upsert_seed_uses_equality_clauses_only() {
        let query = Query::parse(&json!({ "a": 1, "b": { "$gt": 2 } })).unwrap();
        let seed = seed_from_query(&query);
        assert_eq!(seed.get("a"), Some(&json!(1)));
        assert!(!seed.contains_key("b"), "non-equality clauses are not seeded");
    }

    #[test]
    fn system_collections_map_into_their_own_namespace() {
        let store_db = |name: &str| match name {
            "config" => names::SYS_CONFIG.to_string(),
            "rules" => names::SYS_RULES.to_string(),
            "functions" => names::SYS_FUNCTIONS.to_string(),
            "indices" => names::SYS_INDICES.to_string(),
            other => names::db_name_for(other),
        };
        assert_eq!(store_db("config"), "ezsys_config");
        // `users` and `logs` stay ordinary collections because the record API
        // addresses both of them.
        assert_eq!(store_db("users"), "ez_users");
        assert_eq!(store_db("logs"), "ez_logs");
    }

    #[test]
    fn design_docs_are_counted_once_per_ddoc() {
        let indexes = vec![
            json!({ "ddoc": "_design/a" }),
            json!({ "ddoc": "_design/a" }),
            json!({ "ddoc": "_design/b" }),
            json!({ "ddoc": null }),
        ];
        assert_eq!(count_design_docs(indexes), 2);
    }
}

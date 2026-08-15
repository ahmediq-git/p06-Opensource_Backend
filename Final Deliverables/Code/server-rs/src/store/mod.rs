//! Storage abstraction.
//!
//! Everything the API layer does with documents goes through [`Store`]. The
//! only implementation today is [`couch::CouchStore`], but the Bun server
//! funnelled all persistence through `getCollection()` plus the eight
//! functions in `controllers/record-crud.ts`, so keeping a trait here costs
//! almost nothing and leaves room for an embedded backend later (which the
//! single-binary distribution in `Executables/` will eventually want).

pub mod couch;
pub mod names;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::query::{Query, SortSpec};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("document `{id}` not found in `{db}`")]
    NotFound { db: String, id: String },

    #[error("update conflict on `{id}` in `{db}`")]
    Conflict { db: String, id: String },

    #[error("duplicate value for unique field `{field}` in `{collection}`")]
    UniqueViolation { collection: String, field: String },

    #[error("collection `{0}` does not exist")]
    NoSuchCollection(String),

    #[error("collection `{0}` already exists")]
    CollectionExists(String),

    #[error("invalid collection name `{0}`")]
    InvalidCollectionName(String),

    #[error("couchdb transport error: {0}")]
    Transport(String),

    #[error("couchdb error {status}: {error} ({reason})")]
    Couch { status: u16, error: String, reason: String },

    #[error("{0}")]
    Other(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

/// A stored document. CouchDB's `_rev` is carried through so callers that need
/// optimistic concurrency can use it; the record API strips it on the way out
/// only where the Bun server's responses had no such field.
pub type Document = serde_json::Map<String, Value>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteResult {
    pub id: String,
    pub rev: String,
}

#[derive(Debug, Clone, Default)]
pub struct FindOptions {
    pub sort: Option<SortSpec>,
    pub limit: Option<u64>,
    pub skip: Option<u64>,
    /// Mango `fields` projection. `None` fetches whole documents.
    pub fields: Option<Vec<String>>,
    /// Bookmark pagination, which is what CouchDB actually wants instead of
    /// `skip`. Exposed for new SDK versions; the legacy `offset` parameter
    /// still maps to `skip`.
    pub bookmark: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FindPage {
    pub docs: Vec<Document>,
    pub bookmark: Option<String>,
}

/// Declared intent for an index. CouchDB has no unique constraint, so `unique`
/// is enforced by the write path via reservation documents; it is recorded
/// here because the intent has to live somewhere the writer can read it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexSpec {
    pub collection: String,
    #[serde(rename = "on")]
    pub field: String,
    pub unique: bool,
}

#[async_trait]
pub trait Store: Send + Sync + 'static {
    // -- collection lifecycle ------------------------------------------------
    async fn create_collection(&self, collection: &str) -> StoreResult<()>;
    async fn drop_collection(&self, collection: &str) -> StoreResult<()>;
    async fn collection_exists(&self, collection: &str) -> StoreResult<bool>;

    // -- documents -----------------------------------------------------------
    async fn insert(&self, collection: &str, doc: Document) -> StoreResult<Document>;
    async fn get(&self, collection: &str, id: &str) -> StoreResult<Option<Document>>;
    async fn bulk_get(&self, collection: &str, ids: &[String]) -> StoreResult<Vec<Document>>;
    async fn find(
        &self,
        collection: &str,
        query: &Query,
        opts: &FindOptions,
    ) -> StoreResult<FindPage>;
    async fn find_one(&self, collection: &str, query: &Query) -> StoreResult<Option<Document>>;
    async fn count(&self, collection: &str, query: &Query) -> StoreResult<u64>;

    /// NeDB-style update. `update` may contain update operators (`$set`,
    /// `$push`, ...) or be a whole replacement document. CouchDB has neither,
    /// so this is read-modify-write with bounded retry on 409.
    async fn update(
        &self,
        collection: &str,
        query: &Query,
        update: &Value,
        opts: UpdateOptions,
    ) -> StoreResult<UpdateOutcome>;

    async fn remove(
        &self,
        collection: &str,
        query: &Query,
        multi: bool,
    ) -> StoreResult<u64>;

    // -- indexes -------------------------------------------------------------
    async fn ensure_index(&self, spec: &IndexSpec) -> StoreResult<()>;
    async fn drop_index(&self, collection: &str, field: &str) -> StoreResult<()>;
    async fn list_indexes(&self, collection: Option<&str>) -> StoreResult<Vec<IndexSpec>>;

    // -- maintenance ---------------------------------------------------------
    async fn compact(&self, collection: &str) -> StoreResult<()>;
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct UpdateOptions {
    #[serde(default)]
    pub multi: bool,
    #[serde(default)]
    pub upsert: bool,
    #[serde(default, rename = "returnUpdatedDocs")]
    pub return_updated_docs: bool,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateOutcome {
    pub num_replaced: u64,
    pub upserted: Option<Document>,
    pub docs: Vec<Document>,
}

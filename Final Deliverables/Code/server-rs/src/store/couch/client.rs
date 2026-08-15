//! A thin, purpose-built CouchDB HTTP client.
//!
//! Written by hand rather than pulled from a crate because the surface we need
//! is most of CouchDB's interesting API -- Mango `_find`, `_bulk_docs`,
//! `_bulk_get`, `_index`, continuous `_changes`, `_all_docs`, attachments --
//! and because conflict/not-found handling has to map onto our own error type
//! precisely. A general-purpose client would be a thicker dependency for less
//! control.

use std::time::Duration;

use futures_util::{Stream, StreamExt};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::store::{StoreError, StoreResult, WriteResult};

#[derive(Debug, Clone)]
pub struct CouchConfig {
    pub url: String,
    pub username: String,
    pub password: String,
    pub request_timeout: Duration,
}

impl Default for CouchConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:5984".into(),
            username: String::new(),
            password: String::new(),
            request_timeout: Duration::from_secs(30),
        }
    }
}

impl CouchConfig {
    /// Reads the same environment variables the deployment docs describe.
    pub fn from_env() -> Self {
        let default = Self::default();
        Self {
            url: std::env::var("COUCHDB_URL").unwrap_or(default.url),
            username: std::env::var("COUCHDB_USER").unwrap_or_default(),
            password: std::env::var("COUCHDB_PASSWORD").unwrap_or_default(),
            request_timeout: std::env::var("COUCHDB_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .map(Duration::from_secs)
                .unwrap_or(default.request_timeout),
        }
    }
}

#[derive(Clone)]
pub struct CouchClient {
    http: Client,
    config: CouchConfig,
}

#[derive(Debug, Deserialize)]
struct CouchErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
struct WriteAck {
    id: String,
    rev: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct FindRequest {
    pub selector: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_index: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub execution_stats: bool,
}

#[derive(Debug, Deserialize)]
pub struct FindResponse {
    #[serde(default)]
    pub docs: Vec<Map<String, Value>>,
    #[serde(default)]
    pub bookmark: Option<String>,
    #[serde(default)]
    pub warning: Option<String>,
}

/// One row from a continuous `_changes` feed.
#[derive(Debug, Clone, Deserialize)]
pub struct ChangeEvent {
    pub seq: Value,
    pub id: String,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub doc: Option<Map<String, Value>>,
}

#[derive(Debug, Deserialize)]
pub struct BulkAck {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub ok: Option<bool>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

impl CouchClient {
    pub fn new(config: CouchConfig) -> StoreResult<Self> {
        let http = Client::builder()
            .timeout(config.request_timeout)
            // CouchDB keeps connections alive happily; pooling matters a lot
            // here because every record operation is at least one round trip.
            .pool_max_idle_per_host(32)
            .build()
            .map_err(|e| StoreError::Transport(e.to_string()))?;
        Ok(Self { http, config })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.config.url.trim_end_matches('/'), path.trim_start_matches('/'))
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let mut builder = self.http.request(method, self.url(path));
        if !self.config.username.is_empty() {
            builder = builder.basic_auth(&self.config.username, Some(&self.config.password));
        }
        builder
    }

    /// Sends a request and converts non-2xx responses into `StoreError`.
    async fn send(&self, builder: RequestBuilder, db: &str, id: &str) -> StoreResult<Response> {
        let response = builder
            .send()
            .await
            .map_err(|e| StoreError::Transport(e.to_string()))?;

        if response.status().is_success() {
            return Ok(response);
        }

        let status = response.status();
        let body: CouchErrorBody = response.json().await.unwrap_or(CouchErrorBody {
            error: "unknown".into(),
            reason: "no error body".into(),
        });

        Err(match status {
            StatusCode::NOT_FOUND => StoreError::NotFound { db: db.into(), id: id.into() },
            StatusCode::CONFLICT => StoreError::Conflict { db: db.into(), id: id.into() },
            _ => StoreError::Couch {
                status: status.as_u16(),
                error: body.error,
                reason: body.reason,
            },
        })
    }

    async fn json<T: for<'de> Deserialize<'de>>(
        &self,
        builder: RequestBuilder,
        db: &str,
        id: &str,
    ) -> StoreResult<T> {
        let response = self.send(builder, db, id).await?;
        response
            .json()
            .await
            .map_err(|e| StoreError::Transport(format!("decoding response from `{db}`: {e}")))
    }

    // -- server --------------------------------------------------------------

    /// `GET /_up` -- readiness probe used at boot so we fail loudly instead of
    /// on the first request.
    pub async fn ping(&self) -> StoreResult<()> {
        self.send(self.request(Method::GET, "_up"), "_up", "").await?;
        Ok(())
    }

    pub async fn list_databases(&self) -> StoreResult<Vec<String>> {
        self.json(self.request(Method::GET, "_all_dbs"), "_all_dbs", "").await
    }

    // -- databases -----------------------------------------------------------

    /// Returns `true` if the database was created, `false` if it already
    /// existed. CouchDB answers 412 for the latter, which is not an error here.
    pub async fn create_database(&self, db: &str) -> StoreResult<bool> {
        let response = self
            .request(Method::PUT, db)
            .send()
            .await
            .map_err(|e| StoreError::Transport(e.to_string()))?;

        match response.status() {
            s if s.is_success() => Ok(true),
            StatusCode::PRECONDITION_FAILED => Ok(false),
            status => {
                let body: CouchErrorBody = response.json().await.unwrap_or(CouchErrorBody {
                    error: "unknown".into(),
                    reason: String::new(),
                });
                Err(StoreError::Couch {
                    status: status.as_u16(),
                    error: body.error,
                    reason: body.reason,
                })
            }
        }
    }

    pub async fn delete_database(&self, db: &str) -> StoreResult<bool> {
        match self.send(self.request(Method::DELETE, db), db, "").await {
            Ok(_) => Ok(true),
            Err(StoreError::NotFound { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub async fn database_exists(&self, db: &str) -> StoreResult<bool> {
        let response = self
            .request(Method::HEAD, db)
            .send()
            .await
            .map_err(|e| StoreError::Transport(e.to_string()))?;
        Ok(response.status().is_success())
    }

    /// `doc_count` from `GET /{db}` -- an O(1) total that beats NeDB's scan for
    /// the unfiltered `count({})` case.
    pub async fn doc_count(&self, db: &str) -> StoreResult<u64> {
        #[derive(Deserialize)]
        struct Info {
            doc_count: u64,
        }
        let info: Info = self.json(self.request(Method::GET, db), db, "").await?;
        Ok(info.doc_count)
    }

    pub async fn compact(&self, db: &str) -> StoreResult<()> {
        self.send(
            self.request(Method::POST, &format!("{db}/_compact"))
                .json(&json!({})),
            db,
            "_compact",
        )
        .await?;
        Ok(())
    }

    // -- documents -----------------------------------------------------------

    pub async fn get_doc(&self, db: &str, id: &str) -> StoreResult<Option<Map<String, Value>>> {
        let path = format!("{db}/{}", urlencoding::encode(id));
        match self.json::<Map<String, Value>>(self.request(Method::GET, &path), db, id).await {
            Ok(doc) => Ok(Some(doc)),
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub async fn put_doc(
        &self,
        db: &str,
        id: &str,
        doc: &Map<String, Value>,
    ) -> StoreResult<WriteResult> {
        let path = format!("{db}/{}", urlencoding::encode(id));
        let ack: WriteAck = self
            .json(self.request(Method::PUT, &path).json(doc), db, id)
            .await?;
        Ok(WriteResult { id: ack.id, rev: ack.rev })
    }

    pub async fn delete_doc(&self, db: &str, id: &str, rev: &str) -> StoreResult<()> {
        let path = format!("{db}/{}?rev={}", urlencoding::encode(id), urlencoding::encode(rev));
        self.send(self.request(Method::DELETE, &path), db, id).await?;
        Ok(())
    }

    pub async fn bulk_docs(
        &self,
        db: &str,
        docs: Vec<Map<String, Value>>,
    ) -> StoreResult<Vec<BulkAck>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        self.json(
            self.request(Method::POST, &format!("{db}/_bulk_docs"))
                .json(&json!({ "docs": docs })),
            db,
            "_bulk_docs",
        )
        .await
    }

    /// One round trip for many ids -- this is what replaces the per-field,
    /// per-record query loop the Bun server used for `embed=true`.
    pub async fn bulk_get(&self, db: &str, ids: &[String]) -> StoreResult<Vec<Map<String, Value>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        #[derive(Deserialize)]
        struct BulkGetResponse {
            results: Vec<BulkGetResult>,
        }
        #[derive(Deserialize)]
        struct BulkGetResult {
            docs: Vec<BulkGetDoc>,
        }
        #[derive(Deserialize)]
        struct BulkGetDoc {
            #[serde(default)]
            ok: Option<Map<String, Value>>,
        }

        let payload = json!({
            "docs": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>()
        });

        let response: BulkGetResponse = self
            .json(
                self.request(Method::POST, &format!("{db}/_bulk_get"))
                    .json(&payload),
                db,
                "_bulk_get",
            )
            .await?;

        Ok(response
            .results
            .into_iter()
            .flat_map(|result| result.docs.into_iter().filter_map(|d| d.ok))
            .collect())
    }

    // -- mango ---------------------------------------------------------------

    pub async fn find(&self, db: &str, request: &FindRequest) -> StoreResult<FindResponse> {
        let response: FindResponse = self
            .json(
                self.request(Method::POST, &format!("{db}/_find"))
                    .json(request),
                db,
                "_find",
            )
            .await?;

        if let Some(warning) = &response.warning {
            // Almost always "no matching index found". Expected for small or
            // freshly created collections, and emitted on every poll of the
            // scheduler's queries, so it sits at trace rather than debug.
            tracing::trace!(db, warning, "mango query warning");
        }
        Ok(response)
    }

    pub async fn create_index(
        &self,
        db: &str,
        fields: &[String],
        name: &str,
    ) -> StoreResult<()> {
        let payload = json!({
            "index": { "fields": fields },
            "name": name,
            "type": "json",
        });
        self.send(
            self.request(Method::POST, &format!("{db}/_index"))
                .json(&payload),
            db,
            "_index",
        )
        .await?;
        Ok(())
    }

    pub async fn list_indexes(&self, db: &str) -> StoreResult<Vec<Value>> {
        #[derive(Deserialize)]
        struct IndexList {
            indexes: Vec<Value>,
        }
        let list: IndexList = self
            .json(self.request(Method::GET, &format!("{db}/_index")), db, "_index")
            .await?;
        Ok(list.indexes)
    }

    pub async fn delete_index(&self, db: &str, ddoc: &str, name: &str) -> StoreResult<()> {
        let ddoc = ddoc.trim_start_matches("_design/");
        let path = format!("{db}/_index/_design/{ddoc}/json/{name}");
        match self.send(self.request(Method::DELETE, &path), db, name).await {
            Ok(_) => Ok(()),
            Err(StoreError::NotFound { .. }) => Ok(()),
            Err(err) => Err(err),
        }
    }

    // -- views ---------------------------------------------------------------

    pub async fn put_design_doc(
        &self,
        db: &str,
        name: &str,
        doc: &Value,
    ) -> StoreResult<()> {
        let id = format!("_design/{name}");
        // Design docs are versioned by content: fetch the current rev so an
        // updated view definition replaces the old one instead of conflicting.
        let mut body = doc.clone();
        if let Some(existing) = self.get_doc(db, &id).await?
            && let Some(rev) = existing.get("_rev").and_then(Value::as_str)
            && let Some(map) = body.as_object_mut()
        {
            // Nothing to do if the definition is unchanged; avoids a rev bump
            // (and a view rebuild) on every boot.
            let mut candidate = map.clone();
            candidate.remove("_rev");
            let mut current = existing.clone();
            current.remove("_rev");
            current.remove("_id");
            candidate.remove("_id");
            if candidate == current {
                return Ok(());
            }
            map.insert("_rev".into(), json!(rev));
        }

        let map = body
            .as_object()
            .ok_or_else(|| StoreError::Other("design doc must be an object".into()))?;
        self.put_doc(db, &id, map).await?;
        Ok(())
    }

    pub async fn query_view(
        &self,
        db: &str,
        ddoc: &str,
        view: &str,
        params: &[(&str, String)],
    ) -> StoreResult<Value> {
        let query: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
            .collect();
        let path = format!("{db}/_design/{ddoc}/_view/{view}?{}", query.join("&"));
        self.json(self.request(Method::GET, &path), db, view).await
    }

    // -- changes -------------------------------------------------------------

    /// Continuous `_changes` feed as a stream of events.
    ///
    /// This is the whole realtime subsystem: it reports creates, updates *and*
    /// deletes (the Bun server only ever broadcast creates), survives restarts
    /// via `since`, and sees writes that did not come through this process.
    pub async fn changes_stream(
        &self,
        db: &str,
        since: &str,
    ) -> StoreResult<impl Stream<Item = StoreResult<ChangeEvent>> + Send + use<>> {
        let path = format!(
            "{db}/_changes?feed=continuous&include_docs=true&heartbeat=30000&since={}",
            urlencoding::encode(since)
        );

        // No read timeout on a feed that is meant to stay open forever.
        let mut builder = self
            .http
            .request(Method::GET, self.url(&path))
            .timeout(Duration::from_secs(60 * 60 * 24 * 365));
        if !self.config.username.is_empty() {
            builder = builder.basic_auth(&self.config.username, Some(&self.config.password));
        }

        let response = self.send(builder, db, "_changes").await?;
        let mut buffer = Vec::<u8>::new();
        let db = db.to_string();

        let stream = response.bytes_stream().flat_map(move |chunk| {
            let mut events: Vec<StoreResult<ChangeEvent>> = Vec::new();
            match chunk {
                Err(err) => events.push(Err(StoreError::Transport(format!(
                    "changes feed for `{db}`: {err}"
                )))),
                Ok(bytes) => {
                    buffer.extend_from_slice(&bytes);
                    // The continuous feed is newline-delimited JSON, with bare
                    // newlines as heartbeats and a final `{"last_seq":...}`.
                    while let Some(position) = buffer.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=position).collect();
                        let line = String::from_utf8_lossy(&line[..line.len() - 1]);
                        let line = line.trim();
                        if line.is_empty() || line.contains("\"last_seq\"") {
                            continue;
                        }
                        match serde_json::from_str::<ChangeEvent>(line) {
                            Ok(event) => events.push(Ok(event)),
                            Err(err) => tracing::warn!(db, %err, line, "unparsable change row"),
                        }
                    }
                }
            }
            futures_util::stream::iter(events)
        });

        Ok(stream)
    }
}

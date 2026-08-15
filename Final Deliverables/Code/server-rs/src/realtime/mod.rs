//! Realtime subscriptions, backed by CouchDB's `_changes` feed.
//!
//! The Bun server kept an in-process subscription map, emitted only from
//! `records.post("/create")` via an `EventEmitter`, and filtered with `sift`.
//! Updates and deletes were never broadcast at all, nothing survived a
//! restart, and a write that did not go through that one route was invisible.
//!
//! Here each subscribed collection gets a continuous `_changes` feed. That
//! reports creates, updates and deletes, resumes from a stored sequence after
//! a reconnect, and sees writes made by anything -- including the migration
//! tool or a second server instance.
//!
//! Feeds are started when a collection gains its first subscriber and stopped
//! when it loses its last, so an idle server holds no feeds open.
//!
//! The wire protocol is unchanged: socket.io v4 on port 3691, `subscribe` and
//! `unsubscribe` events carrying `{ collection, query }`, and records
//! delivered on an event named after the collection with a
//! `{ collection, record }` payload. The published `ezbase-ts` SDK talks to
//! this without modification.
//!
//! By default only creates are emitted, matching the original. Set
//! `EZBASE_REALTIME_ALL_EVENTS=1` to also receive updates and deletes.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};
use socketioxide::extract::{Data, SocketRef};
use socketioxide::socket::Sid;
use socketioxide::{SocketIo, layer::SocketIoLayer};
use tokio::sync::RwLock;

use crate::query::{Query, matcher};
use crate::store::couch::CouchStore;

struct Subscriber {
    sid: Sid,
    query: Query,
}

#[derive(Default)]
struct CollectionFeed {
    subscribers: Vec<Subscriber>,
    task: Option<tokio::task::JoinHandle<()>>,
}

pub struct RealtimeHub {
    store: Arc<CouchStore>,
    io: RwLock<Option<SocketIo>>,
    feeds: Arc<RwLock<HashMap<String, CollectionFeed>>>,
    all_events: bool,
}

impl RealtimeHub {
    pub fn new(store: Arc<CouchStore>) -> Arc<Self> {
        Arc::new(Self {
            store,
            io: RwLock::new(None),
            feeds: Arc::new(RwLock::new(HashMap::new())),
            all_events: std::env::var("EZBASE_REALTIME_ALL_EVENTS")
                .map(|value| value == "1")
                .unwrap_or(false),
        })
    }

    /// Builds the socket.io layer and registers the namespace handlers.
    pub async fn layer(self: &Arc<Self>) -> SocketIoLayer {
        let (layer, io) = SocketIo::new_layer();

        let hub = Arc::clone(self);
        io.ns("/", move |socket: SocketRef| {
            let hub = Arc::clone(&hub);
            async move {
                let sid = socket.id;

                {
                    let hub = Arc::clone(&hub);
                    socket.on(
                        "subscribe",
                        move |socket: SocketRef, Data::<Value>(data)| {
                            let hub = Arc::clone(&hub);
                            async move {
                                let collection = data
                                    .get("collection")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                let raw_query =
                                    data.get("query").cloned().unwrap_or_else(|| json!({}));

                                if collection.is_empty() {
                                    return;
                                }

                                hub.subscribe(sid, &collection, &raw_query).await;

                                // The SDK waits for this acknowledgement.
                                let _ = socket.emit(
                                    "subscribed",
                                    &json!({ "collection": collection, "query": raw_query }),
                                );
                            }
                        },
                    );
                }

                {
                    let hub = Arc::clone(&hub);
                    socket.on(
                        "unsubscribe",
                        move |socket: SocketRef, Data::<Value>(data)| {
                            let hub = Arc::clone(&hub);
                            async move {
                                let collection = data
                                    .get("collection")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                hub.unsubscribe(sid, &collection).await;
                                let _ = socket
                                    .emit("unsubscribed", &json!({ "collection": collection }));
                            }
                        },
                    );
                }

                {
                    let hub = Arc::clone(&hub);
                    socket.on_disconnect(move || {
                        let hub = Arc::clone(&hub);
                        async move {
                            hub.disconnect(sid).await;
                        }
                    });
                }
            }
        });

        *self.io.write().await = Some(io);
        layer
    }

    async fn subscribe(self: &Arc<Self>, sid: Sid, collection: &str, raw_query: &Value) {
        let query = match Query::parse(raw_query) {
            Ok(query) => query,
            Err(err) => {
                tracing::warn!(collection, %err, "ignoring subscription with an invalid query");
                return;
            }
        };

        let mut feeds = self.feeds.write().await;
        let feed = feeds.entry(collection.to_string()).or_default();

        // Re-subscribing with the same socket replaces the previous filter.
        feed.subscribers.retain(|s| s.sid != sid);
        feed.subscribers.push(Subscriber { sid, query });

        if feed.task.is_none() {
            feed.task = Some(self.spawn_feed(collection.to_string()));
            tracing::debug!(collection, "changes feed started");
        }
    }

    async fn unsubscribe(&self, sid: Sid, collection: &str) {
        let mut feeds = self.feeds.write().await;
        let Some(feed) = feeds.get_mut(collection) else { return };

        feed.subscribers.retain(|s| s.sid != sid);

        if feed.subscribers.is_empty() {
            if let Some(task) = feed.task.take() {
                task.abort();
                tracing::debug!(collection, "changes feed stopped; no subscribers left");
            }
            feeds.remove(collection);
        }
    }

    async fn disconnect(&self, sid: Sid) {
        let collections: Vec<String> = self.feeds.read().await.keys().cloned().collect();
        for collection in collections {
            self.unsubscribe(sid, &collection).await;
        }
    }

    fn spawn_feed(self: &Arc<Self>, collection: String) -> tokio::task::JoinHandle<()> {
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let db = hub.store.db_for(&collection);
            // `now` rather than `0`: a new subscriber wants what happens next,
            // not a replay of the collection's whole history.
            let mut since = String::from("now");

            loop {
                let stream = match hub.store.client().changes_stream(&db, &since).await {
                    Ok(stream) => stream,
                    Err(err) => {
                        tracing::warn!(collection, %err, "changes feed unavailable; retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        continue;
                    }
                };

                tokio::pin!(stream);
                use futures_util::StreamExt;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(event) => {
                            // Resume from here if the connection drops.
                            if let Some(seq) = event.seq.as_str() {
                                since = seq.to_string();
                            }
                            hub.dispatch(&collection, event).await;
                        }
                        Err(err) => {
                            tracing::warn!(collection, %err, "changes feed error; reconnecting");
                            break;
                        }
                    }
                }

                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
    }

    async fn dispatch(&self, collection: &str, event: crate::store::couch::ChangeEvent) {
        let record = match (&event.doc, event.deleted) {
            (_, true) => {
                if !self.all_events {
                    return;
                }
                json!({ "_id": event.id, "_deleted": true })
            }
            (Some(doc), false) => {
                // A first revision is a create; anything else is an update.
                let is_create = doc
                    .get("_rev")
                    .and_then(Value::as_str)
                    .map(|rev| rev.starts_with("1-"))
                    .unwrap_or(false);

                if !is_create && !self.all_events {
                    return;
                }

                // Design documents back Mango indexes and are not records.
                if event.id.starts_with("_design/") {
                    return;
                }

                let mut record = doc.clone();
                record.remove("_rev");
                Value::Object(record)
            }
            (None, false) => return,
        };

        let targets: Vec<Sid> = {
            let feeds = self.feeds.read().await;
            let Some(feed) = feeds.get(collection) else { return };
            feed.subscribers
                .iter()
                .filter(|subscriber| matcher::matches(&record, &subscriber.query))
                .map(|subscriber| subscriber.sid)
                .collect()
        };

        if targets.is_empty() {
            return;
        }

        let io = self.io.read().await;
        let Some(io) = io.as_ref() else { return };

        // The event name is the collection, and the payload shape is
        // `{ collection, record }` -- what `RealtimeService.subscribe` in the
        // SDK registers its callback against.
        let payload = json!({ "collection": collection, "record": record });

        for sid in targets {
            if let Some(socket) = io.get_socket(sid) {
                let _ = socket.emit(collection, &payload);
            }
        }
    }

    /// Number of collections currently being watched. Exposed for tests and
    /// diagnostics.
    pub async fn active_feeds(&self) -> usize {
        self.feeds.read().await.len()
    }
}

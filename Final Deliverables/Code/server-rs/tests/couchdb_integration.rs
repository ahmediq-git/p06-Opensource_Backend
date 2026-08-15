//! End-to-end tests against a real CouchDB.
//!
//! These are skipped unless `COUCHDB_URL` is set and reachable, so `cargo test`
//! stays green on a machine without a database. Run them with:
//!
//! ```sh
//! docker run -d -p 5984:5984 \
//!   -e COUCHDB_USER=admin -e COUCHDB_PASSWORD=password couchdb:3
//! COUCHDB_URL=http://127.0.0.1:5984 COUCHDB_USER=admin COUCHDB_PASSWORD=password \
//!   cargo test --test couchdb_integration -- --test-threads=1
//! ```
//!
//! Everything the store does that cannot be checked without a server lives
//! here: Mango translation against the real query engine, read-modify-write
//! under conflict, unique-index reservations, and the changes feed.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use server_rs::query::Query;
use server_rs::store::couch::{CouchClient, CouchConfig, CouchStore};
use server_rs::store::{FindOptions, IndexSpec, Store, StoreError, UpdateOptions};

/// Returns `None` when no database is configured, so callers can skip.
async fn store() -> Option<Arc<CouchStore>> {
    if std::env::var("COUCHDB_URL").is_err() {
        eprintln!("skipping: COUCHDB_URL is not set");
        return None;
    }

    let client = CouchClient::new(CouchConfig::from_env()).ok()?;
    match CouchStore::connect(client).await {
        Ok(store) => Some(Arc::new(store)),
        Err(err) => {
            eprintln!("skipping: could not reach CouchDB ({err})");
            None
        }
    }
}

/// A collection name unique to this test run.
fn scratch(label: &str) -> String {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("it_{label}_{nonce}")
}

fn doc(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

macro_rules! skip_without_couch {
    ($store:ident) => {
        let Some($store) = store().await else { return };
    };
}

#[tokio::test]
async fn insert_find_update_remove_round_trip() {
    skip_without_couch!(store);
    let collection = scratch("crud");
    store.create_collection(&collection).await.unwrap();

    let created = store
        .insert(&collection, doc(json!({ "n": 1, "s": "alpha" })))
        .await
        .unwrap();

    // NeDB-shaped id and automatic timestamps.
    let id = created["_id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 16);
    assert!(created.contains_key("createdAt"));
    assert!(created.contains_key("updatedAt"));

    let found = store
        .find_one(&collection, &Query::parse(&json!({ "s": "alpha" })).unwrap())
        .await
        .unwrap()
        .expect("document must be found");
    assert_eq!(found["n"], json!(1));

    let outcome = store
        .update(
            &collection,
            &Query::parse(&json!({ "_id": &id })).unwrap(),
            &json!({ "$set": { "n": 42 } }),
            UpdateOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(outcome.num_replaced, 1);

    let updated = store.get(&collection, &id).await.unwrap().unwrap();
    assert_eq!(updated["n"], json!(42));

    let removed = store
        .remove(&collection, &Query::parse(&json!({ "_id": &id })).unwrap(), false)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(store.get(&collection, &id).await.unwrap().is_none());

    store.drop_collection(&collection).await.unwrap();
}

/// The property the whole Mango design rests on: whatever the exact matcher
/// accepts, a query through CouchDB must also return.
#[tokio::test]
async fn queries_agree_with_the_exact_matcher() {
    skip_without_couch!(store);
    let collection = scratch("agree");
    store.create_collection(&collection).await.unwrap();

    let documents = vec![
        json!({ "n": 1, "s": "alpha", "tags": ["a", "b"] }),
        json!({ "n": 5, "s": "beta", "nested": { "a": { "b": 1 } } }),
        json!({ "n": 10, "s": "Gamma" }),
        json!({ "n": null }),
        json!({ "s": "no-n" }),
        json!({ "arr": [1, 2, 3] }),
        json!({ "items": [{ "name": "x", "v": 9 }] }),
    ];

    let mut stored = Vec::new();
    for document in &documents {
        stored.push(store.insert(&collection, doc(document.clone())).await.unwrap());
    }

    let queries = vec![
        json!({}),
        json!({ "n": 5 }),
        json!({ "n": { "$gt": 1 } }),
        json!({ "n": { "$ne": 5 } }),
        json!({ "n": null }),
        json!({ "n": { "$exists": false } }),
        json!({ "tags": "a" }),
        json!({ "arr": { "$size": 3 } }),
        json!({ "nested.a.b": 1 }),
        json!({ "items": { "$elemMatch": { "v": { "$gt": 5 } } }}),
        json!({ "$or": [{ "n": 1 }, { "s": "Gamma" }] }),
        json!({ "s": { "$in": ["alpha", "beta"] } }),
    ];

    for raw in queries {
        let query = Query::parse(&raw).unwrap();

        let mut through_couch: Vec<String> = store
            .find(&collection, &query, &FindOptions::default())
            .await
            .unwrap()
            .docs
            .iter()
            .map(|d| d["_id"].as_str().unwrap().to_string())
            .collect();
        through_couch.sort();

        let mut in_memory: Vec<String> = stored
            .iter()
            .filter(|d| server_rs::query::matcher::matches_map(d, &query))
            .map(|d| d["_id"].as_str().unwrap().to_string())
            .collect();
        in_memory.sort();

        assert_eq!(
            through_couch, in_memory,
            "query {raw} disagrees between CouchDB and the exact matcher"
        );
    }

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn sorting_and_paging_work_without_a_declared_index() {
    skip_without_couch!(store);
    let collection = scratch("sort");
    store.create_collection(&collection).await.unwrap();

    for n in [3, 1, 4, 1, 5, 9, 2, 6] {
        store.insert(&collection, doc(json!({ "n": n }))).await.unwrap();
    }

    let sort = server_rs::query::SortSpec::parse(&json!({ "n": 1 })).unwrap();
    let page = store
        .find(
            &collection,
            &Query::All,
            &FindOptions {
                sort: Some(sort),
                limit: Some(3),
                skip: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let values: Vec<i64> = page.docs.iter().map(|d| d["n"].as_i64().unwrap()).collect();
    assert_eq!(values, vec![2, 3, 4], "sorted ascending, skipping the two 1s");

    store.drop_collection(&collection).await.unwrap();
}

/// Regression: CouchDB's `_find` defaults `limit` to 25 when the field is
/// omitted, so an unbounded list silently returned only the first 25
/// documents. NeDB returned everything, and the admin UI's document table
/// relies on that.
#[tokio::test]
async fn an_unbounded_list_returns_more_than_one_couchdb_page() {
    skip_without_couch!(store);
    let collection = scratch("unbounded");
    store.create_collection(&collection).await.unwrap();

    // Comfortably past both CouchDB's 25 default and our own page size.
    let total = 1_050;
    for n in 0..total {
        store.insert(&collection, doc(json!({ "n": n }))).await.unwrap();
    }

    // Unbounded, sorted -- the exact shape the admin UI requests.
    let sort = server_rs::query::SortSpec::parse(&json!({ "createdAt": -1 })).unwrap();
    let page = store
        .find(
            &collection,
            &Query::All,
            &FindOptions { sort: Some(sort), ..Default::default() },
        )
        .await
        .unwrap();
    assert_eq!(page.docs.len(), total, "unbounded list must return everything");

    // Unbounded and unsorted.
    let page = store
        .find(&collection, &Query::All, &FindOptions::default())
        .await
        .unwrap();
    assert_eq!(page.docs.len(), total);

    // An explicit limit is still honoured exactly.
    let page = store
        .find(
            &collection,
            &Query::All,
            &FindOptions { limit: Some(30), ..Default::default() },
        )
        .await
        .unwrap();
    assert_eq!(page.docs.len(), 30);

    // ...including one larger than a page.
    let page = store
        .find(
            &collection,
            &Query::All,
            &FindOptions { limit: Some(1_020), ..Default::default() },
        )
        .await
        .unwrap();
    assert_eq!(page.docs.len(), 1_020);

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn count_is_exact_with_and_without_a_filter() {
    skip_without_couch!(store);
    let collection = scratch("count");
    store.create_collection(&collection).await.unwrap();

    for n in 0..7 {
        store.insert(&collection, doc(json!({ "n": n }))).await.unwrap();
    }

    // The unfiltered count comes from database metadata and must not include
    // the design documents backing the default indexes.
    assert_eq!(store.count(&collection, &Query::All).await.unwrap(), 7);

    let filtered = Query::parse(&json!({ "n": { "$gte": 4 } })).unwrap();
    assert_eq!(store.count(&collection, &filtered).await.unwrap(), 3);

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn update_operators_are_applied_read_modify_write() {
    skip_without_couch!(store);
    let collection = scratch("modifiers");
    store.create_collection(&collection).await.unwrap();

    let created = store
        .insert(&collection, doc(json!({ "xs": [1], "n": 1 })))
        .await
        .unwrap();
    let id = created["_id"].as_str().unwrap().to_string();
    let query = Query::parse(&json!({ "_id": &id })).unwrap();

    store
        .update(&collection, &query, &json!({ "$push": { "xs": 2 } }), UpdateOptions::default())
        .await
        .unwrap();
    store
        .update(&collection, &query, &json!({ "$inc": { "n": 5 } }), UpdateOptions::default())
        .await
        .unwrap();

    let updated = store.get(&collection, &id).await.unwrap().unwrap();
    assert_eq!(updated["xs"], json!([1, 2]));
    assert_eq!(updated["n"].as_f64().unwrap(), 6.0);

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn concurrent_updates_both_land() {
    skip_without_couch!(store);
    let collection = scratch("conflict");
    store.create_collection(&collection).await.unwrap();

    let created = store
        .insert(&collection, doc(json!({ "xs": [] })))
        .await
        .unwrap();
    let id = created["_id"].as_str().unwrap().to_string();

    // Two writers pushing to the same document at once. CouchDB rejects the
    // loser with a 409; the store must retry against the winner's revision
    // rather than dropping the write.
    let mut handles = Vec::new();
    for value in 0..6 {
        let store = Arc::clone(&store);
        let collection = collection.clone();
        let id = id.clone();
        handles.push(tokio::spawn(async move {
            let query = Query::parse(&json!({ "_id": id })).unwrap();
            store
                .update(
                    &collection,
                    &query,
                    &json!({ "$push": { "xs": value } }),
                    UpdateOptions::default(),
                )
                .await
        }));
    }

    for handle in handles {
        handle.await.unwrap().expect("update must not fail");
    }

    let final_doc = store.get(&collection, &id).await.unwrap().unwrap();
    let pushed = final_doc["xs"].as_array().unwrap();
    assert_eq!(pushed.len(), 6, "every concurrent $push must survive: {pushed:?}");

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn unique_indexes_reject_duplicates() {
    skip_without_couch!(store);
    let collection = scratch("unique");
    store.create_collection(&collection).await.unwrap();

    store
        .ensure_index(&IndexSpec {
            collection: collection.clone(),
            field: "email".into(),
            unique: true,
        })
        .await
        .unwrap();

    store
        .insert(&collection, doc(json!({ "email": "a@b.c" })))
        .await
        .expect("first insert succeeds");

    let duplicate = store
        .insert(&collection, doc(json!({ "email": "a@b.c" })))
        .await;

    assert!(
        matches!(duplicate, Err(StoreError::UniqueViolation { .. })),
        "expected a unique violation, got {duplicate:?}"
    );

    // A different value is fine, and an absent field is exempt (NeDB's unique
    // indexes are sparse).
    store
        .insert(&collection, doc(json!({ "email": "d@e.f" })))
        .await
        .expect("distinct value succeeds");
    store
        .insert(&collection, doc(json!({ "other": 1 })))
        .await
        .expect("absent field is exempt");

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn deleting_a_document_frees_its_unique_value() {
    skip_without_couch!(store);
    let collection = scratch("unique_free");
    store.create_collection(&collection).await.unwrap();

    store
        .ensure_index(&IndexSpec {
            collection: collection.clone(),
            field: "email".into(),
            unique: true,
        })
        .await
        .unwrap();

    store.insert(&collection, doc(json!({ "email": "a@b.c" }))).await.unwrap();
    store
        .remove(
            &collection,
            &Query::parse(&json!({ "email": "a@b.c" })).unwrap(),
            false,
        )
        .await
        .unwrap();

    store
        .insert(&collection, doc(json!({ "email": "a@b.c" })))
        .await
        .expect("the value must be reusable after deletion");

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn changes_feed_reports_creates_updates_and_deletes() {
    skip_without_couch!(store);
    use futures_util::StreamExt;

    let collection = scratch("changes");
    store.create_collection(&collection).await.unwrap();
    let db = store.db_for(&collection);

    let stream = store.client().changes_stream(&db, "now").await.unwrap();
    tokio::pin!(stream);

    let writer = {
        let store = Arc::clone(&store);
        let collection = collection.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let created = store
                .insert(&collection, doc(json!({ "n": 1 })))
                .await
                .unwrap();
            let id = created["_id"].as_str().unwrap().to_string();
            let query = Query::parse(&json!({ "_id": &id })).unwrap();
            store
                .update(&collection, &query, &json!({ "$set": { "n": 2 } }), UpdateOptions::default())
                .await
                .unwrap();
            store.remove(&collection, &query, false).await.unwrap();
            id
        })
    };

    let mut seen_create = false;
    let mut seen_update = false;
    let mut seen_delete = false;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(event))) =
            tokio::time::timeout(std::time::Duration::from_secs(5), stream.next()).await
        else {
            break;
        };

        if event.id.starts_with("_design/") {
            continue;
        }

        if event.deleted {
            seen_delete = true;
        } else if let Some(document) = &event.doc {
            let rev = document.get("_rev").and_then(Value::as_str).unwrap_or("");
            if rev.starts_with("1-") {
                seen_create = true;
            } else {
                seen_update = true;
            }
        }

        if seen_create && seen_update && seen_delete {
            break;
        }
    }

    writer.await.unwrap();

    assert!(seen_create, "changes feed must report the create");
    assert!(seen_update, "changes feed must report the update");
    assert!(
        seen_delete,
        "changes feed must report the delete -- something the Bun server never emitted"
    );

    store.drop_collection(&collection).await.unwrap();
}

#[tokio::test]
async fn dropping_a_collection_removes_its_database() {
    skip_without_couch!(store);
    let collection = scratch("lifecycle");

    assert!(!store.collection_exists(&collection).await.unwrap());
    store.create_collection(&collection).await.unwrap();
    assert!(store.collection_exists(&collection).await.unwrap());

    // Creating twice is an error, as in the original.
    assert!(matches!(
        store.create_collection(&collection).await,
        Err(StoreError::CollectionExists(_))
    ));

    store.drop_collection(&collection).await.unwrap();
    assert!(!store.collection_exists(&collection).await.unwrap());
}

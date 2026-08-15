//! Administrator accounts.
//!
//! The Bun server kept these in an array inside the single config document
//! (`config.admins`), so `createAdmin` scanned the array for duplicates and
//! `$push`ed, and `deleteAdmin` `$pull`ed. Under CouchDB's MVCC that pattern
//! makes every admin change a whole-document rewrite competing for the same
//! `_rev`, and the duplicate check is a race.
//!
//! Here each admin is a document in `ezsys_admins` with `_id` derived from the
//! email, so CouchDB's own `_id` uniqueness enforces "one admin per email"
//! atomically. The externally visible behaviour of every `/api/auth/admin*`
//! route is unchanged, including the string return values.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::password;
use crate::store::couch::CouchStore;
use crate::store::{StoreError, StoreResult, names};

/// Admin documents are keyed by a normalised email so lookups are exact and
/// uniqueness is structural.
fn admin_id(email: &str) -> String {
    format!("admin:{}", email.trim().to_lowercase())
}

/// `checkAdminExists()` -- true when at least one admin is configured. Drives
/// the admin UI's first-run setup screen.
pub async fn any_exist(store: &Arc<CouchStore>) -> StoreResult<bool> {
    Ok(store.client().doc_count(names::SYS_ADMINS).await? > 0)
}

/// `getAdmins()` -- email and timestamps only; never the hash.
pub async fn list(store: &Arc<CouchStore>) -> StoreResult<Vec<Value>> {
    // Admins live outside the addressable collection namespace, so this goes
    // to the client directly rather than through `Store::find`.
    let request = crate::store::couch::FindRequest {
        selector: json!({}),
        limit: Some(1000),
        ..Default::default()
    };
    let response = store.client().find(names::SYS_ADMINS, &request).await?;

    Ok(response
        .docs
        .into_iter()
        .map(|doc| {
            json!({
                "email": doc.get("email").cloned().unwrap_or(Value::Null),
                "createdAt": doc.get("createdAt").cloned().unwrap_or(Value::Null),
                "updatedAt": doc.get("updatedAt").cloned().unwrap_or(Value::Null),
            })
        })
        .collect())
}

/// `createAdmin(email, password)`.
///
/// Returns the original's exact strings: `"Admin already exists"` when the
/// email is taken, `"Admin created"` otherwise. `routers/auth.ts` treats both
/// as success and issues a token either way -- preserved, because the admin UI
/// depends on receiving a token from the first-run form.
pub async fn create(
    store: &Arc<CouchStore>,
    email: &str,
    plaintext: &str,
) -> StoreResult<&'static str> {
    let id = admin_id(email);

    if store.client().get_doc(names::SYS_ADMINS, &id).await?.is_some() {
        return Ok("Admin already exists");
    }

    let hashed = password::hash(plaintext)
        .map_err(|err| StoreError::Other(err.to_string()))?;

    let now = crate::config::now_iso();
    let mut doc = Map::new();
    doc.insert("email".into(), json!(email));
    doc.insert("password".into(), json!(hashed));
    doc.insert("createdAt".into(), json!(now));
    doc.insert("updatedAt".into(), json!(now));

    match store.client().put_doc(names::SYS_ADMINS, &id, &doc).await {
        Ok(_) => Ok("Admin created"),
        // Lost a race with a concurrent creation; the outcome is the same as
        // finding it already present.
        Err(StoreError::Conflict { .. }) => Ok("Admin already exists"),
        Err(err) => Err(err),
    }
}

/// `deleteAdmin(email)`.
pub async fn delete(store: &Arc<CouchStore>, email: &str) -> StoreResult<&'static str> {
    let id = admin_id(email);

    let Some(doc) = store.client().get_doc(names::SYS_ADMINS, &id).await? else {
        return Ok("Admin does not exist");
    };
    let Some(rev) = doc.get("_rev").and_then(Value::as_str) else {
        return Ok("Admin does not exist");
    };

    store.client().delete_doc(names::SYS_ADMINS, &id, rev).await?;
    Ok("Admin removed")
}

/// `checkLoginValid(email, password)`.
pub async fn check_login(
    store: &Arc<CouchStore>,
    email: &str,
    plaintext: &str,
) -> StoreResult<bool> {
    let Some(doc) = store.client().get_doc(names::SYS_ADMINS, &admin_id(email)).await? else {
        return Ok(false);
    };
    let Some(stored) = doc.get("password").and_then(Value::as_str) else {
        return Ok(false);
    };
    Ok(password::verify(plaintext, stored))
}

/// Used by the settings endpoint so the served config document still carries
/// an `admins` array in the shape the admin UI expects -- without hashes.
pub async fn redacted_list(store: &Arc<CouchStore>) -> Vec<Value> {
    list(store).await.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_normalise_email_case_and_whitespace() {
        assert_eq!(admin_id("A@B.C"), "admin:a@b.c");
        assert_eq!(admin_id("  a@b.c  "), "admin:a@b.c");
        assert_eq!(admin_id("a@b.c"), admin_id("A@B.C"));
    }

    #[test]
    fn distinct_emails_get_distinct_ids() {
        assert_ne!(admin_id("a@b.c"), admin_id("d@e.f"));
    }
}

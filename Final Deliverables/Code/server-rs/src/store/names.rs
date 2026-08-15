//! Collection name -> CouchDB database name mapping.
//!
//! The Bun server accepted any string as a collection name because it became a
//! filename (`./data/<name>.json`). CouchDB is stricter: a database name must
//! match `^[a-z][a-z0-9_$()+/-]*$`, and a leading underscore is reserved for
//! the server's own databases.
//!
//! Prefixing with `ez_` guarantees the leading-lowercase-letter rule, so only
//! the remainder needs sanitising. Names that survive sanitisation unchanged
//! map to a readable database name; lossy ones get a short stable hash
//! appended so two different collections can never collide on one database.
//!
//! The resulting name is also recorded on the collection's entry in the config
//! document, so lookups never depend on recomputing this function.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

pub const USER_PREFIX: &str = "ez_";
pub const SYSTEM_PREFIX: &str = "ezsys_";

/// System databases that are not addressable as collections through the record
/// API. Note that `users` and `logs` are deliberately *not* here: the Bun
/// server exposes both through `/api/record/*` (the admin UI reads logs that
/// way), so they stay ordinary collections.
pub const SYS_CONFIG: &str = "ezsys_config";
pub const SYS_ADMINS: &str = "ezsys_admins";
pub const SYS_RULES: &str = "ezsys_rules";
pub const SYS_INDICES: &str = "ezsys_indices";
pub const SYS_FUNCTIONS: &str = "ezsys_functions";
pub const SYS_FILES: &str = "ezsys_files";
/// Reservation database backing unique-index enforcement.
pub const SYS_UNIQUE: &str = "ezsys_unique";

/// Collections the Bun server hides from `GET /api/collections`
/// (`routers/collection-crud.ts`). Reproduced exactly, including the fact that
/// `users` is *not* filtered out.
pub const HIDDEN_COLLECTIONS: [&str; 5] = ["config", "logs", "functions", "rules", "user_rules"];

/// Characters CouchDB permits after the first. We deliberately use a narrower
/// set than CouchDB allows (no `$()+/-` beyond `_` and `-`) to keep database
/// names legible and shell-safe.
fn is_safe(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
}

fn short_hash(input: &str) -> String {
    let mut hasher = DefaultHasher::new();
    input.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

/// Reject names that would be confusing or ambiguous regardless of encoding.
pub fn validate_collection_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("collection name must not be empty".into());
    }
    if name.len() > 200 {
        return Err("collection name must be 200 characters or fewer".into());
    }
    if name.starts_with('_') {
        return Err("collection name must not start with an underscore".into());
    }
    if name.contains('\0') || name.chars().any(|c| c.is_control()) {
        return Err("collection name must not contain control characters".into());
    }
    // Guard against a user collection colliding with the system namespace.
    if name.to_ascii_lowercase().starts_with("ezsys") {
        return Err("collection name must not start with `ezsys`".into());
    }
    Ok(())
}

/// Deterministic database name for a collection.
pub fn db_name_for(collection: &str) -> String {
    let sanitised: String = collection
        .chars()
        .map(|c| {
            let lowered = c.to_ascii_lowercase();
            if is_safe(lowered) { lowered } else { '_' }
        })
        .collect();

    // Lossy if case was folded or a character was replaced.
    let lossy = sanitised != collection;

    if lossy {
        format!("{USER_PREFIX}{sanitised}_{}", short_hash(collection))
    } else {
        format!("{USER_PREFIX}{sanitised}")
    }
}

/// Reservation document id for a unique-index value.
pub fn unique_key(collection: &str, field: &str, value: &serde_json::Value) -> String {
    // Serialise the value rather than using Display so `1` and `"1"` do not
    // collide, matching NeDB's type-sensitive index behaviour.
    let rendered = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    format!("{collection}\u{1}{field}\u{1}{rendered}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_stay_readable() {
        assert_eq!(db_name_for("users"), "ez_users");
        assert_eq!(db_name_for("blog_posts"), "ez_blog_posts");
        assert_eq!(db_name_for("a-b-c"), "ez_a-b-c");
    }

    #[test]
    fn lossy_names_get_a_stable_suffix() {
        let a = db_name_for("MyCollection");
        let b = db_name_for("MyCollection");
        assert_eq!(a, b, "must be deterministic");
        assert!(a.starts_with("ez_mycollection_"));
    }

    #[test]
    fn case_variants_do_not_collide() {
        // `MyColl` and `mycoll` both sanitise to `mycoll`; the hash suffix on
        // the lossy one keeps them apart.
        assert_ne!(db_name_for("MyColl"), db_name_for("mycoll"));
    }

    #[test]
    fn different_lossy_names_do_not_collide() {
        assert_ne!(db_name_for("a b"), db_name_for("a-b"));
        assert_ne!(db_name_for("a.b"), db_name_for("a/b"));
    }

    #[test]
    fn every_generated_name_is_valid_for_couchdb() {
        for name in ["users", "MyColl", "a b", "Ünïcødé", "123", "_x", "A.B/C"] {
            let db = db_name_for(name);
            let mut chars = db.chars();
            assert!(chars.next().unwrap().is_ascii_lowercase(), "{db}");
            assert!(chars.all(is_safe), "{db}");
        }
    }

    #[test]
    fn rejects_reserved_and_malformed_names() {
        assert!(validate_collection_name("").is_err());
        assert!(validate_collection_name("_design").is_err());
        assert!(validate_collection_name("ezsys_config").is_err());
        assert!(validate_collection_name("ok_name").is_ok());
    }

    #[test]
    fn unique_keys_are_type_sensitive() {
        let a = unique_key("users", "email", &serde_json::json!("1"));
        let b = unique_key("users", "email", &serde_json::json!(1));
        assert_ne!(a, b);
    }
}

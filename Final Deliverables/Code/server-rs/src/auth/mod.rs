//! Authentication: the signing key, the request-scoped identity, and admins.

pub mod admins;
pub mod jwt;
pub mod oauth;
pub mod password;

use serde_json::{Map, Value};

/// What `parseAuthHeader` set on the Hono context: `"Guest"` for no or
/// unusable credentials, `"User"` for a valid token. Admin was distinguished
/// separately by `c.get('user')?.role === 'admin'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authorization {
    Guest,
    User,
    Admin,
}

/// The identity attached to a request. Produced by the auth middleware and
/// consumed by the permission extractor.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub authorization: Authorization,
    pub claims: Map<String, Value>,
}

impl AuthContext {
    pub fn guest() -> Self {
        Self { authorization: Authorization::Guest, claims: Map::new() }
    }

    pub fn is_admin(&self) -> bool {
        self.authorization == Authorization::Admin
    }

    pub fn email(&self) -> Option<&str> {
        self.claims.get("email").and_then(Value::as_str)
    }

    pub fn user_id(&self) -> Option<&str> {
        self.claims.get("_id").and_then(Value::as_str)
    }

    /// The metadata the rules engine evaluates against.
    pub fn user_metadata(&self) -> Value {
        self.claims
            .get("user_metadata")
            .cloned()
            .unwrap_or(Value::Object(Map::new()))
    }
}

/// Resolves the JWT signing key.
///
/// `LoadConfig()` generated a random key on first boot and wrote it to `.env`
/// with `Bun.write`, which truncates the file. Here the key is appended if the
/// file already has other content, so an existing `.env` is not destroyed.
pub fn user_auth_key() -> String {
    if let Ok(key) = std::env::var("USER_AUTH_KEY")
        && !key.is_empty()
    {
        return key;
    }

    let generated = generate_key();
    if let Err(err) = persist_key(&generated) {
        tracing::warn!(%err, "could not persist USER_AUTH_KEY to .env; \
                              tokens will not survive a restart");
    }
    unsafe {
        // Safe in practice: called once during single-threaded startup, before
        // any request handler exists.
        std::env::set_var("USER_AUTH_KEY", &generated);
    }
    generated
}

fn generate_key() -> String {
    use rand::prelude::*;
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    // The original concatenated two `Math.random().toString(36)` slices, which
    // is around 26 characters of very weak randomness. This is 48 characters
    // from the OS CSPRNG.
    (0..48)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

fn persist_key(key: &str) -> std::io::Result<()> {
    use std::io::Write;
    let line = format!("USER_AUTH_KEY={key}\n");

    let existing = std::fs::read_to_string(".env").unwrap_or_default();
    if existing.lines().any(|l| l.starts_with("USER_AUTH_KEY=")) {
        return Ok(());
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(".env")?;
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guest_has_no_identity() {
        let context = AuthContext::guest();
        assert!(!context.is_admin());
        assert!(context.email().is_none());
        assert_eq!(context.user_metadata(), json!({}));
    }

    #[test]
    fn admin_claims_are_recognised() {
        let context = AuthContext {
            authorization: Authorization::Admin,
            claims: json!({ "email": "a@b.c", "role": "admin" })
                .as_object()
                .unwrap()
                .clone(),
        };
        assert!(context.is_admin());
        assert_eq!(context.email(), Some("a@b.c"));
    }

    #[test]
    fn user_metadata_defaults_to_an_empty_object() {
        let context = AuthContext {
            authorization: Authorization::User,
            claims: json!({ "email": "a@b.c" }).as_object().unwrap().clone(),
        };
        assert_eq!(context.user_metadata(), json!({}));
    }

    #[test]
    fn generated_keys_are_long_and_distinct() {
        let a = generate_key();
        let b = generate_key();
        assert_eq!(a.len(), 48);
        assert_ne!(a, b);
    }
}

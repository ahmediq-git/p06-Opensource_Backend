//! JWT issuing and verification.
//!
//! `utils/auth/sign.ts` was `jwt.sign(payload, key)` with no options, which
//! means HS256 and **no expiry** -- a token issued once was valid forever, and
//! for a user it carried that user's entire record in the payload.
//!
//! This implementation keeps HS256 and the same signing key, so tokens already
//! held by clients continue to verify. Two things change:
//!
//! * New tokens carry `iat` and `exp`. Legacy tokens without `exp` are still
//!   accepted, so nobody is logged out by the migration; tokens that do carry
//!   an `exp` are enforced.
//! * User tokens carry an identifier and the metadata the rules engine needs,
//!   not the whole record.

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde_json::{Map, Value, json};

/// Default token lifetime, overridable with `EZBASE_TOKEN_TTL_SECS`.
const DEFAULT_TTL_SECS: i64 = 60 * 60 * 24 * 7;

#[derive(Debug, thiserror::Error)]
pub enum JwtError {
    #[error("failed to sign token: {0}")]
    Sign(String),
    #[error("invalid token: {0}")]
    Invalid(String),
}

fn ttl_secs() -> i64 {
    std::env::var("EZBASE_TOKEN_TTL_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_TTL_SECS)
}

/// Signs a payload, adding `iat`/`exp` if the caller did not supply them.
pub fn sign(payload: &Value, secret: &str) -> Result<String, JwtError> {
    let mut claims: Map<String, Value> = payload
        .as_object()
        .cloned()
        .unwrap_or_default();

    let now = chrono::Utc::now().timestamp();
    claims.entry("iat".to_string()).or_insert(json!(now));
    claims.entry("exp".to_string()).or_insert(json!(now + ttl_secs()));

    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &Value::Object(claims),
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|err| JwtError::Sign(err.to_string()))
}

/// Verifies a token and returns its claims.
pub fn verify(token: &str, secret: &str) -> Result<Map<String, Value>, JwtError> {
    let mut validation = Validation::new(Algorithm::HS256);
    // Tokens minted by the Bun server have no `exp`; requiring one would log
    // every existing session out at cutover. Tokens that *do* carry `exp` are
    // still checked, because `validate_exp` stays on.
    validation.required_spec_claims.clear();
    validation.validate_exp = true;
    validation.validate_aud = false;

    jsonwebtoken::decode::<Value>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map(|data| data.claims.as_object().cloned().unwrap_or_default())
    .map_err(|err| JwtError::Invalid(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let token = sign(&json!({ "email": "a@b.c", "role": "admin" }), "secret").unwrap();
        let claims = verify(&token, "secret").unwrap();
        assert_eq!(claims["email"], json!("a@b.c"));
        assert_eq!(claims["role"], json!("admin"));
    }

    #[test]
    fn new_tokens_carry_iat_and_exp() {
        let token = sign(&json!({ "email": "a@b.c" }), "secret").unwrap();
        let claims = verify(&token, "secret").unwrap();
        assert!(claims.contains_key("iat"));
        assert!(claims.contains_key("exp"));
    }

    #[test]
    fn rejects_a_wrong_signature() {
        let token = sign(&json!({ "email": "a@b.c" }), "secret").unwrap();
        assert!(verify(&token, "different-secret").is_err());
    }

    #[test]
    fn accepts_a_legacy_token_with_no_expiry() {
        // Exactly what `jwt.sign(payload, key)` produced in the Bun server.
        let legacy = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &json!({ "email": "a@b.c", "role": "admin", "authenticated": true }),
            &EncodingKey::from_secret(b"secret"),
        )
        .unwrap();

        let claims = verify(&legacy, "secret").expect("legacy tokens must keep working");
        assert_eq!(claims["email"], json!("a@b.c"));
        assert!(!claims.contains_key("exp"));
    }

    #[test]
    fn rejects_an_expired_token() {
        // Comfortably beyond jsonwebtoken's default 60-second clock leeway.
        let past = chrono::Utc::now().timestamp() - 3600;
        let expired = sign(&json!({ "email": "a@b.c", "exp": past }), "secret").unwrap();
        assert!(verify(&expired, "secret").is_err());
    }

    #[test]
    fn caller_supplied_expiry_is_respected() {
        let future = chrono::Utc::now().timestamp() + 3600;
        let token = sign(&json!({ "email": "a@b.c", "exp": future }), "secret").unwrap();
        let claims = verify(&token, "secret").unwrap();
        assert_eq!(claims["exp"], json!(future));
    }
}

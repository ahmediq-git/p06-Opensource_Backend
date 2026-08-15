//! Google OAuth, replacing `google-auth-library`.
//!
//! The original built an `OAuth2Client` per request from the stored client id
//! and secret, generated a consent URL, and exchanged the callback code for an
//! `id_token` whose payload it then **base64-decoded without verifying the
//! signature** (`routers/auth.ts`: `JSON.parse(Buffer.from(token.split(".")[1],
//! "base64").toString())`).
//!
//! That is the one place where reproducing the original faithfully would mean
//! reproducing an authentication bypass: anyone who can reach the callback can
//! present a self-made unsigned JWT and be issued a session for any email. The
//! token is verified against Google's published keys here before its claims
//! are trusted. The route, its query parameters and its redirect behaviour are
//! otherwise unchanged.

use serde::Deserialize;
use serde_json::Value;

const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const CERTS_ENDPOINT: &str = "https://www.googleapis.com/oauth2/v3/certs";
const ISSUERS: [&str; 2] = ["accounts.google.com", "https://accounts.google.com"];

const SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/userinfo.email",
];

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("oauth is not configured")]
    NotConfigured,
    #[error("token exchange failed: {0}")]
    Exchange(String),
    #[error("google returned no id_token")]
    MissingIdToken,
    #[error("id_token verification failed: {0}")]
    Verification(String),
}

#[derive(Debug, Clone)]
pub struct GoogleConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
}

impl GoogleConfig {
    pub fn from_settings(oauth: &Value, application_url: &str) -> Result<Self, OAuthError> {
        let client_id = oauth
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let client_secret = oauth
            .get("client_secret")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        if client_id.is_empty() || client_secret.is_empty() {
            return Err(OAuthError::NotConfigured);
        }

        Ok(Self {
            client_id,
            client_secret,
            // Matches the original's `application.url + "/api/auth/oauth_redirect"`.
            redirect_uri: format!(
                "{}/api/auth/oauth_redirect",
                application_url.trim_end_matches('/')
            ),
        })
    }
}

/// The consent URL returned by `GET /api/auth/google_oauth`.
pub fn authorize_url(config: &GoogleConfig) -> String {
    let scope = SCOPES.join(" ");
    format!(
        "{AUTH_ENDPOINT}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline",
        urlencoding::encode(&config.client_id),
        urlencoding::encode(&config.redirect_uri),
        urlencoding::encode(&scope),
    )
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    id_token: Option<String>,
}

/// Verified claims from a Google `id_token`.
#[derive(Debug, Clone, Deserialize)]
pub struct GoogleIdentity {
    pub email: String,
    #[serde(default)]
    pub given_name: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
}

/// Exchanges an authorization code and returns the *verified* identity.
pub async fn exchange_code(
    http: &reqwest::Client,
    config: &GoogleConfig,
    code: &str,
) -> Result<GoogleIdentity, OAuthError> {
    let response = http
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("code", code),
            ("client_id", &config.client_id),
            ("client_secret", &config.client_secret),
            ("redirect_uri", &config.redirect_uri),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await
        .map_err(|err| OAuthError::Exchange(err.to_string()))?;

    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(OAuthError::Exchange(body));
    }

    let tokens: TokenResponse = response
        .json()
        .await
        .map_err(|err| OAuthError::Exchange(err.to_string()))?;

    let id_token = tokens.id_token.ok_or(OAuthError::MissingIdToken)?;
    verify_id_token(http, config, &id_token).await
}

/// Validates signature, issuer, audience and expiry against Google's JWKS.
async fn verify_id_token(
    http: &reqwest::Client,
    config: &GoogleConfig,
    id_token: &str,
) -> Result<GoogleIdentity, OAuthError> {
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};

    let header = decode_header(id_token)
        .map_err(|err| OAuthError::Verification(err.to_string()))?;
    let kid = header
        .kid
        .ok_or_else(|| OAuthError::Verification("id_token has no key id".into()))?;

    let jwks: Value = http
        .get(CERTS_ENDPOINT)
        .send()
        .await
        .map_err(|err| OAuthError::Verification(err.to_string()))?
        .json()
        .await
        .map_err(|err| OAuthError::Verification(err.to_string()))?;

    let key = jwks
        .get("keys")
        .and_then(Value::as_array)
        .and_then(|keys| {
            keys.iter()
                .find(|key| key.get("kid").and_then(Value::as_str) == Some(kid.as_str()))
        })
        .ok_or_else(|| OAuthError::Verification("no matching signing key".into()))?;

    let (Some(n), Some(e)) = (
        key.get("n").and_then(Value::as_str),
        key.get("e").and_then(Value::as_str),
    ) else {
        return Err(OAuthError::Verification("malformed signing key".into()));
    };

    let decoding_key = DecodingKey::from_rsa_components(n, e)
        .map_err(|err| OAuthError::Verification(err.to_string()))?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(std::slice::from_ref(&config.client_id));
    validation.set_issuer(&ISSUERS);

    let data = decode::<GoogleIdentity>(id_token, &decoding_key, &validation)
        .map_err(|err| OAuthError::Verification(err.to_string()))?;

    if data.claims.email_verified == Some(false) {
        return Err(OAuthError::Verification("email is not verified".into()));
    }

    Ok(data.claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn configuration_requires_both_halves() {
        let url = "http://localhost:3690";
        assert!(GoogleConfig::from_settings(&json!({ "client_id": "", "client_secret": "" }), url).is_err());
        assert!(GoogleConfig::from_settings(&json!({ "client_id": "id", "client_secret": "" }), url).is_err());
        assert!(GoogleConfig::from_settings(&json!({ "client_id": "id", "client_secret": "s" }), url).is_ok());
    }

    #[test]
    fn redirect_uri_matches_the_original_construction() {
        let config = GoogleConfig::from_settings(
            &json!({ "client_id": "id", "client_secret": "s" }),
            "http://localhost:3690/",
        )
        .unwrap();
        assert_eq!(config.redirect_uri, "http://localhost:3690/api/auth/oauth_redirect");
    }

    #[test]
    fn authorize_url_requests_both_scopes() {
        let config = GoogleConfig {
            client_id: "id".into(),
            client_secret: "s".into(),
            redirect_uri: "http://localhost:3690/api/auth/oauth_redirect".into(),
        };
        let url = authorize_url(&config);
        assert!(url.starts_with(AUTH_ENDPOINT));
        assert!(url.contains("userinfo.profile"));
        assert!(url.contains("userinfo.email"));
        assert!(url.contains("response_type=code"));
    }
}

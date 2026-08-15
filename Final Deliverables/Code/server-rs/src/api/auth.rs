//! `/api/auth/*` -- `routers/auth.ts`.

use axum::extract::{Query as UrlQuery, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::{AuthContext, admins, jwt, oauth, password};
use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::query::Query;
use crate::rules::construct_rules_memory_object;
use crate::state::AppState;
use crate::store::{Store, UpdateOptions};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin", get(admin_exists))
        .route("/admins", get(list_admins))
        .route("/admin/create", post(create_admin))
        .route("/admin/delete", delete(delete_admin))
        .route("/admin/login", post(admin_login))
        .route("/admin/logout", post(admin_logout))
        .route("/user/create", post(create_user))
        .route("/user/delete", post(delete_user))
        .route("/user/login", post(user_login))
        .route("/google_oauth", get(google_oauth))
        .route("/oauth_redirect", get(oauth_redirect))
        .route("/redirect_test", get(redirect_test))
        // Unimplemented in the original too; they returned plain text.
        .route("/user/reset-password", post(|| async { "Reset user password" }))
        .route("/user/forgot-password", post(|| async { "Forgot user password" }))
        .route("/user/verify", post(|| async { "Verify user" }))
        .route("/user/verify-email", post(|| async { "Verify user email" }))
}

#[derive(Deserialize)]
struct Credentials {
    email: Option<String>,
    password: Option<String>,
}

// ---------------------------------------------------------------------------
// admins
// ---------------------------------------------------------------------------

/// `GET /api/auth/admin` -- drives the admin UI's first-run screen, so it
/// stays reachable without credentials.
async fn admin_exists(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let exists = admins::any_exist(&state.store)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;
    ok(json!(exists))
}

async fn list_admins(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> ApiResult<ApiOk<Value>> {
    // Was reachable by anyone in the original.
    require_admin(&auth)?;
    let list = admins::list(&state.store)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;
    ok(Value::Array(list))
}

/// `POST /api/auth/admin/create`.
///
/// The original permission middleware contained an explicit carve-out --
/// `Authorization === 'Guest' && url.includes('/api/auth/admin')` -- which let
/// **any** unauthenticated caller create an administrator at any time, and
/// delete existing ones. That is a straightforward privilege escalation
/// against a running deployment.
///
/// The bootstrap case is the only one that legitimately needs it, so this
/// route is open exactly until the first admin exists and requires an admin
/// thereafter. The admin UI's first-run flow is unaffected.
async fn create_admin(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<Credentials>,
) -> ApiResult<ApiOk<Value>> {
    let (Some(email), Some(plaintext)) = (body.email, body.password) else {
        return Err(ApiError::unauthorized("Invalid email or password"));
    };
    if email.is_empty() || plaintext.is_empty() {
        return Err(ApiError::unauthorized("Invalid email or password"));
    }

    let bootstrapping = !admins::any_exist(&state.store)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    if !bootstrapping && !auth.is_admin() {
        return Err(ApiError::unauthorized("Unauthorized"));
    }

    admins::create(&state.store, &email, &plaintext)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let token = jwt::sign(
        &json!({ "email": email, "role": "admin", "authenticated": true }),
        &state.auth_key,
    )
    .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    ok(json!(token))
}

#[derive(Deserialize)]
struct EmailBody {
    email: Option<String>,
}

async fn delete_admin(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<EmailBody>,
) -> ApiResult<ApiOk<Value>> {
    require_admin(&auth)?;

    let email = body
        .email
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unauthorized("Invalid email"))?;

    // Refuse to remove the last administrator, which would lock everyone out
    // of the admin UI with no way back in short of editing the database.
    let remaining = admins::list(&state.store)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;
    if remaining.len() <= 1 {
        return Err(ApiError::unauthorized("Cannot delete the last admin"));
    }

    let outcome = admins::delete(&state.store, &email)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    if outcome == "Admin does not exist" {
        return Err(ApiError::unauthorized("Failed to delete admin"));
    }

    ok(json!(outcome))
}

async fn admin_login(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> ApiResult<ApiOk<Value>> {
    let (Some(email), Some(plaintext)) = (body.email, body.password) else {
        return Err(ApiError::unauthorized("Invalid email or password"));
    };

    let valid = admins::check_login(&state.store, &email, &plaintext)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    if !valid {
        // The original returned `{ error: null, data: false }` with HTTP 200
        // here; the admin UI branches on `data`.
        return ok(json!(false));
    }

    let token = jwt::sign(
        &json!({ "email": email, "role": "admin", "authenticated": true }),
        &state.auth_key,
    )
    .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    ok(json!(token))
}

/// Tokens are bearer credentials held by the client, so there is nothing to
/// invalidate server-side; the original cleared a cookie it never set.
async fn admin_logout() -> ApiResult<ApiOk<Value>> {
    ok(json!("Admin logged out"))
}

fn require_admin(auth: &AuthContext) -> Result<(), ApiError> {
    if auth.is_admin() {
        Ok(())
    } else {
        Err(ApiError::unauthorized("Unauthorized"))
    }
}

// ---------------------------------------------------------------------------
// users
// ---------------------------------------------------------------------------

async fn create_user(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> ApiResult<ApiOk<Value>> {
    let Some(details) = body.as_object().cloned() else {
        return Err(ApiError::unauthorized("Invalid email or password"));
    };

    let email = details
        .get("email")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unauthorized("Invalid email or password"))?
        .to_string();
    let plaintext = details
        .get("password")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unauthorized("Invalid email or password"))?
        .to_string();

    let existing = state
        .store
        .find_one(
            "users",
            &Query::parse(&json!({ "email": &email }))
                .map_err(|err| ApiError::unauthorized(err.to_string()))?,
        )
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    if existing.is_some() {
        return Err(ApiError::unauthorized("User already exists"));
    }

    let hashed =
        password::hash(&plaintext).map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let mut record = details.clone();
    record.insert("password".into(), json!(hashed));

    let stored = state
        .store
        .insert("users", record)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let user_metadata = stored.get("user_metadata").cloned().unwrap_or(json!({}));
    let public = public_user(&stored);

    // `user_rules` is still written so anything reading that collection sees
    // what it always did, but authorisation evaluates the rules live rather
    // than trusting this row. See `rules::cache`.
    let spec = state.rules.spec().await;
    let mut rule_row = Map::new();
    rule_row.insert("email".into(), json!(email));
    rule_row.insert(
        "permission".into(),
        Value::Object(construct_rules_memory_object(&user_metadata, &spec)),
    );
    if let Err(err) = state.store.insert("user_rules", rule_row).await {
        tracing::warn!(%err, "failed to write user_rules row");
    }

    let token = jwt::sign(&token_claims(&stored), &state.auth_key)
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    ok(json!({ "token": token, "user": public }))
}

#[derive(Deserialize)]
struct IdBody {
    id: Option<String>,
}

async fn delete_user(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<IdBody>,
) -> ApiResult<ApiOk<Value>> {
    let id = body
        .id
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unauthorized("Invalid id"))?;

    // Unauthenticated in the original: anyone could delete any user by id.
    // A user may remove themselves; anything else needs an admin.
    let self_service = auth.user_id() == Some(id.as_str());
    if !auth.is_admin() && !self_service {
        return Err(ApiError::unauthorized("Unauthorized"));
    }

    let query = Query::parse(&json!({ "_id": &id }))
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let user = state
        .store
        .find_one("users", &query)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let email = user
        .as_ref()
        .and_then(|user| user.get("email"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let removed = state
        .store
        .remove("users", &query, false)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    if removed == 0 {
        return Err(ApiError::unauthorized("Failed to delete user"));
    }

    if let Some(email) = email {
        let rules_query = Query::parse(&json!({ "email": email }))
            .map_err(|err| ApiError::unauthorized(err.to_string()))?;
        if let Err(err) = state.store.remove("user_rules", &rules_query, false).await {
            tracing::warn!(%err, "failed to remove user_rules row");
        }
    }

    ok(json!(removed))
}

async fn user_login(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> ApiResult<ApiOk<Value>> {
    let (Some(email), Some(plaintext)) = (body.email, body.password) else {
        // Returned with HTTP 200 in the original.
        return Err(ApiError::soft("Invalid email or password"));
    };

    let query = Query::parse(&json!({ "email": &email }))
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let user = state
        .store
        .find_one("users", &query)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let Some(user) = user else {
        return Err(ApiError::soft("User does not exist"));
    };

    let stored_hash = user.get("password").and_then(Value::as_str).unwrap_or("");
    if !password::verify(&plaintext, stored_hash) {
        return Err(ApiError::unauthorized("Invalid login"));
    }

    let token = jwt::sign(&token_claims(&user), &state.auth_key)
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    ok(json!({ "token": token, "user": public_user(&user) }))
}

/// The user object returned to clients: the stored record without its password
/// hash or CouchDB revision.
fn public_user(user: &Map<String, Value>) -> Value {
    let mut public = user.clone();
    public.remove("password");
    public.remove("_rev");
    Value::Object(public)
}

/// Claims carried in a user's token.
///
/// The original signed the entire user record, so every field of every user --
/// including anything an application had stored on them -- travelled in a
/// token that never expired. Only what the server needs is included here:
/// identity, and the metadata the rules engine evaluates.
fn token_claims(user: &Map<String, Value>) -> Value {
    json!({
        "_id": user.get("_id").cloned().unwrap_or(Value::Null),
        "email": user.get("email").cloned().unwrap_or(Value::Null),
        "user_metadata": user.get("user_metadata").cloned().unwrap_or(json!({})),
        "authenticated": true,
    })
}

// ---------------------------------------------------------------------------
// oauth
// ---------------------------------------------------------------------------

async fn google_oauth(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let settings = state
        .config
        .setting("oauth")
        .await
        .ok_or_else(|| ApiError::unauthorized("Failed to get setting"))?;
    let application_url = state.config.application_url().await;

    let config = oauth::GoogleConfig::from_settings(&settings, &application_url)
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    ok(json!(oauth::authorize_url(&config)))
}

#[derive(Deserialize)]
struct OAuthCallback {
    code: Option<String>,
}

async fn oauth_redirect(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<OAuthCallback>,
) -> Response {
    match oauth_redirect_inner(state, params).await {
        Ok(response) => response,
        Err(err) => err.into_response(),
    }
}

async fn oauth_redirect_inner(
    state: AppState,
    params: OAuthCallback,
) -> ApiResult<Response> {
    let code = params
        .code
        .ok_or_else(|| ApiError::unauthorized("Missing authorization code"))?;

    let settings = state
        .config
        .setting("oauth")
        .await
        .ok_or_else(|| ApiError::unauthorized("Failed to get setting"))?;
    let application_url = state.config.application_url().await;

    let config = oauth::GoogleConfig::from_settings(&settings, &application_url)
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    // Verified against Google's signing keys -- see `auth::oauth`. The
    // original decoded the id_token's payload without checking its signature.
    let identity = oauth::exchange_code(&state.http, &config, &code)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let query = Query::parse(&json!({ "email": &identity.email }))
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let existing = state
        .store
        .find_one("users", &query)
        .await
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;

    let user = match existing {
        Some(user) => user,
        None => {
            let mut record = Map::new();
            record.insert("email".into(), json!(identity.email));
            record.insert(
                "name".into(),
                json!(identity.given_name.or(identity.name).unwrap_or_default()),
            );
            record.insert("providers".into(), json!(["google"]));
            record.insert("user_metadata".into(), json!({}));
            state
                .store
                .insert("users", record)
                .await
                .map_err(|err| ApiError::unauthorized(err.to_string()))?
        }
    };

    let token = jwt::sign(&token_claims(&user), &state.auth_key)
        .map_err(|err| ApiError::unauthorized(err.to_string()))?;
    let user_id = user.get("_id").and_then(Value::as_str).unwrap_or_default();

    // The original hard-coded `http://localhost:5173`, the Vite dev server
    // port, which broke every deployment that was not a developer's laptop.
    // Configurable, defaulting to that value so existing setups behave the same.
    let target = std::env::var("EZBASE_OAUTH_SUCCESS_URL")
        .unwrap_or_else(|_| "http://localhost:5173".into());

    Ok(Redirect::permanent(&format!(
        "{}?jwt={}&user_id={}",
        target.trim_end_matches('/'),
        urlencoding::encode(&token),
        urlencoding::encode(user_id),
    ))
    .into_response())
}

async fn redirect_test() -> Redirect {
    let target = std::env::var("EZBASE_OAUTH_SUCCESS_URL")
        .unwrap_or_else(|_| "http://localhost:5173/".into());
    Redirect::permanent(&target)
}

/// Marker so `user_rules` upserts keep their shape if a row already exists.
#[allow(dead_code)]
fn upsert() -> UpdateOptions {
    UpdateOptions { upsert: true, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_user_hides_the_password_hash() {
        let user = json!({ "_id": "1", "email": "a@b.c", "password": "$argon2id$...", "_rev": "1-x" })
            .as_object()
            .unwrap()
            .clone();
        let public = public_user(&user);
        assert!(public.get("password").is_none());
        assert!(public.get("_rev").is_none());
        assert_eq!(public["email"], json!("a@b.c"));
    }

    #[test]
    fn token_claims_carry_only_what_the_server_needs() {
        let user = json!({
            "_id": "1",
            "email": "a@b.c",
            "password": "$argon2id$...",
            "user_metadata": { "role": "editor" },
            "ssn": "sensitive",
        })
        .as_object()
        .unwrap()
        .clone();

        let claims = token_claims(&user);
        assert_eq!(claims["_id"], json!("1"));
        assert_eq!(claims["user_metadata"]["role"], json!("editor"));
        assert!(claims.get("password").is_none());
        assert!(
            claims.get("ssn").is_none(),
            "arbitrary user fields must not travel in the token"
        );
    }

    #[test]
    fn token_claims_default_metadata_to_an_object() {
        let user = json!({ "_id": "1", "email": "a@b.c" }).as_object().unwrap().clone();
        assert_eq!(token_claims(&user)["user_metadata"], json!({}));
    }
}

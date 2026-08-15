//! Shared application state.

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::auth::AuthContext;
use crate::config::ConfigStore;
use crate::error::ApiError;
use crate::files::BlobStore;
use crate::realtime::RealtimeHub;
use crate::rules::cache::RulesCache;
use crate::rules::{Action, check_permission};
use crate::store::couch::CouchStore;

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub store: Arc<CouchStore>,
    pub config: Arc<ConfigStore>,
    pub rules: Arc<RulesCache>,
    pub realtime: Arc<RealtimeHub>,
    pub blob: Arc<dyn BlobStore>,
    pub auth_key: String,
    /// Outbound HTTP client, used for the OAuth token exchange.
    pub http: reqwest::Client,
}

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AppState {
    pub fn new(inner: Inner) -> Self {
        Self(Arc::new(inner))
    }

    /// The authorisation check, replacing `middleware/checkRequestPermissions.ts`.
    ///
    /// The original decided permissions by testing `c.req.url.includes(...)`
    /// against about five hard-coded substrings, which meant every route it
    /// did not enumerate was unprotected -- `/api/admin_ui/settings`,
    /// `/api/index/*`, `/api/functions/*`, `/api/schema`,
    /// `/api/record/sdk-update` and `/api/record/count` among them. It also
    /// duplicated its entire body inside its own `catch` block, so a failure
    /// in the happy path silently re-ran the guest logic.
    ///
    /// Here a caller names the collection and the action explicitly. A route
    /// that forgets to ask is a visible omission at the call site rather than
    /// a URL that happens not to match a substring.
    pub async fn authorize(
        &self,
        auth: &AuthContext,
        collection: &str,
        action: Action,
    ) -> Result<(), ApiError> {
        // Admins bypass the rules engine, as in the original.
        if auth.is_admin() {
            return Ok(());
        }

        // Guests are evaluated against the default rule object; users against
        // their metadata. Both come from the in-memory spec, so this costs no
        // round trip.
        let metadata = match auth.authorization {
            crate::auth::Authorization::User => auth.user_metadata(),
            _ => Value::Object(Map::new()),
        };

        let permissions = self.rules.permissions_for(&metadata).await;

        if check_permission(&permissions, collection, action) {
            return Ok(());
        }

        // The original's wording, preserved: the SDK surfaces this string.
        Err(ApiError::soft("Failed to get Records, Insufficient permissions"))
    }

    /// System collections that record CRUD must never touch, regardless of
    /// rules. The Bun server had no such guard -- a guest could `POST
    /// /api/record/create` into `config` and add themselves as an admin if the
    /// rules happened to allow it.
    pub fn is_protected_collection(collection: &str) -> bool {
        matches!(collection, "config" | "rules" | "indices")
    }
}

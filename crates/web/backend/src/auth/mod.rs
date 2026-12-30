pub mod local;

use crate::state::EventBus;
pub(crate) use local::LocalJwtVerifier;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Arc;

/// The identity a verified token resolves to. `username` is the internal key used
/// everywhere (players, FIX sessions, bus routing, idempotency `sender_id`);
/// `subject` is the stable identity from the token (the local adapter sets it equal
/// to `username`). `is_admin` is already resolved: handlers never re-derive it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub username: String,
    pub subject: String,
    pub is_admin: bool,
}

/// A token that could not be verified. The message is logged
/// ("Invalid JWT token: {e}") and never sent to the browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    Invalid(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Invalid(message) => write!(f, "{}", message),
        }
    }
}

/// The token-verification boundary. Async because an OIDC adapter must be able to
/// refresh its signing keys over the network; the local adapter is synchronous.
pub trait TokenVerifier: Send + Sync {
    fn verify(&self, token: &str) -> impl Future<Output = Result<Principal, AuthError>> + Send;
}

/// The verifier chosen at startup. An enum, not a generic parameter, so the Axum
/// state type carries no type parameter, and not `dyn` because `TokenVerifier`
/// uses return-position `impl Future`.
#[derive(Clone)]
pub enum Verifier {
    Local(Arc<LocalJwtVerifier>), // an Oidc(..) variant is added by the OIDC design
}

impl TokenVerifier for Verifier {
    fn verify(&self, token: &str) -> impl Future<Output = Result<Principal, AuthError>> + Send {
        match self {
            Verifier::Local(local) => local.verify(token),
        }
    }
}

/// Admin in local (password) mode: the token claim says so, or the username is
/// `admin` (case-insensitive). Used only by `LocalJwtVerifier`; an OIDC verifier
/// must not apply the username rule.
pub fn is_admin_user(username: &str, token_claims_admin: bool) -> bool {
    token_claims_admin || username.eq_ignore_ascii_case("admin")
}

/// Retrieve the admin password from the environment variable.
pub fn admin_password() -> Option<String> {
    std::env::var("MARKET_SIMULATOR_ADMIN_PWD")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Information about a single market, served to the login page.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketInfo {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub stocks: Vec<String>,
    #[serde(default)]
    pub public_url: Option<String>,
}

/// Markets advertised to the login page and gateway.
pub fn advertised_markets(markets: &[MarketInfo]) -> Vec<MarketInfo> {
    markets.to_vec()
}

/// Check if a user is an admin and publish an error message if they are not.
pub fn require_admin(bus: &EventBus, username: &str, is_admin: bool) -> bool {
    if is_admin {
        return true;
    }

    bus.publish(crate::dto::ws::WsEvent::FixMessage {
        label: "ADMIN ONLY".into(),
        body: "This action is reserved to the admin user.".into(),
        tag: "err".into(),
        recipient: Some(username.to_string()),
    });
    false
}

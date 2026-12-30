//! Local (password-mode) adapter of the `TokenVerifier` port: HS256 tokens minted by the
//! players service. Wraps `players::validate_token` unchanged.

use super::{AuthError, Principal, TokenVerifier, is_admin_user};
use std::future::Future;
use std::sync::Arc;

/// Verifies the HS256 tokens minted by the players service with `JWT_SECRET`,
/// by calling `players::validate_token` unchanged.
#[derive(Clone, Debug, Default)]
pub struct LocalJwtVerifier {
    // Nothing to hold: the secret is read from the environment on every call,
    // as `players::validate_token` does today.
    _private: (),
}

impl LocalJwtVerifier {
    pub fn new() -> Self {
        Self { _private: () }
    }

    /// The verifier as it is shared through `Services`.
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }
}

impl TokenVerifier for LocalJwtVerifier {
    fn verify(&self, token: &str) -> impl Future<Output = Result<Principal, AuthError>> + Send {
        let result = players::validate_token(token).map(|claims| Principal {
            subject: claims.username.clone(),
            username: claims.username.clone(),
            is_admin: is_admin_user(&claims.username, claims.is_admin),
        });
        std::future::ready(result.map_err(AuthError::Invalid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthError, Principal, TokenVerifier, Verifier, is_admin_user};

    #[tokio::test]
    async fn a_player_token_verifies_to_a_principal() {
        let token = players::generate_token("alice", false).unwrap();
        let principal = LocalJwtVerifier::new().verify(&token).await.unwrap();
        assert_eq!(
            principal,
            Principal {
                username: "alice".into(),
                subject: "alice".into(),
                is_admin: false,
            }
        );
    }

    #[tokio::test]
    async fn an_admin_claim_makes_the_principal_admin() {
        let token = players::generate_token("bob", true).unwrap();
        let principal = LocalJwtVerifier::new().verify(&token).await.unwrap();
        assert!(principal.is_admin);
        assert_eq!(principal.username, "bob");
    }

    #[tokio::test]
    async fn the_username_admin_is_admin_regardless_of_case() {
        let token = players::generate_token("Admin", false).unwrap();
        let principal = LocalJwtVerifier::new().verify(&token).await.unwrap();
        assert!(principal.is_admin);
        assert_eq!(principal.username, "Admin");
    }

    #[tokio::test]
    async fn a_tampered_token_is_invalid() {
        let token = players::generate_token("alice", false).unwrap();
        let mut tampered = token.clone();
        tampered.replace_range(10..12, "xx");
        assert!(tampered != token);
        assert!(matches!(
            LocalJwtVerifier::new().verify(&tampered).await,
            Err(AuthError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn an_empty_token_is_invalid() {
        assert!(matches!(
            LocalJwtVerifier::new().verify("").await,
            Err(AuthError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn a_malformed_token_is_invalid() {
        let err = LocalJwtVerifier::new()
            .verify("invalid.token.here")
            .await
            .unwrap_err();
        match err {
            AuthError::Invalid(msg) => assert!(msg.starts_with("token validation failed: ")),
        }
    }

    #[tokio::test]
    async fn the_verifier_enum_delegates_to_the_local_adapter() {
        let token = players::generate_token("alice", false).unwrap();
        let verifier = Verifier::Local(LocalJwtVerifier::shared());
        let principal = verifier.verify(&token).await.unwrap();
        assert_eq!(principal.username, "alice");
        let verifier2 = verifier.clone();
        assert!(verifier2.verify("nope").await.is_err());
    }

    #[test]
    fn is_admin_user_truth_table() {
        assert!(is_admin_user("admin", true));
        assert!(is_admin_user("ADMIN", true));
        assert!(is_admin_user("alice", true));
        assert!(is_admin_user("admin", false));
        assert!(is_admin_user("Admin", false));
        assert!(!is_admin_user("alice", false));
        assert!(!is_admin_user("administrator", false));
        assert!(!is_admin_user("", false));
    }

    #[test]
    fn auth_error_displays_its_message() {
        assert_eq!(
            AuthError::Invalid("boom".to_string()).to_string(),
            "boom"
        );
    }
}

//! REST wire types: the market's `/api/login` and `/api/trades` bodies and the
//! login gateway's request and reply shapes. Field order is the wire order (see
//! the note below).
//!
//! Every shape serialises byte-for-byte like the `serde_json::json!` literals it
//! replaces; the tests below pin that. No `deny_unknown_fields`: unknown fields
//! in a request are ignored, as `serde_json::Value` extraction ignored them.
//!
//! Wire order note: a `json!` body is a `serde_json::Value`, whose object keys
//! serialise in sorted order, so the bodies that used to be literals keep an
//! alphabetical field order here (`LoginResponse`, `GatewayErrorResponse`,
//! `MarketLoginRequest`). Shapes that were already structs keep their original
//! field order.

use serde::{Deserialize, Serialize};

use super::ws::TradeView;

/// `POST /api/login` success body. The admin variant carries
/// `username: "admin"` and `is_admin: true`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoginResponse {
    pub is_admin: bool,
    pub token: String,
    pub username: String,
}

impl LoginResponse {
    /// The body returned when the admin password matched.
    pub fn admin(token: String) -> Self {
        Self {
            is_admin: true,
            token,
            username: "admin".to_string(),
        }
    }
}

/// The `{ "error": "..." }` body of every failed request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

impl ErrorResponse {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
        }
    }
}

/// `GET /api/trades` body.
#[derive(Clone, Debug)]
pub struct TradesResponse {
    pub success: bool,
    pub trades: Vec<TradeView>,
}

impl Serialize for TradesResponse {
    /// Today's body was `json!({ "success": true, "trades": trades })`: a
    /// `serde_json::Value`, which sorts the keys of every object it holds, each
    /// trade included. Serialise through a `Value` so the bytes stay identical
    /// (a derived implementation would emit `TradeView` in field order).
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value = serde_json::json!({
            "success": self.success,
            "trades": self.trades,
        });
        value.serialize(serializer)
    }
}

impl TradesResponse {
    pub fn success(trades: Vec<TradeView>) -> Self {
        Self {
            success: true,
            trades,
        }
    }
}

/// A gateway failure with a machine-readable `code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct GatewayErrorResponse {
    pub code: &'static str,
    pub error: &'static str,
}

impl GatewayErrorResponse {
    /// No market has a login endpoint configured.
    pub const NO_MARKET_LOGIN_ENDPOINT: Self = Self {
        code: "NO_MARKET_LOGIN_ENDPOINT",
        error: "No market login endpoint is configured.",
    };
    /// The gateway could not build its HTTP client.
    pub const LOGIN_INIT_FAILED: Self = Self {
        code: "GATEWAY_LOGIN_INIT_FAILED",
        error: "Gateway login service initialization failed.",
    };
    /// Every market was unreachable or answered with a non-401 error.
    pub const MARKET_LOGIN_UNREACHABLE: Self = Self {
        code: "MARKET_LOGIN_UNREACHABLE",
        error: "Could not reach any market login endpoint.",
    };
}

/// The body the gateway posts to a market's `POST /api/login`.
#[derive(Clone, Debug, Serialize)]
pub struct MarketLoginRequest {
    pub password: String,
    pub username: String,
}

/// What the gateway reads out of a market's login reply. Unknown or
/// wrongly-typed fields fall back to their defaults, exactly as the inline
/// `Value` access did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketLoginReply {
    pub token: String,
    pub is_admin: bool,
}

impl MarketLoginReply {
    /// Read the reply from a JSON payload. The caller passes `{}` for a body
    /// that is not JSON; a missing or non-string `token` yields `""` and a
    /// missing or non-boolean `is_admin` yields `false`.
    pub fn from_payload(payload: &serde_json::Value) -> Self {
        let token = payload
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let is_admin = payload
            .get("is_admin")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Self { token, is_admin }
    }
}

/// `POST /api/login` on the gateway.
#[derive(Clone, Debug, Deserialize)]
pub struct GatewayLoginRequest {
    pub username: String,
    pub password: String,
}

/// One market the user may enter after a gateway login.
#[derive(Clone, Debug, Serialize)]
pub struct MarketCredentials {
    pub name: String,
    pub token: String,
    pub url: String,
    pub is_admin: bool,
}

/// Gateway login success body. `is_admin` is true if any market said so.
#[derive(Clone, Debug, Serialize)]
pub struct GatewayLoginResponse {
    pub username: String,
    pub is_admin: bool,
    pub markets: Vec<MarketCredentials>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bytes(value: &impl Serialize) -> String {
        String::from_utf8(serde_json::to_vec(value).unwrap()).unwrap()
    }

    /// Serialise as Axum's `Json` does and compare with the literal it replaces.
    fn assert_same_bytes(typed: &impl Serialize, literal: serde_json::Value) {
        assert_eq!(bytes(typed), bytes(&literal));
    }

    #[test]
    fn login_response_matches_the_player_literal() {
        let typed = LoginResponse {
            is_admin: false,
            token: "tok-1".into(),
            username: "alice".into(),
        };
        assert_same_bytes(
            &typed,
            json!({
                "token": "tok-1",
                "username": "alice",
                "is_admin": false
            }),
        );
        // Today's bytes: `Value` sorts the keys.
        assert_eq!(bytes(&typed), r#"{"is_admin":false,"token":"tok-1","username":"alice"}"#);
    }

    #[test]
    fn admin_login_response_has_username_admin_and_is_admin_true() {
        let typed = LoginResponse::admin("adm".into());
        assert_same_bytes(
            &typed,
            json!({
                "token": "adm",
                "username": "admin",
                "is_admin": true
            }),
        );
        assert_eq!(typed.username, "admin");
        assert!(typed.is_admin);
    }

    #[test]
    fn error_response_matches_the_error_literal() {
        // Owner-supplied text is escaped exactly as `json!` escaped it.
        let typed = ErrorResponse::new("Admin authentication failed: \"nope\" \\ \n");
        assert_same_bytes(&typed, json!({ "error": "Admin authentication failed: \"nope\" \\ \n" }));
        assert_eq!(bytes(&typed), r#"{"error":"Admin authentication failed: \"nope\" \\ \n"}"#);
    }

    #[test]
    fn trades_response_matches_the_trades_literal() {
        let trades = vec![
            TradeView {
                id: 1,
                symbol: "AAPL".into(),
                price: 100.5,
                quantity: 3.0,
                cl_ord_id: "C1".into(),
            },
            TradeView {
                id: 2,
                symbol: "MSFT".into(),
                price: 0.1,
                quantity: 1e-7,
                cl_ord_id: String::new(),
            },
        ];
        let typed = TradesResponse::success(trades.clone());
        assert_same_bytes(&typed, json!({ "success": true, "trades": trades }));
        // Today's bytes: every object's keys are sorted, each trade's too.
        assert_eq!(
            bytes(&typed),
            r#"{"success":true,"trades":[{"cl_ord_id":"C1","id":1,"price":100.5,"quantity":3.0,"symbol":"AAPL"},{"cl_ord_id":"","id":2,"price":0.1,"quantity":1e-7,"symbol":"MSFT"}]}"#
        );
    }

    #[test]
    fn empty_trades_response_is_an_empty_array() {
        let typed = TradesResponse::success(Vec::new());
        assert_eq!(bytes(&typed), r#"{"success":true,"trades":[]}"#);
    }

    #[test]
    fn gateway_error_responses_match_their_literals() {
        assert_same_bytes(
            &GatewayErrorResponse::NO_MARKET_LOGIN_ENDPOINT,
            json!({
                "error": "No market login endpoint is configured.",
                "code": "NO_MARKET_LOGIN_ENDPOINT"
            }),
        );
        assert_same_bytes(
            &GatewayErrorResponse::LOGIN_INIT_FAILED,
            json!({
                "error": "Gateway login service initialization failed.",
                "code": "GATEWAY_LOGIN_INIT_FAILED"
            }),
        );
        assert_same_bytes(
            &GatewayErrorResponse::MARKET_LOGIN_UNREACHABLE,
            json!({
                "error": "Could not reach any market login endpoint.",
                "code": "MARKET_LOGIN_UNREACHABLE"
            }),
        );
        assert_eq!(
            bytes(&GatewayErrorResponse::MARKET_LOGIN_UNREACHABLE),
            r#"{"code":"MARKET_LOGIN_UNREACHABLE","error":"Could not reach any market login endpoint."}"#
        );
    }

    #[test]
    fn market_login_request_matches_the_literal_the_gateway_posted() {
        let typed = MarketLoginRequest {
            password: "p w\"d".into(),
            username: "alice".into(),
        };
        assert_same_bytes(&typed, json!({ "username": "alice", "password": "p w\"d" }));
        assert_eq!(bytes(&typed), r#"{"password":"p w\"d","username":"alice"}"#);
    }

    #[test]
    fn market_login_reply_reads_token_and_is_admin() {
        let reply = MarketLoginReply::from_payload(&json!({
            "token": "tok",
            "username": "alice",
            "is_admin": true,
            "extra": 1
        }));
        assert_eq!(
            reply,
            MarketLoginReply {
                token: "tok".into(),
                is_admin: true
            }
        );
    }

    #[test]
    fn market_login_reply_falls_back_leniently() {
        let empty = MarketLoginReply::from_payload(&json!({}));
        assert_eq!(empty, MarketLoginReply { token: String::new(), is_admin: false });

        // A body that is JSON but not an object behaves like `{}`.
        assert_eq!(
            MarketLoginReply::from_payload(&json!("not an object")),
            empty
        );
        assert_eq!(MarketLoginReply::from_payload(&json!(null)), empty);

        let wrong_types = MarketLoginReply::from_payload(&json!({ "token": 42, "is_admin": "yes" }));
        assert_eq!(wrong_types, empty);

        let partial = MarketLoginReply::from_payload(&json!({ "token": "tok", "is_admin": 1 }));
        assert_eq!(
            partial,
            MarketLoginReply {
                token: "tok".into(),
                is_admin: false
            }
        );
    }

    #[test]
    fn gateway_login_request_ignores_unknown_fields() {
        let request: GatewayLoginRequest =
            serde_json::from_value(json!({ "username": "alice", "password": "pw", "extra": true }))
                .unwrap();
        assert_eq!(request.username, "alice");
        assert_eq!(request.password, "pw");
    }

    #[test]
    fn gateway_login_response_matches_the_struct_it_replaces() {
        let typed = GatewayLoginResponse {
            username: "alice".into(),
            is_admin: true,
            markets: vec![MarketCredentials {
                name: "NASDAQ".into(),
                token: "t".into(),
                url: "wss://h/nasdaq".into(),
                is_admin: false,
            }],
        };
        assert_eq!(
            bytes(&typed),
            r#"{"username":"alice","is_admin":true,"markets":[{"name":"NASDAQ","token":"t","url":"wss://h/nasdaq","is_admin":false}]}"#
        );
    }
}

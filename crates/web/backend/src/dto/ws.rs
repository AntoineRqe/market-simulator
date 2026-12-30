//! WebSocket wire types: events sent to the browser and commands received from it.
//! A leaf module: it imports only external crates and the shared `players` types.

use players::players::{HoldingSummary, PendingOrder};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Serializable L3 order entry sent to the browser.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L3OrderView {
    pub order_id: String,
    pub price: f64,
    pub quantity: f64,
    pub cl_ord_id: Option<String>,
}

/// Trade data for WebSocket transmission
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeView {
    pub id: u64,
    pub symbol: String,
    pub price: f64,
    pub quantity: f64,
    pub cl_ord_id: String,
}

/// Every event the FIX engine produces that the browser needs to know about.
/// This is a plain serializable type — no FIX internals leak into the web layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsEvent {
    /// A raw FIX message (exec report, market data, etc.)
    /// We send the human-readable form — SOH replaced by " | "
    FixMessage {
        label: String, // e.g. "EXEC_REPORT", "MARKET_DATA_SNAPSHOT"
        body: String,  // e.g. "8=FIX.4.2 | 9=123 | 35=8 | ..."
        tag: String,   // e.g. "exec_report", "market_data" — useful for CSS styling in the browser
        #[serde(skip_serializing_if = "Option::is_none")]
        recipient: Option<String>, // targeted browser username; None means broadcast to all
    },

    /// Connection status changed
    Status {
        connected: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        recipient: Option<String>,
    },

    /// Sent to the browser immediately after a WebSocket connection is
    /// established, and after every order / cancel to keep the UI in sync.
    PlayerState {
        username: String,
        tokens: f64,
        pending_orders: Vec<PendingOrderDto>,
        holdings: HashMap<String, HoldingDto>,
        order_owners: HashMap<String, String>,
        is_admin: bool,
        visitor_count: usize,
        total_visitor_count: usize,
        /// Last 4 characters of the stored password hash — used by the browser
        /// as a stable, unique suffix in ClOrdID generation.
        id_suffix: String,
    },

    /// Active number of websocket visitors currently connected.
    VisitorCount { count: usize, total_count: usize },

    /// Full order book state for a symbol.
    OrderBook {
        symbol: String,
        bids: Vec<L3OrderView>,
        asks: Vec<L3OrderView>,
        timestamp_ms: u64,
    },

    /// Trades snapshot for price chart initialization.
    /// Sent once when a client connects to populate the price chart with historical trades.
    Trades { trades: Vec<TradeView> },
}

/// Query parameters of the WebSocket upgrade URL.
#[derive(Deserialize)]
pub struct WsParams {
    pub(crate) token: Option<String>,
    pub(crate) username: Option<String>,
}

/// Commands the browser can send over WebSocket.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BrowserCommand {
    Order {
        clord_id: String,
        symbol: String,
        qty: f64,
        price: f64,
        side: String, // "1" = buy, "2" = sell
        sender: Option<String>,
        target: Option<String>,
    },
    Cancel {
        clord_id: String,
        symbol: Option<String>,
        qty: Option<f64>,
    },
    GetPlayerState,
    ResetTokens,
    ResetSeq,
    ClearBook,
    Disconnect,
    UiOrderLatency {
        latency_ms: u64,
    },
}

/// Browser-facing copy of `players::PendingOrder`, so the rest of the backend
/// does not name the `players` type. Same fields, order and types, so the JSON is identical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingOrderDto {
    pub cl_ord_id: String,
    pub symbol: String,
    /// FIX side: "1" = buy, "2" = sell.
    pub side: String,
    pub qty: f64,
    pub price: f64,
}

impl From<PendingOrder> for PendingOrderDto {
    fn from(order: PendingOrder) -> Self {
        Self {
            cl_ord_id: order.cl_ord_id,
            symbol: order.symbol,
            side: order.side,
            qty: order.qty,
            price: order.price,
        }
    }
}

/// Browser-facing copy of `players::HoldingSummary`. Same fields, order and types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldingDto {
    pub quantity: f64,
    pub avg_price: f64,
}

impl From<HoldingSummary> for HoldingDto {
    fn from(holding: HoldingSummary) -> Self {
        Self {
            quantity: holding.quantity,
            avg_price: holding.avg_price,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ser<T: serde::Serialize>(value: &T) -> serde_json::Value {
        serde_json::to_value(value).unwrap()
    }

    #[test]
    fn fix_message_omits_an_absent_recipient() {
        let event = WsEvent::FixMessage {
            label: "SENT ▶".into(),
            body: "8=FIX.4.2".into(),
            tag: "send".into(),
            recipient: None,
        };
        assert_eq!(
            ser(&event),
            json!({"type":"fix_message","label":"SENT ▶","body":"8=FIX.4.2","tag":"send"})
        );
    }

    #[test]
    fn fix_message_serializes_a_present_recipient() {
        let event = WsEvent::FixMessage {
            label: "REJECTED ✕ [C1]".into(),
            body: "Invalid side '3'.".into(),
            tag: "err".into(),
            recipient: Some("alice".into()),
        };
        assert_eq!(
            ser(&event),
            json!({"type":"fix_message","label":"REJECTED ✕ [C1]","body":"Invalid side '3'.","tag":"err","recipient":"alice"})
        );
    }

    #[test]
    fn status_omits_an_absent_recipient() {
        let event = WsEvent::Status {
            connected: true,
            recipient: None,
        };
        assert_eq!(ser(&event), json!({"type":"status","connected":true}));
    }

    #[test]
    fn status_serializes_a_present_recipient() {
        let event = WsEvent::Status {
            connected: false,
            recipient: Some("alice".into()),
        };
        assert_eq!(
            ser(&event),
            json!({"type":"status","connected":false,"recipient":"alice"})
        );
    }

    #[test]
    fn player_state_lists_every_field_in_order() {
        let event = WsEvent::PlayerState {
            username: "alice".into(),
            tokens: 1_000.0,
            pending_orders: vec![PendingOrderDto::from(players::players::PendingOrder {
                cl_ord_id: "C1".into(),
                symbol: "AAPL".into(),
                side: "1".into(),
                qty: 10.0,
                price: 1.5,
            })],
            holdings: [(
                "AAPL".to_string(),
                HoldingDto::from(players::players::HoldingSummary { quantity: 4.0, avg_price: 2.5 }),
            )]
            .into_iter()
            .collect(),
            order_owners: [("C1".to_string(), "alice".to_string())].into_iter().collect(),
            is_admin: false,
            visitor_count: 1,
            total_visitor_count: 2,
            id_suffix: "ABCD".into(),
        };
        assert_eq!(
            ser(&event),
            json!({
                "type":"player_state",
                "username":"alice",
                "tokens":1000.0,
                "pending_orders":[{"cl_ord_id":"C1","symbol":"AAPL","side":"1","qty":10.0,"price":1.5}],
                "holdings":{"AAPL":{"quantity":4.0,"avg_price":2.5}},
                "order_owners":{"C1":"alice"},
                "is_admin":false,
                "visitor_count":1,
                "total_visitor_count":2,
                "id_suffix":"ABCD"
            })
        );
    }

    #[test]
    fn player_state_with_empty_maps_and_lists() {
        let event = WsEvent::PlayerState {
            username: "bob".into(),
            tokens: 0.0,
            pending_orders: Vec::new(),
            holdings: Default::default(),
            order_owners: Default::default(),
            is_admin: true,
            visitor_count: 0,
            total_visitor_count: 0,
            id_suffix: String::new(),
        };
        assert_eq!(
            ser(&event),
            json!({
                "type":"player_state","username":"bob","tokens":0.0,"pending_orders":[],
                "holdings":{},"order_owners":{},"is_admin":true,
                "visitor_count":0,"total_visitor_count":0,"id_suffix":""
            })
        );
    }

    #[test]
    fn visitor_count() {
        let event = WsEvent::VisitorCount {
            count: 3,
            total_count: 42,
        };
        assert_eq!(
            ser(&event),
            json!({"type":"visitor_count","count":3,"total_count":42})
        );
    }

    #[test]
    fn order_book_serializes_levels_and_an_optional_cl_ord_id() {
        let event = WsEvent::OrderBook {
            symbol: "AAPL".into(),
            bids: vec![L3OrderView {
                order_id: "7".into(),
                price: 150.25,
                quantity: 10.0,
                cl_ord_id: Some("C1".into()),
            }],
            asks: vec![L3OrderView {
                order_id: "8".into(),
                price: 151.0,
                quantity: 3.0,
                cl_ord_id: None,
            }],
            timestamp_ms: 1_700_000_000_000,
        };
        assert_eq!(
            ser(&event),
            json!({
                "type":"order_book","symbol":"AAPL",
                "bids":[{"order_id":"7","price":150.25,"quantity":10.0,"cl_ord_id":"C1"}],
                "asks":[{"order_id":"8","price":151.0,"quantity":3.0,"cl_ord_id":null}],
                "timestamp_ms":1700000000000u64
            })
        );
    }

    #[test]
    fn trades_snapshot() {
        let event = WsEvent::Trades {
            trades: vec![
                TradeView {
                    id: 1,
                    symbol: "AAPL".into(),
                    price: 150.0,
                    quantity: 2.0,
                    cl_ord_id: "C1".into(),
                },
                TradeView {
                    id: 2,
                    symbol: "MSFT".into(),
                    price: 300.5,
                    quantity: 1.0,
                    cl_ord_id: "C2".into(),
                },
            ],
        };
        assert_eq!(
            ser(&event),
            json!({"type":"trades","trades":[
                {"id":1,"symbol":"AAPL","price":150.0,"quantity":2.0,"cl_ord_id":"C1"},
                {"id":2,"symbol":"MSFT","price":300.5,"quantity":1.0,"cl_ord_id":"C2"}
            ]})
        );
    }

    #[test]
    fn trade_view_round_trips() {
        let trade = TradeView {
            id: 9,
            symbol: "AAPL".into(),
            price: 1.5,
            quantity: 2.0,
            cl_ord_id: "C1".into(),
        };
        let json = json!({"id":9,"symbol":"AAPL","price":1.5,"quantity":2.0,"cl_ord_id":"C1"});
        assert_eq!(ser(&trade), json);
        assert_eq!(serde_json::from_value::<TradeView>(json).unwrap().id, 9);
    }

    #[test]
    fn l3_order_view_round_trips() {
        let view = L3OrderView {
            order_id: "7".into(),
            price: 150.25,
            quantity: 10.0,
            cl_ord_id: None,
        };
        // Today's shape: an absent cl_ord_id is an explicit null, not omitted.
        let json = json!({"order_id":"7","price":150.25,"quantity":10.0,"cl_ord_id":null});
        assert_eq!(ser(&view), json);
        assert!(serde_json::from_value::<L3OrderView>(json).unwrap().cl_ord_id.is_none());
    }

    #[test]
    fn every_event_type_tag_is_snake_case() {
        let tags = [
            (WsEvent::VisitorCount { count: 0, total_count: 0 }, "visitor_count"),
            (WsEvent::Trades { trades: vec![] }, "trades"),
            (
                WsEvent::OrderBook { symbol: String::new(), bids: vec![], asks: vec![], timestamp_ms: 0 },
                "order_book",
            ),
            (WsEvent::Status { connected: true, recipient: None }, "status"),
        ];
        for (event, tag) in tags {
            assert_eq!(ser(&event)["type"], json!(tag));
        }
    }

    // ── PendingOrderDto / HoldingDto ──

    #[test]
    fn pending_order_dto_serializes_identically_to_the_players_type() {
        let original = players::players::PendingOrder {
            cl_ord_id: "C1".into(),
            symbol: "AAPL".into(),
            side: "2".into(),
            qty: 10.0,
            price: 1.5,
        };
        assert_eq!(ser(&PendingOrderDto::from(original.clone())), ser(&original));
        assert_eq!(
            ser(&PendingOrderDto::from(original)),
            json!({"cl_ord_id":"C1","symbol":"AAPL","side":"2","qty":10.0,"price":1.5})
        );
    }

    #[test]
    fn holding_dto_serializes_identically_to_the_players_type() {
        let original = players::players::HoldingSummary {
            quantity: 4.0,
            avg_price: 2.5,
        };
        assert_eq!(ser(&HoldingDto::from(original.clone())), ser(&original));
        assert_eq!(ser(&HoldingDto::from(original)), json!({"quantity":4.0,"avg_price":2.5}));
    }

    #[test]
    fn player_state_holds_the_dtos_and_keeps_its_json() {
        let event = WsEvent::PlayerState {
            username: "alice".into(),
            tokens: 5.0,
            pending_orders: vec![PendingOrderDto::from(players::players::PendingOrder {
                cl_ord_id: "C2".into(),
                symbol: "MSFT".into(),
                side: "1".into(),
                qty: 1.0,
                price: 2.0,
            })],
            holdings: [(
                "MSFT".to_string(),
                HoldingDto::from(players::players::HoldingSummary { quantity: 1.0, avg_price: 2.0 }),
            )]
            .into_iter()
            .collect(),
            order_owners: Default::default(),
            is_admin: false,
            visitor_count: 0,
            total_visitor_count: 0,
            id_suffix: "WXYZ".into(),
        };
        assert_eq!(
            ser(&event),
            json!({
                "type":"player_state","username":"alice","tokens":5.0,
                "pending_orders":[{"cl_ord_id":"C2","symbol":"MSFT","side":"1","qty":1.0,"price":2.0}],
                "holdings":{"MSFT":{"quantity":1.0,"avg_price":2.0}},
                "order_owners":{},"is_admin":false,
                "visitor_count":0,"total_visitor_count":0,"id_suffix":"WXYZ"
            })
        );
    }

    // ── WsParams ──

    #[test]
    fn ws_params_with_both_query_fields() {
        let params: WsParams = serde_json::from_value(serde_json::json!({"token":"t","username":"alice"})).unwrap();
        assert_eq!(params.token.as_deref(), Some("t"));
        assert_eq!(params.username.as_deref(), Some("alice"));
    }

    #[test]
    fn ws_params_without_each_query_field() {
        let none: WsParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(none.token.is_none() && none.username.is_none());
        let token_only: WsParams = serde_json::from_value(serde_json::json!({"token":"t"})).unwrap();
        assert_eq!(token_only.token.as_deref(), Some("t"));
        assert!(token_only.username.is_none());
        let username_only: WsParams = serde_json::from_value(serde_json::json!({"username":"alice"})).unwrap();
        assert!(username_only.token.is_none());
        assert_eq!(username_only.username.as_deref(), Some("alice"));
    }

    // ── BrowserCommand ──

    fn cmd(json: &serde_json::Value) -> BrowserCommand {
        serde_json::from_value(json.clone()).unwrap()
    }

    #[test]
    fn order_command_without_sender_and_target() {
        assert!(matches!(
            cmd(&json!({"action":"order","clord_id":"C1","symbol":"AAPL","qty":10,"price":1.5,"side":"1"})),
            BrowserCommand::Order { clord_id, symbol, qty, price, side, sender: None, target: None }
                if clord_id == "C1" && symbol == "AAPL" && qty == 10.0 && price == 1.5 && side == "1"
        ));
    }

    #[test]
    fn order_command_with_sender_and_target() {
        assert!(matches!(
            cmd(&json!({"action":"order","clord_id":"C1","symbol":"aapl","qty":10.5,"price":1,"side":"2","sender":"bob","target":"SERVER2"})),
            BrowserCommand::Order { clord_id: _, symbol, qty, price, side, sender: Some(sender), target: Some(target) }
                if symbol == "aapl" && qty == 10.5 && price == 1.0 && side == "2" && sender == "bob" && target == "SERVER2"
        ));
    }

    #[test]
    fn order_command_keeps_an_unknown_side_as_a_string() {
        assert!(matches!(
            cmd(&json!({"action":"order","clord_id":"C1","symbol":"AAPL","qty":10,"price":1.5,"side":"3"})),
            BrowserCommand::Order { side, .. } if side == "3"
        ));
    }

    #[test]
    fn cancel_command_without_symbol_and_qty() {
        assert!(matches!(
            cmd(&json!({"action":"cancel","clord_id":"C1"})),
            BrowserCommand::Cancel { clord_id, symbol: None, qty: None } if clord_id == "C1"
        ));
    }

    #[test]
    fn cancel_command_with_symbol_and_qty() {
        assert!(matches!(
            cmd(&json!({"action":"cancel","clord_id":"C1","symbol":"MSFT","qty":3})),
            BrowserCommand::Cancel { symbol: Some(symbol), qty: Some(qty), .. }
                if symbol == "MSFT" && qty == 3.0
        ));
    }

    #[test]
    fn unit_commands() {
        assert!(matches!(cmd(&json!({"action":"get_player_state"})), BrowserCommand::GetPlayerState));
        assert!(matches!(cmd(&json!({"action":"reset_tokens"})), BrowserCommand::ResetTokens));
        assert!(matches!(cmd(&json!({"action":"reset_seq"})), BrowserCommand::ResetSeq));
        assert!(matches!(cmd(&json!({"action":"clear_book"})), BrowserCommand::ClearBook));
        assert!(matches!(cmd(&json!({"action":"disconnect"})), BrowserCommand::Disconnect));
        assert!(matches!(
            cmd(&json!({"action":"ui_order_latency","latency_ms":12})),
            BrowserCommand::UiOrderLatency { latency_ms: 12 }
        ));
    }

    #[test]
    fn an_unknown_action_is_rejected() {
        assert!(serde_json::from_value::<BrowserCommand>(json!({"action":"explode"})).is_err());
    }
}

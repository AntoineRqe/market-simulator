//! Order lifecycle: submission, cancellation and execution handling.

pub mod display;
pub mod fix;
pub mod idempotency;

use crate::server::Metrics;
#[cfg(test)]
use types::MarketMetrics;

use crate::clients::player::PlayerService;
use crate::dto::ws::{TradeView, WsEvent};
use crate::market_view::MarketView;
use crate::session::{FIXSessionManager, ReportHandler, SessionDeps};
use crate::state::EventBus;
use crate::trading::display::{classify_fix_msg, pretty_fix_for_display};
use crate::trading::idempotency::IdempotencyStore;
use futures_util::FutureExt;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use types::consts::RB_SIZE;
use types::ExecutionReportMessage;

/// Order status after which the order leaves the idempotency map:
/// Filled (2), DoneForDay (3), Canceled (4), Rejected (8).
pub(crate) fn is_terminal_ord_status(ord_status: u8) -> bool {
    matches!(ord_status, 2 | 3 | 4 | 8)
}

/// An order as the HTTP layer hands it to trading, after wire validation.
pub struct NewOrder {
    pub clord_id: String,
    pub symbol: String,
    pub qty: f64,
    pub price: f64,
    pub side: String,
    pub sender: Option<String>,
    pub target: Option<String>,
}

/// The order lifecycle: submission, cancellation and execution handling.
///
/// Owns the players-service handle, the idempotency store and the
/// `cl_ord_id -> idempotency key` map. It has no public constructor: it is built
/// with [`Trading::new_cyclic`], because the session reader tasks reach it
/// through a `Weak` reference held by the report handler (see [`SessionDeps`]),
/// which breaks the cycle `Trading -> sessions -> reader tasks -> Trading`.
pub struct Trading<P: PlayerService, I: IdempotencyStore> {
    players: Arc<tokio::sync::Mutex<P>>,
    idempotency: I,
    /// `cl_ord_id` to idempotency key, for completing the stored response on execution.
    idempotency_keys: Mutex<HashMap<String, String>>,
    #[allow(dead_code)] // injected into by `submit`/`cancel`, which move here in R5b
    sessions: FIXSessionManager,
    market_view: Arc<MarketView>,
    events: EventBus,
    metrics: Arc<Metrics>,
    #[allow(dead_code)] // read by `submit`, which moves here in R5b
    supported_symbols: HashSet<String>,
    session_deps: SessionDeps,
}

impl<P: PlayerService + Send + 'static, I: IdempotencyStore + 'static> Trading<P, I> {
    /// Build the feature and its session dependencies. `players` is the same
    /// `Arc<tokio::sync::Mutex<P>>` the non-trading callers hold.
    pub fn new_cyclic(
        players: Arc<tokio::sync::Mutex<P>>,
        idempotency: I,
        sessions: FIXSessionManager,
        market_view: Arc<MarketView>,
        events: EventBus,
        metrics: Arc<Metrics>,
        supported_symbols: HashSet<String>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak: &Weak<Self>| {
            let on_report = Self::report_handler(Weak::clone(weak));
            Trading {
                players,
                idempotency,
                idempotency_keys: Mutex::new(HashMap::new()),
                sessions,
                market_view: market_view.clone(),
                events: events.clone(),
                metrics,
                supported_symbols,
                session_deps: SessionDeps {
                    on_report,
                    market_view,
                    events,
                },
            }
        })
    }

    /// The handler a session reader task calls for every execution report. It
    /// upgrades a `Weak<Trading>`; after shutdown the upgrade fails and the
    /// report is dropped silently.
    fn report_handler(weak: Weak<Self>) -> ReportHandler {
        Arc::new(move |username: String, report: ExecutionReportMessage<RB_SIZE>| {
            let trading = weak.upgrade();
            async move {
                if let Some(trading) = trading {
                    trading.on_execution(&report, &username).await;
                }
            }
            .boxed()
        })
    }

    /// Process one execution report for `username`, in today's order: apply it to
    /// the player's portfolio, persist it as the order's idempotent response,
    /// update the market view, record latency, then (aggressor fills only) append
    /// to the trade tape and publish the trade, and finally publish the report.
    ///
    /// Quirk kept: an aggressor fill whose price or quantity is not finite and
    /// positive skips only the trade-tape and publication steps; the portfolio
    /// update, the stored response, the book update, the latency sample and the
    /// `trades` counter all still happen.
    pub async fn on_execution(&self, report: &ExecutionReportMessage<RB_SIZE>, username: &str) {
        let started = std::time::Instant::now();
        let exec = &report.exec_report_data;

        // Reconstruct raw FIX bytes for the players service (client display).
        let raw_msg = &report.fix_data[..report.fix_len as usize];
        let body = pretty_fix_for_display(raw_msg);

        // Apply the execution report to the player's portfolio. The players lock is
        // held for this one call only.
        {
            let mut players = self.players.lock().await;
            if let Err(e) = players.apply_fix_execution_report(username, &body).await {
                tracing::error!(
                    "[{}] FIX execution report failed for username='{username}' | error='{e}' | full_fix_msg='{body}'",
                    utils::market_name()
                );
                // Also log at debug level with structured format for easier parsing
                tracing::debug!(
                    "[{}] execution_report_error: username='{}', error='{}', msg_len={}, first_100_chars='{}'",
                    utils::market_name(),
                    username,
                    e,
                    body.len(),
                    body.chars().take(100).collect::<String>()
                );
            }
        }

        let response_event = WsEvent::FixMessage {
            label: classify_fix_msg(raw_msg),
            body: body.clone(),
            tag: "feed".into(),
            recipient: Some(username.to_string()),
        };

        // Persist the latest FIX response for idempotent replays.
        let idempotency_key = {
            let map = self.idempotency_keys.lock().unwrap();
            map.get(&exec.cl_ord_id).cloned()
        };
        if let Some(idempotency_key) = idempotency_key {
            if let Err(e) = self
                .idempotency
                .store_response(
                    &idempotency_key,
                    "completed",
                    serde_json::to_value(&response_event).unwrap(),
                )
                .await
            {
                tracing::error!(
                    "[{}] Failed to persist FIX response for idempotency: {}",
                    utils::market_name(),
                    e
                );
            }
            if is_terminal_ord_status(exec.ord_status) {
                let mut map = self.idempotency_keys.lock().unwrap();
                map.remove(&exec.cl_ord_id);
            }
        }

        self.market_view.update_from_exec_report(exec);

        // Track execution latency.
        let exec_elapsed_ms = started.elapsed().as_millis() as u64;
        if let Ok(mut samples) = self.metrics.execution_latency_ms.lock() {
            samples.push(exec_elapsed_ms);
        }

        // Publish trade tape only for aggressor (taker) exec reports.
        if exec.is_aggressor && (exec.ord_status == 1 || exec.ord_status == 2) {
            self.metrics
                .trades
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            let trade_qty = (exec.qty - exec.leaves_qty).max(0.0);
            let trade_price = exec.price;

            if !(trade_price.is_finite()
                && trade_price > 0.0
                && trade_qty.is_finite()
                && trade_qty > 0.0)
            {
                tracing::debug!(
                    "[{}] Skipping trade event: invalid LastPx/LastQty for cl_ord_id={}",
                    utils::market_name(),
                    exec.cl_ord_id
                );
                return;
            }

            let trade_view = TradeView {
                id: exec.order_id,
                symbol: exec.symbol.clone(),
                price: trade_price,
                quantity: trade_qty,
                cl_ord_id: exec.cl_ord_id.clone(),
            };
            self.market_view.record_trade(trade_view.clone());
            self.events.publish(WsEvent::Trades {
                trades: vec![trade_view],
            });
        }

        // Broadcast so connected browser clients can display it.
        self.events.publish(response_event);
    }

    /// Temporary (R5a): `submit`/`cancel` still live in `ws.rs` and reach the
    /// idempotency map through here. R5b removes this.
    #[allow(dead_code)]
    pub(crate) fn idempotency_keys(&self) -> &Mutex<HashMap<String, String>> {
        &self.idempotency_keys
    }

    /// The dependencies handed to `FIXSessionManager::send_fix`.
    pub(crate) fn session_deps(&self) -> &SessionDeps {
        &self.session_deps
    }

    // ── Test accessors ──

    #[cfg(test)]
    pub(crate) fn remember_idempotency_key_for_test(&self, cl_ord_id: &str, key: &str) {
        self.idempotency_keys
            .lock()
            .unwrap()
            .insert(cl_ord_id.to_string(), key.to_string());
    }

    #[cfg(test)]
    pub(crate) fn idempotency_key_for_test(&self, cl_ord_id: &str) -> Option<String> {
        self.idempotency_keys.lock().unwrap().get(cl_ord_id).cloned()
    }

    #[cfg(test)]
    pub(crate) fn sessions_for_test(&self) -> &FIXSessionManager {
        &self.sessions
    }
}

pub(crate) fn order_idempotency_key(sender_id: &str, clord_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sender_id.as_bytes());
    hasher.update(b"/");
    hasher.update(clord_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(crate) fn order_request_hash(
    sender_id: &str,
    clord_id: &str,
    symbol: &str,
    side: &str,
    qty: f64,
    price: f64,
    target_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sender_id.as_bytes());
    hasher.update(b"|");
    hasher.update(clord_id.as_bytes());
    hasher.update(b"|");
    hasher.update(symbol.as_bytes());
    hasher.update(b"|");
    hasher.update(side.as_bytes());
    hasher.update(b"|");
    hasher.update(format!("{qty:.10}").as_bytes());
    hasher.update(b"|");
    hasher.update(format!("{price:.10}").as_bytes());
    hasher.update(b"|");
    hasher.update(target_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// BUY balance rule: `tokens` minus the notional already reserved by pending BUY
/// orders must cover `qty * price`, within a `1e-9` tolerance. A non-finite or
/// non-positive notional is not checked here (the caller skips it, as today).
/// `Err` carries `(required, available)` as the rejection message prints them.
#[allow(dead_code)] // wired into `Trading::submit` in R5b
pub(crate) fn buy_check(
    tokens: f64,
    reserved_buy_notional: f64,
    qty: f64,
    price: f64,
) -> Result<(), (f64, f64)> {
    let required_notional = qty * price;
    if !required_notional.is_finite() || required_notional <= 0.0 {
        return Ok(());
    }
    let available_tokens = tokens - reserved_buy_notional;
    if available_tokens + 1e-9 < required_notional {
        return Err((required_notional, available_tokens.max(0.0)));
    }
    Ok(())
}

/// SELL holdings rule: `owned_qty` minus the quantity already reserved by pending
/// SELL orders for the symbol must cover `qty`, within a `1e-9` tolerance.
/// `Err` carries `(required, available)` as the rejection message prints them.
#[allow(dead_code)] // wired into `Trading::submit` in R5b
pub(crate) fn sell_check(
    owned_qty: f64,
    reserved_sell_qty: f64,
    qty: f64,
) -> Result<(), (f64, f64)> {
    let available_qty = (owned_qty - reserved_sell_qty).max(0.0);
    if available_qty + 1e-9 < qty {
        return Err((qty, available_qty));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors captured from today's (pre-move) implementation and cross-checked
    // against an independent SHA-256 of the same byte layout.
    const CASES: [(&str, &str, &str, &str, f64, f64, &str, &str, &str); 5] = [
        (
            "alice", "ORD-1", "aapl", "1", 10.0, 123.456789012345, "SERVER1",
            "3a479fe3caddc4b0fd8afc8b75253b64045d9164e63d1e54feb352eab145f6fe",
            "308358360c08825fc2eeabb70f5e3be851698ffd7491b46aa20a3f7669c20a5e",
        ),
        (
            "BOB", "C-ü-2", "MSFT", "2", 0.1, 7.0, "SERVER1",
            "3c4c495a0354802331185a844dc561bbdd3908116eb608a7caefc998201561c3",
            "2bd3ae1ea1cec8a2cbc8cfa7b916ef69eade0c023e0a76040c53c9b6ae6bb49b",
        ),
        (
            "alice", "ORD-1", "AAPL", "1", 10.0, 123.456789012345, "SERVER1",
            "3a479fe3caddc4b0fd8afc8b75253b64045d9164e63d1e54feb352eab145f6fe",
            "a7be8d0ea89c5036cfe1342555cb06a5d8dd686d609c185bf530090536937635",
        ),
        (
            "", "", "", "", 0.0, 0.0, "",
            "8a5edab282632443219e051e4ade2d1d5bbc671c781051bf1437897cbdfea0f1",
            "9a35e9f7316ec0202a480b22a210605c691c47ff184a6ad8a62da0d924d24a1b",
        ),
        (
            "BROWSER", "X", "TSLA", "2", 1e-9, 1e21, "SERVER2",
            "9eed33260ee5793d1d5c148c7d0d1498a2c1e2a4289a01c38ad69db942965b0b",
            "881fe3aec18a93e0767a442c9e01830818766eb6cdc097f83d2f3e4da90f7e86",
        ),
    ];

    #[test]
    fn order_idempotency_key_matches_the_captured_vectors() {
        for (sender, clord_id, .., key, _) in CASES {
            assert_eq!(order_idempotency_key(sender, clord_id), key, "{sender}/{clord_id}");
        }
    }

    #[test]
    fn order_request_hash_matches_the_captured_vectors() {
        for (sender, clord_id, symbol, side, qty, price, target, _, hash) in CASES {
            assert_eq!(
                order_request_hash(sender, clord_id, symbol, side, qty, price, target),
                hash,
                "{sender}/{clord_id}/{symbol}/{side}/{qty}/{price}/{target}"
            );
        }
    }

    #[test]
    fn hashes_are_deterministic() {
        assert_eq!(
            order_request_hash("a", "b", "c", "1", 1.0, 2.0, "d"),
            order_request_hash("a", "b", "c", "1", 1.0, 2.0, "d")
        );
        assert_ne!(
            order_request_hash("a", "b", "c", "1", 1.0, 2.0, "d"),
            order_request_hash("a", "b", "c", "2", 1.0, 2.0, "d")
        );
    }

    #[test]
    fn buy_check_accepts_when_tokens_cover_the_order() {
        assert_eq!(buy_check(1_000.0, 0.0, 10.0, 5.0), Ok(()));
        assert_eq!(buy_check(1_000.0, 900.0, 10.0, 10.0), Ok(()));
    }

    #[test]
    fn buy_check_accepts_at_the_boundary_within_the_tolerance() {
        // Short by 5e-10: inside the 1e-9 tolerance.
        assert_eq!(buy_check(100.0 - 5e-10, 0.0, 1.0, 100.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, 0.0, 100.0), Ok(()));
    }

    #[test]
    fn buy_check_rejects_below_the_boundary_and_reports_required_and_available() {
        // Short by 2e-9: outside the tolerance.
        assert_eq!(
            buy_check(100.0 - 2e-9, 0.0, 1.0, 100.0),
            Err((100.0, 100.0 - 2e-9))
        );
        assert_eq!(
            buy_check(1_000.0, 900.0, 10.0, 20.0),
            Err((200.0, 100.0))
        );
    }

    #[test]
    fn buy_check_reports_a_clamped_available_when_reserved_exceeds_tokens() {
        assert_eq!(buy_check(10.0, 50.0, 1.0, 10.0), Err((10.0, 0.0)));
    }

    #[test]
    fn buy_check_ignores_a_non_positive_or_non_finite_notional() {
        assert_eq!(buy_check(0.0, 0.0, 0.0, 5.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, 1.0, 0.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, -1.0, 5.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, f64::NAN, 5.0), Ok(()));
        assert_eq!(buy_check(0.0, 0.0, 1.0, f64::INFINITY), Ok(()));
    }

    #[test]
    fn sell_check_accepts_when_holdings_cover_the_order() {
        assert_eq!(sell_check(100.0, 0.0, 10.0), Ok(()));
        assert_eq!(sell_check(100.0, 90.0, 10.0), Ok(()));
        assert_eq!(sell_check(100.0 - 5e-10, 0.0, 100.0), Ok(()));
    }

    #[test]
    fn sell_check_rejects_below_the_boundary_and_reports_required_and_available() {
        assert_eq!(
            sell_check(100.0 - 2e-9, 0.0, 100.0),
            Err((100.0, 100.0 - 2e-9))
        );
        assert_eq!(sell_check(100.0, 50.0, 80.0), Err((80.0, 50.0)));
    }

    #[test]
    fn sell_check_clamps_a_negative_available_quantity_to_zero() {
        assert_eq!(sell_check(10.0, 50.0, 1.0), Err((1.0, 0.0)));
    }
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use crate::clients::player::FakePlayerService;
    use crate::trading::idempotency::IdempotencyStore;
    use crate::trading::idempotency::InMemoryIdempotencyStore;
    use crate::dto::ws::WsEvent;
    use crate::market_view::MarketView;
    use crate::session::{FIXSessionManager, SessionDeps};
    use crate::state::{BusEvent, EventBus};
    use ::fix::engine::FixRawMsg;
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::broadcast;
    use types::consts::RB_SIZE;
    use types::{ExecReportData, ExecutionReportMessage};
    use utils::market_name;

    pub(crate) type TestTrading = Trading<FakePlayerService, Arc<InMemoryIdempotencyStore>>;

    pub(crate) fn exec_report(
        order_id: u64,
        status: u8,
        side: u8,
        price: f64,
        qty: f64,
        leaves: f64,
        aggressor: bool,
    ) -> ExecutionReportMessage<RB_SIZE> {
        let data = format!(
            "8=FIX.4.2\u{01}35=8\u{01}37={order_id}\u{01}11=C{order_id}\u{01}55=AAPL\u{01}54={side}\u{01}39={status}\u{01}44={price}\u{01}38={qty}\u{01}151={leaves}\u{01}"
        );
        let bytes = data.as_bytes();
        let mut fix_data = [0u8; RB_SIZE];
        fix_data[..bytes.len()].copy_from_slice(bytes);
        ExecutionReportMessage {
            fix_len: bytes.len() as u16,
            fix_data,
            exec_report_data: ExecReportData {
                order_id,
                cl_ord_id: format!("C{order_id}"),
                symbol: "AAPL".into(),
                side,
                ord_status: status,
                is_aggressor: aggressor,
                price,
                qty,
                leaves_qty: leaves,
            },
        }
    }

    pub(crate) struct Rig {
        pub(crate) trading: Arc<TestTrading>,
        pub(crate) players: FakePlayerService,
        pub(crate) store: Arc<InMemoryIdempotencyStore>,
        pub(crate) bus: EventBus,
        pub(crate) view: Arc<MarketView>,
        pub(crate) metrics: Arc<Metrics>,
        pub(crate) fix_rx: crossbeam_channel::Receiver<FixRawMsg<RB_SIZE>>,
    }

    pub(crate) fn new_rig() -> Rig {
        let (fix_tx, fix_rx) = crossbeam_channel::unbounded();
        let players = FakePlayerService::with_player("alice", 1_000.0);
        let store = Arc::new(InMemoryIdempotencyStore::new());
        let bus = EventBus::new();
        let view = Arc::new(MarketView::new());
        let metrics: Arc<Metrics> = Arc::new(MarketMetrics::new());
        let trading = Trading::new_cyclic(
            Arc::new(tokio::sync::Mutex::new(players.clone())),
            store.clone(),
            FIXSessionManager::new(Arc::new(fix_tx)),
            view.clone(),
            bus.clone(),
            metrics.clone(),
            HashSet::from(["AAPL".to_string(), "MSFT".to_string()]),
        );
        Rig {
            trading,
            players,
            store,
            bus,
            view,
            metrics,
            fix_rx,
        }
    }

    /// Subscriptions for `username` plus the broadcast stream.
    pub(crate) fn subscribe(bus: &EventBus, username: &str) -> (broadcast::Receiver<BusEvent>, broadcast::Receiver<BusEvent>) {
        (bus.subscribe(), bus.subscribe_targeted(username))
    }

    /// Everything published since `subscribe`, in publication order.
    pub(crate) fn drain(
        rx: &mut broadcast::Receiver<BusEvent>,
        targeted: &mut broadcast::Receiver<BusEvent>,
    ) -> Vec<WsEvent> {
        let mut all: Vec<BusEvent> = Vec::new();
        all.extend(rx.try_recv().into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())));
        all.extend(targeted.try_recv().into_iter().chain(std::iter::from_fn(|| targeted.try_recv().ok())));
        all.sort_by(|a, b| a.published_at.cmp(&b.published_at));
        all.into_iter().map(|e| e.event).collect()
    }

    pub(crate) fn json(events: &[WsEvent]) -> Vec<serde_json::Value> {
        events.iter().map(|e| serde_json::to_value(e).unwrap()).collect()
    }

    pub(crate) fn fix_message(label: &str, body: &str, tag: &str, recipient: &str) -> serde_json::Value {
        serde_json::json!({"type":"fix_message","label":label,"body":body,"tag":tag,"recipient":recipient})
    }

    #[tokio::test]
    async fn on_execution_applies_the_report_and_publishes_it_to_the_user() {
        let rig = new_rig();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        let report = exec_report(1, 0, 1, 100.0, 10.0, 10.0, false);
        rig.trading.on_execution(&report, "alice").await;
        assert_eq!(
            rig.players.applied_reports(),
            vec![("alice".to_string(), crate::trading::display::pretty_fix_for_display(&report.fix_data[..report.fix_len as usize]))]
        );
        assert_eq!(
            json(&drain(&mut rx, &mut targeted)),
            vec![fix_message("◀ EXEC REPORT (8)", &crate::trading::display::pretty_fix_for_display(&report.fix_data[..report.fix_len as usize]), "feed", "alice")]
        );
        assert_eq!(rig.view.snapshot_events().len(), 1);
        assert_eq!(rig.metrics.execution_latency_ms.lock().unwrap().len(), 1);
        assert_eq!(rig.metrics.trades.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn on_execution_stores_the_completed_response_under_the_order_key() {
        let rig = new_rig();
        rig.store.claim("key-1", Some("hash")).await.unwrap();
        rig.trading.remember_idempotency_key_for_test("C1", "key-1");
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.on_execution(&exec_report(1, 0, 1, 100.0, 10.0, 10.0, false), "alice").await;
        let events = drain(&mut rx, &mut targeted);
        let record = rig.store.record("key-1").expect("response stored");
        assert_eq!(record.status, "completed");
        assert_eq!(record.response, Some(serde_json::to_value(&events[0]).unwrap()));
    }

    #[tokio::test]
    async fn on_execution_removes_the_map_entry_only_for_a_terminal_status() {
        for status in [2u8, 3, 4, 8] {
            let rig = new_rig();
            rig.trading.remember_idempotency_key_for_test("C1", "key-1");
            rig.trading.on_execution(&exec_report(1, status, 1, 100.0, 10.0, 0.0, false), "alice").await;
            assert_eq!(rig.trading.idempotency_key_for_test("C1"), None, "status {status}");
        }
        for status in [0u8, 1] {
            let rig = new_rig();
            rig.trading.remember_idempotency_key_for_test("C1", "key-1");
            rig.trading.on_execution(&exec_report(1, status, 1, 100.0, 10.0, 5.0, false), "alice").await;
            assert_eq!(rig.trading.idempotency_key_for_test("C1"), Some("key-1".to_string()), "status {status}");
        }
    }

    #[tokio::test]
    async fn on_execution_publishes_the_trade_only_for_an_aggressor_fill_with_valid_price_and_quantity() {
        // Aggressor, partial fill: Trades then FixMessage.
        let rig = new_rig();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        let report = exec_report(1, 1, 1, 100.5, 10.0, 4.0, true);
        rig.trading.on_execution(&report, "alice").await;
        let events = drain(&mut rx, &mut targeted);
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], WsEvent::Trades { trades } if trades.len() == 1 && trades[0].quantity == 6.0 && trades[0].price == 100.5 && trades[0].id == 1));
        assert!(matches!(&events[1], WsEvent::FixMessage { .. }));
        assert_eq!(rig.metrics.trades.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(rig.view.trades_snapshot().len(), 1);

        // Aggressor, filled: Trades too.
        let rig = new_rig();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.on_execution(&exec_report(2, 2, 2, 100.0, 1.0, 0.0, true), "alice").await;
        assert_eq!(drain(&mut rx, &mut targeted).len(), 2);
        assert_eq!(rig.metrics.trades.load(std::sync::atomic::Ordering::Relaxed), 1);

        // Aggressor, new (status 0): no trade.
        let rig = new_rig();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.on_execution(&exec_report(3, 0, 1, 100.0, 1.0, 1.0, true), "alice").await;
        assert_eq!(drain(&mut rx, &mut targeted).len(), 1);
        assert_eq!(rig.metrics.trades.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Passive side of a fill: no trade.
        let rig = new_rig();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.on_execution(&exec_report(4, 2, 1, 100.0, 1.0, 0.0, false), "alice").await;
        assert_eq!(drain(&mut rx, &mut targeted).len(), 1);
        assert_eq!(rig.metrics.trades.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn an_aggressor_fill_with_an_invalid_price_or_quantity_skips_only_the_publications() {
        for (price, qty, leaves) in [(0.0, 1.0, 0.0), (f64::NAN, 1.0, 0.0), (100.0, 0.0, 0.0), (100.0, 5.0, 5.0)] {
            let rig = new_rig();
            rig.store.claim("key-1", Some("hash")).await.unwrap();
            rig.trading.remember_idempotency_key_for_test("C1", "key-1");
            let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
            rig.trading.on_execution(&exec_report(1, 2, 1, price, qty, leaves, true), "alice").await;
            let events = drain(&mut rx, &mut targeted);
            assert!(events.is_empty(), "price {price} qty {qty}: {events:?}");
            assert_eq!(rig.metrics.trades.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert_eq!(rig.store.record("key-1").unwrap().status, "completed");
            assert_eq!(rig.view.snapshot_events().len(), 1, "market view updated");
            assert_eq!(rig.metrics.execution_latency_ms.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_failed_apply_is_logged_and_the_report_is_still_published() {
        let rig = new_rig();
        rig.players.clone().with_apply_report_err("boom".to_string());
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        let report = exec_report(1, 0, 1, 100.0, 10.0, 10.0, false);
        rig.trading.on_execution(&report, "alice").await;
        let events = drain(&mut rx, &mut targeted);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], WsEvent::FixMessage { tag, recipient: Some(r), .. } if tag == "feed" && r == "alice"));
        assert_eq!(rig.players.applied_reports().len(), 1);
    }

    #[tokio::test]
    async fn a_report_through_the_real_session_reader_reaches_on_execution_and_flushes_the_book() {
        let rig = new_rig();
        let deps: SessionDeps = rig.trading.session_deps().clone();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading
            .sessions_for_test()
            .send_fix("alice", b"8=FIX.4.2\x0135=D\x01", &deps)
            .await
            .unwrap();
        let msg = rig.fix_rx.recv_timeout(Duration::from_secs(5)).expect("order on the engine queue");
        let resp = msg.resp_queue.expect("response queue");
        resp.send(exec_report(1, 0, 1, 100.0, 10.0, 10.0, false)).await.unwrap();

        // Wait for the reader task to hand the report to on_execution and for
        // the 50 ms tick to flush the dirty symbol.
        let mut books = 0;
        let mut fix_messages = 0;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            for event in drain(&mut rx, &mut targeted) {
                match event {
                    WsEvent::FixMessage { .. } => fix_messages += 1,
                    WsEvent::OrderBook { .. } => books += 1,
                    _ => {}
                }
            }
            if fix_messages > 0 && books > 0 {
                break;
            }
        }
        assert_eq!(fix_messages, 1, "the report reaches on_execution");
        assert_eq!(rig.players.applied_reports().len(), 1);
        assert_eq!(books, 1, "one flush per dirty symbol after the 50 ms tick");
    }

    #[tokio::test]
    async fn two_sessions_seeing_the_same_report_each_publish_their_own_book_snapshot() {
        let rig = new_rig();
        let deps = rig.trading.session_deps().clone();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        for user in ["alice", "bob"] {
            rig.trading.sessions_for_test().send_fix(user, b"8=FIX.4.2\x0135=D\x01", &deps).await.unwrap();
            let msg = rig.fix_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            msg.resp_queue.unwrap().send(exec_report(1, 0, 1, 100.0, 10.0, 10.0, false)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let events = drain(&mut rx, &mut targeted);
        let books = events.iter().filter(|e| matches!(e, WsEvent::OrderBook { .. })).count();
        assert_eq!(books, 2, "each session flushes its own debouncer");
    }

    #[tokio::test]
    async fn dropping_the_last_trading_reference_makes_the_handler_drop_reports() {
        let rig = new_rig();
        let deps = rig.trading.session_deps().clone();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        drop(rig.trading);
        (deps.on_report)("alice".to_string(), exec_report(1, 0, 1, 100.0, 10.0, 10.0, false)).await;
        assert!(drain(&mut rx, &mut targeted).is_empty());
        assert!(rig.view.snapshot_events().is_empty());
        assert!(rig.players.applied_reports().is_empty());
    }

    #[tokio::test]
    async fn send_fix_fails_when_the_engine_queue_is_disconnected() {
        let (fix_tx, fix_rx) = crossbeam_channel::unbounded();
        let players = FakePlayerService::default();
        let store = Arc::new(InMemoryIdempotencyStore::new());
        let bus = EventBus::new();
        let trading = Trading::new_cyclic(
            Arc::new(tokio::sync::Mutex::new(players.clone())),
            store.clone(),
            FIXSessionManager::new(Arc::new(fix_tx)),
            Arc::new(MarketView::new()),
            bus.clone(),
            Arc::new(MarketMetrics::new()),
            HashSet::new(),
        );
        let deps = trading.session_deps().clone();
        drop(fix_rx);
        assert_eq!(
            trading.sessions_for_test().send_fix("alice", b"35=D", &deps).await,
            Err("FIX engine queue disconnected".to_string())
        );
        let _ = market_name();
    }
}

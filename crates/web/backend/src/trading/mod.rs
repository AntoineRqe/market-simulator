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
use crate::trading::display::{classify_fix_msg, pretty_fix, pretty_fix_for_display};
use crate::trading::fix::{build_new_order_single, build_order_cancel_request};
use crate::trading::idempotency::IdempotencyStore;
use futures_util::FutureExt;
use players::players::PendingOrder;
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

/// Uppercase and trim a symbol as the order paths do.
fn normalize_symbol(symbol: &str) -> String {
    symbol.trim().to_uppercase()
}

/// Which side an order is on. The wire and the player service use the FIX
/// values `"1"` and `"2"`; trading only ever sees this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    /// `"1"` for BUY, `"2"` for SELL: exactly `matches!(s, "1" | "2")`.
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "1" => Some(Side::Buy),
            "2" => Some(Side::Sell),
            _ => None,
        }
    }

    /// FIX tag 54 (ExecutionReport and NewOrderSingle `Side`) as a number.
    pub fn as_fix(self) -> u8 {
        match self {
            Side::Buy => 1,
            Side::Sell => 2,
        }
    }

    /// The same value as text, for the player service and the request hash.
    pub fn as_fix_str(self) -> &'static str {
        match self {
            Side::Buy => "1",
            Side::Sell => "2",
        }
    }

    /// The word used in `SENT ▶` labels and log lines.
    pub fn label(self) -> &'static str {
        match self {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        }
    }
}

/// An order as the HTTP layer hands it to trading, after wire validation.
#[derive(Debug)]
pub struct NewOrder {
    pub clord_id: String,
    pub symbol: String,
    pub qty: f64,
    pub price: f64,
    pub side: Side,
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
    sessions: FIXSessionManager,
    market_view: Arc<MarketView>,
    events: EventBus,
    metrics: Arc<Metrics>,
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
        self.events.publish_to(username, response_event);
    }

    /// Submit a validated order for `username`, in today's order: resolve the
    /// FIX ids, check the symbol, claim the idempotency key (replaying a stored
    /// response or rejecting a reused key), check the player's balance or
    /// holdings, record the pending order, announce `SENT ▶` and inject the FIX
    /// NewOrderSingle. A failed send rolls the pending order and the map entry
    /// back. Every rejection is persisted as the key's `failed` response before
    /// it is published.
    ///
    pub async fn submit(&self, order: NewOrder, username: &str, is_admin: bool) {
        let NewOrder {
            clord_id,
            symbol,
            qty,
            price,
            side,
            sender,
            target,
        } = order;
        let order_start_time = std::time::Instant::now();

        let sender_id = sender
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("BROWSER"))
            .unwrap_or_else(|| username.to_string());
        let target_id = target
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "SERVER1".into());
        let symbol = normalize_symbol(&symbol);
        if !self.supported_symbols.contains(&symbol) {
            self.events.publish_to(username, WsEvent::FixMessage {
                label: format!("REJECTED ✕ [{}]", clord_id),
                body: format!("Unsupported symbol '{}'.", symbol),
                tag: "err".into(),
            });
            return;
        }

        let idempotency_key = order_idempotency_key(&sender_id, &clord_id);
        let request_hash =
            order_request_hash(&sender_id, &clord_id, &symbol, side.as_fix_str(), qty, price, &target_id);

        match self
            .idempotency
            .claim(&idempotency_key, Some(request_hash.as_str()))
            .await
        {
            Ok(db::IdempotencyClaim::Inserted) => {}
            Ok(db::IdempotencyClaim::Existing(record)) => {
                if record.request_hash.as_deref() == Some(request_hash.as_str())
                    || record.request_hash.is_none()
                {
                    match record.status.as_str() {
                        "processing" => {
                            self.events.publish_to(username, WsEvent::FixMessage {
                                label: format!("IN PROGRESS [{}]", clord_id),
                                body: "Order is already being processed.".into(),
                                tag: "info".into(),
                            });
                        }
                        "completed" | "failed" => {
                            if let Some(response) = record.response {
                                match serde_json::from_value::<WsEvent>(response) {
                                    Ok(event) => {
                                        self.events.publish_to(username, event);
                                    }
                                    Err(e) => {
                                        tracing::error!(
                                            "[{}] Failed to replay idempotent response for '{}': {}",
                                            utils::market_name(),
                                            clord_id,
                                            e
                                        );
                                        self.events.publish_to(username, WsEvent::FixMessage {
                                            label: "ERROR".into(),
                                            body: "Stored idempotent response is invalid.".into(),
                                            tag: "err".into(),
                                        });
                                    }
                                }
                            } else {
                                self.events.publish_to(username, WsEvent::FixMessage {
                                    label: "ERROR".into(),
                                    body: "Idempotent response is missing.".into(),
                                    tag: "err".into(),
                                });
                            }
                        }
                        other => {
                            tracing::warn!(
                                "[{}] Unknown idempotency status '{}' for key '{}'",
                                utils::market_name(),
                                other,
                                idempotency_key
                            );
                            self.events.publish_to(username, WsEvent::FixMessage {
                                label: "ERROR".into(),
                                body: "Order idempotency state is invalid.".into(),
                                tag: "err".into(),
                            });
                        }
                    }
                    return;
                }

                tracing::warn!(
                    "[{}] Idempotency key '{}' reused with different request hash",
                    utils::market_name(),
                    idempotency_key
                );
                self.reject_persisted(
                    username,
                    &idempotency_key,
                    WsEvent::FixMessage {
                        label: format!("REJECTED ✕ [{}]", clord_id),
                        body: "Idempotency key reused with a different order payload.".into(),
                        tag: "err".into(),
                    },
                    "Failed to persist idempotency mismatch response",
                )
                .await;
                return;
            }
            Err(e) => {
                tracing::error!(
                    "[{}] Failed to claim idempotency key for '{}': {}",
                    utils::market_name(),
                    clord_id,
                    e
                );
                self.events.publish_to(username, WsEvent::FixMessage {
                    label: "ERROR".into(),
                    body: "Unable to reserve idempotency key.".into(),
                    tag: "err".into(),
                });
                return;
            }
        }

        tracing::info!(
            "[{}] Browser order: {} {} {} @ {}",
            utils::market_name(),
            side.label(),
            qty as u32,
            symbol,
            price
        );

        // Fetch player state once for validation. The lock covers this one call.
        let player_state = self
            .players
            .lock()
            .await
            .get_player_state(username)
            .await;

        match side {
            Side::Buy => {
                if let Some(player) = &player_state {
                let reserved_notional: f64 = player
                    .pending_orders
                    .iter()
                    .filter(|order| order.side == Side::Buy.as_fix_str())
                    .map(|order| order.qty * order.price)
                    .sum();
                if let Err((required_notional, available_tokens)) =
                    buy_check(player.tokens, reserved_notional, qty, price)
                {
                    self.reject_persisted(
                        username,
                        &idempotency_key,
                        WsEvent::FixMessage {
                            label: format!("REJECTED ✕ [{}]", clord_id),
                            body: format!(
                                "Insufficient tokens for BUY order: required {:.2}, available {:.2}.",
                                required_notional, available_tokens
                            ),
                            tag: "err".into(),
                        },
                        "Failed to persist BUY rejection response",
                    )
                    .await;
                    return;
                }
            }
            }
            Side::Sell => {
                if qty.is_finite() && qty > 0.0 && !is_admin {
                    if let Some(player) = &player_state {
                        let normalized_symbol = symbol.to_uppercase();
                        let owned_qty = player
                            .holdings
                            .get(&normalized_symbol)
                            .map(|holding| holding.quantity)
                            .unwrap_or(0.0);
                        let reserved_sell_qty: f64 = player
                            .pending_orders
                            .iter()
                            .filter(|order| {
                                order.side == Side::Sell.as_fix_str()
                                    && order.symbol.eq_ignore_ascii_case(&normalized_symbol)
                            })
                            .map(|order| order.qty)
                            .sum();

                        if let Err((required_qty, available_qty)) =
                            sell_check(owned_qty, reserved_sell_qty, qty)
                        {
                            self.reject_persisted(
                                username,
                                &idempotency_key,
                                WsEvent::FixMessage {
                                    label: format!("REJECTED ✕ [{}]", clord_id),
                                    body: format!(
                                        "Insufficient equity inventory for SELL {}: required {:.0}, available {:.0}.",
                                        normalized_symbol, required_qty, available_qty
                                    ),
                                    tag: "err".into(),
                                },
                                "Failed to persist SELL rejection response",
                            )
                            .await;
                            return;
                        }
                    }
                }
            }
        }

        // Record the order in the player's pending list.
        // Token balance is updated only on transaction (execution reports).
        let pending_order_added = self
            .players
            .lock()
            .await
            .add_pending_order(
                username,
                PendingOrder {
                    cl_ord_id: clord_id.clone(),
                    symbol: symbol.clone(),
                    side: side.as_fix_str().to_string(),
                    qty,
                    price,
                },
            )
            .await;

        if !pending_order_added {
            self.reject_persisted(
                username,
                &idempotency_key,
                WsEvent::FixMessage {
                    label: format!("REJECTED ✕ [{}]", clord_id),
                    body: "Unable to record pending order.".into(),
                    tag: "err".into(),
                },
                "Failed to persist pending-order rejection response",
            )
            .await;
            return;
        }

        self.idempotency_keys
            .lock()
            .unwrap()
            .insert(clord_id.clone(), idempotency_key.clone());

        // Track the order event for metrics and latency
        self.metrics
            .order_events
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let order_elapsed_ms = order_start_time.elapsed().as_millis() as u64;
        if let Ok(mut samples) = self.metrics.order_latency_ms.lock() {
            samples.push(order_elapsed_ms);
        }

        let fix_bytes = build_new_order_single(
            &sender_id,
            &target_id,
            &symbol,
            side.as_fix(),
            qty,
            price,
            &clord_id,
        );

        tracing::debug!(
            "[{}] Built FIX message for browser order, injecting into FIX engine...",
            utils::market_name()
        );
        let sent_event = WsEvent::FixMessage {
            label: format!(
                "SENT ▶  ({} {} {} @ {})",
                side.label(),
                qty as u32,
                symbol,
                price
            ),
            body: pretty_fix(&fix_bytes),
            tag: "send".into(),
        };
        // Log it to the browser as a SENT message
        self.events.publish_to(username, sent_event);

        match self
            .sessions
            .send_fix(username, &fix_bytes, &self.session_deps)
            .await
        {
            Ok(_) => {
                tracing::info!(
                    "[{}] FIX order sent for '{}': {}",
                    utils::market_name(),
                    username,
                    pretty_fix(&fix_bytes)
                );
            }
            Err(e) => {
                tracing::error!(
                    "[{}] Failed to send FIX order for '{}': {}",
                    utils::market_name(),
                    username,
                    e
                );
                self.players
                    .lock()
                    .await
                    .remove_pending_order(username, &clord_id)
                    .await;
                self.idempotency_keys.lock().unwrap().remove(&clord_id);
                self.reject_persisted(
                    username,
                    &idempotency_key,
                    WsEvent::FixMessage {
                        label: "ERROR".into(),
                        body: format!("Failed to send FIX order: {}", e),
                        tag: "error".into(),
                    },
                    "Failed to persist failed idempotency response",
                )
                .await;
            }
        }
        tracing::debug!("[{}] Browser order injected into FIX engine", utils::market_name());
    }

    /// Cancel `clord_id` for `username`: drop the pending order (the token
    /// balance only changes on execution), announce `CANCEL ✕` and inject the
    /// FIX OrderCancelRequest. A symbol is optional and defaults to `AAPL`.
    pub async fn cancel(&self, clord_id: &str, symbol: Option<&str>, qty: Option<f64>, username: &str) {
        let symbol = normalize_symbol(&symbol.unwrap_or("AAPL"));
        if !self.supported_symbols.contains(&symbol) {
            self.events.publish_to(username, WsEvent::FixMessage {
                label: format!("REJECTED ✕ [{}]", clord_id),
                body: format!("Unsupported symbol '{}'.", symbol),
                tag: "err".into(),
            });
            return;
        }
        let qty = qty.unwrap_or(0.0);

        // Drop the pending order. Token balance is not changed on cancel.
        self.players
            .lock()
            .await
            .remove_pending_order(username, clord_id)
            .await;

        // Track the cancel order event for metrics
        self.metrics
            .cancel_orders
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let fix_bytes = build_order_cancel_request(username, "SERVER1", clord_id, &symbol, qty);

        tracing::info!("[{}] Browser cancel: {}", utils::market_name(), clord_id);
        self.events.publish_to(username, WsEvent::FixMessage {
            label: format!("CANCEL ✕ ({})", clord_id),
            body: pretty_fix(&fix_bytes),
            tag: "send".into(),
        });

        match self
            .sessions
            .send_fix(username, &fix_bytes, &self.session_deps)
            .await
        {
            Ok(_) => {
                tracing::info!(
                    "[{}] FIX cancel sent for '{}': {}",
                    utils::market_name(),
                    username,
                    pretty_fix(&fix_bytes)
                );
            }
            Err(e) => {
                tracing::error!(
                    "[{}] Failed to send FIX cancel for '{}': {}",
                    utils::market_name(),
                    username,
                    e
                );
                self.events.publish_to(username, WsEvent::FixMessage {
                    label: "ERROR".into(),
                    body: format!("Failed to send FIX cancel: {}", e),
                    tag: "error".into(),
                });
            }
        }
    }

    /// Persist `event` as the `failed` response of `idempotency_key`, then send it
    /// to `username` only.
    /// `persist_error` is the log text used when the persist fails.
    async fn reject_persisted(&self, username: &str, idempotency_key: &str, event: WsEvent, persist_error: &str) {
        let response = serde_json::to_value(&event).unwrap();
        if let Err(e) = self
            .idempotency
            .store_response(idempotency_key, "failed", response)
            .await
        {
            tracing::error!(
                "[{}] {}: {}",
                utils::market_name(),
                persist_error,
                e
            );
        }
        self.events.publish_to(username, event);
    }

    // ── Test accessors ──

    #[cfg(test)]
    pub(crate) fn session_deps(&self) -> &SessionDeps {
        &self.session_deps
    }


    #[cfg(test)]
    pub(crate) fn events(&self) -> &EventBus {
        &self.events
    }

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

    /// Everything published since `subscribe`, in publication order, as
    /// `(envelope recipient, event)`: `None` is a broadcast, `Some(user)` went
    /// to that user's channel only.
    pub(crate) fn drain(
        rx: &mut broadcast::Receiver<BusEvent>,
        targeted: &mut broadcast::Receiver<BusEvent>,
    ) -> Vec<(Option<String>, WsEvent)> {
        let mut all: Vec<BusEvent> = Vec::new();
        all.extend(rx.try_recv().into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())));
        all.extend(targeted.try_recv().into_iter().chain(std::iter::from_fn(|| targeted.try_recv().ok())));
        all.sort_by(|a, b| a.published_at.cmp(&b.published_at));
        all.into_iter().map(|e| (e.recipient, e.event)).collect()
    }

    /// The events alone, as JSON, for comparing against expected bodies.
    pub(crate) fn json(events: &[(Option<String>, WsEvent)]) -> Vec<serde_json::Value> {
        events.iter().map(|(_, e)| serde_json::to_value(e).unwrap()).collect()
    }

    /// The envelope recipients, in order.
    pub(crate) fn recipients(events: &[(Option<String>, WsEvent)]) -> Vec<Option<&str>> {
        events.iter().map(|(r, _)| r.as_deref()).collect()
    }

    /// A `fix_message` body as the browser sees it: no recipient key.
    pub(crate) fn fix_message(label: &str, body: &str, tag: &str) -> serde_json::Value {
        serde_json::json!({"type":"fix_message","label":label,"body":body,"tag":tag})
    }

    /// The envelope recipient every event of a user's own lifecycle carries.
    pub(crate) const ALICE: Option<&str> = Some("alice");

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
        let delivered = drain(&mut rx, &mut targeted);
        assert_eq!(recipients(&delivered), vec![ALICE]);
        assert_eq!(
            json(&delivered),
            vec![fix_message("◀ EXEC REPORT (8)", &crate::trading::display::pretty_fix_for_display(&report.fix_data[..report.fix_len as usize]), "feed")]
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
        assert_eq!(record.response, Some(serde_json::to_value(&events[0].1).unwrap()));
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
        assert!(matches!(&events[0].1, WsEvent::Trades { trades } if trades.len() == 1 && trades[0].quantity == 6.0 && trades[0].price == 100.5 && trades[0].id == 1));
        assert!(matches!(&events[1].1, WsEvent::FixMessage { .. }));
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
        assert!(matches!(&events[0], (Some(r), WsEvent::FixMessage { tag, .. }) if tag == "feed" && r == "alice"));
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
            for (_, event) in drain(&mut rx, &mut targeted) {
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
        let books = events.iter().filter(|(_, e)| matches!(e, WsEvent::OrderBook { .. })).count();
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

#[cfg(test)]
mod submit_tests {
    use super::execution_tests::*;
    use super::*;
    use crate::clients::player::FakePlayerService;
    use serde_json::json;

    pub(super)     fn order(clord_id: &str, symbol: &str, side: Side, qty: f64, price: f64) -> NewOrder {
        NewOrder {
            clord_id: clord_id.into(),
            symbol: symbol.into(),
            qty,
            price,
            side,
            sender: None,
            target: None,
        }
    }

    fn rejection(clord_id: &str, body: &str) -> serde_json::Value {
        fix_message(&format!("REJECTED ✕ [{clord_id}]"), body, "err")
    }

    fn error(body: &str, tag: &str) -> serde_json::Value {
        fix_message("ERROR", body, tag)
    }

    fn sent(side: &str, qty: u32, symbol: &str, price: f64) -> String {
        format!("SENT ▶  ({side} {qty} {symbol} @ {price})")
    }

    /// Submit `order` as alice and return everything published, in order, as
    /// `(envelope recipient, event)` pairs.
    async fn submit(rig: &Rig, order: NewOrder) -> Vec<(Option<String>, WsEvent)> {
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.submit(order, "alice", false).await;
        drain(&mut rx, &mut targeted)
    }

    #[tokio::test]
    async fn a_new_buy_order_is_recorded_announced_and_sent() {
        let rig = new_rig();
        // 5 × 100.5 = 502.5 tokens, within alice's 1000.
        let events = submit(&rig, order("C1", " aapl ", Side::Buy, 5.0, 100.5)).await;
        assert_eq!(json(&events).len(), 1);
        assert_eq!(json(&events)[0]["label"], json!(sent("BUY", 5, "AAPL", 100.5)));
        assert_eq!(json(&events)[0]["tag"], json!("send"));
        let added = rig.players.pending_added();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].0, "alice");
        assert_eq!(added[0].1.symbol, "AAPL");
        assert_eq!(added[0].1.side, "1".to_string(), "the player service still receives the FIX string");
        assert!(rig.trading.idempotency_key_for_test("C1").is_some());
        let bytes = rig.fix_rx.try_recv().unwrap();
        let text = String::from_utf8_lossy(&bytes.data[..bytes.len as usize]).to_string();
        assert!(text.contains("\u{01}35=D\u{01}"), "{text}");
        assert!(text.contains("\u{01}11=C1\u{01}"), "{text}");
        assert!(text.contains("\u{01}54=1\u{01}"), "{text}");
        assert!(text.contains("\u{01}55=AAPL\u{01}"), "{text}");
        assert!(bytes.resp_queue.is_some());
        assert_eq!(rig.metrics.order_events.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(rig.metrics.order_latency_ms.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_new_sell_order_is_labelled_sell_and_sent_with_side_two() {
        let rig = new_rig();
        rig.players.clone().with_holding("MSFT", 10.0);
        let events = submit(&rig, order("C2", "MSFT", Side::Sell, 3.0, 200.0)).await;
        assert_eq!(json(&events)[0]["label"], json!(sent("SELL", 3, "MSFT", 200.0)));
        let bytes = rig.fix_rx.try_recv().unwrap();
        let text = String::from_utf8_lossy(&bytes.data[..bytes.len as usize]).to_string();
        assert!(text.contains("\u{01}54=2\u{01}"), "{text}");
    }

    #[tokio::test]
    async fn resubmitting_a_completed_order_replays_its_stored_response() {
        let rig = new_rig();
        submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 100.0)).await;
        let key = rig.trading.idempotency_key_for_test("C1").unwrap();
        let stored = fix_message("◀ EXEC REPORT (8)", "8=FIX.4.2", "feed");
        rig.store.store_response(&key, "completed", stored.clone()).await.unwrap();
        assert!(rig.fix_rx.try_recv().is_ok());

        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 100.0)).await;
        assert_eq!(json(&events), vec![stored]);
        assert_eq!(recipients(&events), vec![ALICE], "the replay goes to the requester only");
        assert_eq!(rig.players.pending_added().len(), 1, "no second pending order");
        assert!(rig.fix_rx.try_recv().is_err(), "nothing sent to the engine");
    }

    #[tokio::test]
    async fn resubmitting_with_a_different_payload_is_rejected_and_stored() {
        let rig = new_rig();
        submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 100.0)).await;
        assert!(rig.fix_rx.try_recv().is_ok());
        let key = rig.trading.idempotency_key_for_test("C1").unwrap();

        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 101.0)).await;
        let expected = rejection("C1", "Idempotency key reused with a different order payload.");
        assert_eq!(json(&events), vec![expected.clone()]);
        let record = rig.store.record(&key).unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.response, Some(expected));
        assert_eq!(rig.players.pending_added().len(), 1);
        assert!(rig.fix_rx.try_recv().is_err(), "nothing sent to the engine");
    }

    #[tokio::test]
    async fn a_processing_claim_publishes_in_progress() {
        let rig = new_rig();
        let hash = order_request_hash("alice", "C1", "AAPL", "1", 10.0, 100.0, "SERVER1");
        rig.store.claim(&order_idempotency_key("alice", "C1"), Some(&hash)).await.unwrap();

        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 100.0)).await;
        assert_eq!(
            json(&events),
            vec![fix_message("IN PROGRESS [C1]", "Order is already being processed.", "info")]
        );
        assert!(rig.players.pending_added().is_empty());
        assert!(rig.fix_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_failed_claim_publishes_the_error_and_does_nothing_else() {
        let rig = new_rig();
        rig.store.fail_claims(true);
        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 100.0)).await;
        assert_eq!(json(&events), vec![error("Unable to reserve idempotency key.", "err")]);
        assert_eq!(rig.players.state_fetches(), 0);
        assert!(rig.players.pending_added().is_empty());
        assert!(rig.fix_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_buy_beyond_the_tokens_is_rejected_stored_and_not_recorded() {
        let rig = new_rig();
        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 100.0, 100.0)).await;
        let expected = rejection("C1", "Insufficient tokens for BUY order: required 10000.00, available 1000.00.");
        assert_eq!(json(&events), vec![expected.clone()]);
        // A rejection never enters the order → key map; the store still has it.
        assert!(rig.trading.idempotency_key_for_test("C1").is_none());
        let record = rig.store.record(&order_idempotency_key("alice", "C1")).unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.response, Some(expected));
        assert!(rig.players.pending_added().is_empty());
        assert!(rig.fix_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn reserved_pending_buys_count_against_the_available_tokens() {
        let rig = new_rig();
        rig.players.clone().with_pending_order(players::players::PendingOrder {
            cl_ord_id: "C0".into(),
            symbol: "MSFT".into(),
            side: Side::Buy.as_fix().to_string(),
            qty: 5.0,
            price: 100.0,
        });
        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 10.0, 99.0)).await;
        assert_eq!(
            json(&events),
            vec![rejection("C1", "Insufficient tokens for BUY order: required 990.00, available 500.00.")]
        );
    }

    #[tokio::test]
    async fn a_sell_beyond_the_holdings_is_rejected_but_an_admin_may_sell() {
        let rig = new_rig();
        rig.players.clone().with_holding("AAPL", 5.0);
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.submit(order("C1", "AAPL", Side::Sell, 10.0, 100.0), "alice", false).await;
        let expected = rejection("C1", "Insufficient equity inventory for SELL AAPL: required 10, available 5.");
        assert_eq!(json(&drain(&mut rx, &mut targeted)), vec![expected.clone()]);
        assert!(rig.players.pending_added().is_empty());
        assert!(rig.fix_rx.try_recv().is_err());

        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.submit(order("C2", "AAPL", Side::Sell, 10.0, 100.0), "alice", true).await;
        let events = drain(&mut rx, &mut targeted);
        assert_eq!(json(&events)[0]["label"], json!(sent("SELL", 10, "AAPL", 100.0)));
        assert_eq!(rig.players.pending_added().len(), 1);
        assert!(rig.fix_rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn a_sell_within_the_holdings_is_accepted() {
        let rig = new_rig();
        rig.players.clone().with_holding("AAPL", 10.0);
        let events = submit(&rig, order("C1", "AAPL", Side::Sell, 4.0, 100.0)).await;
        assert_eq!(json(&events)[0]["label"], json!(sent("SELL", 4, "AAPL", 100.0)));
    }

    #[tokio::test]
    async fn an_unsupported_symbol_is_rejected_before_any_idempotency_claim() {
        let rig = new_rig();
        let events = submit(&rig, order("C1", "TSLA", Side::Buy, 1.0, 1.0)).await;
        assert_eq!(json(&events), vec![rejection("C1", "Unsupported symbol 'TSLA'.")]);
        assert!(rig.store.record(&order_idempotency_key("alice", "C1")).is_none(), "no key claimed");
        assert!(rig.players.pending_added().is_empty());
        assert!(rig.fix_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn when_the_pending_order_cannot_be_recorded_the_order_is_rejected_and_stored() {
        let rig = new_rig();
        rig.players.clone().with_add_pending_ok(false);
        let events = submit(&rig, order("C1", "AAPL", Side::Buy, 1.0, 1.0)).await;
        let expected = rejection("C1", "Unable to record pending order.");
        assert_eq!(json(&events), vec![expected.clone()]);
        assert!(rig.trading.idempotency_key_for_test("C1").is_none(), "not in the map");
        let record = rig.store.record(&order_idempotency_key("alice", "C1")).unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.response, Some(expected));
        assert!(rig.fix_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_failed_send_rolls_back_the_pending_order_and_the_map_entry() {
        let (fix_tx, fix_rx) = crossbeam_channel::unbounded();
        drop(fix_rx);
        let players = FakePlayerService::with_player("alice", 1_000.0);
        let store = Arc::new(crate::trading::idempotency::InMemoryIdempotencyStore::new());
        let bus = EventBus::new();
        let metrics: Arc<Metrics> = Arc::new(MarketMetrics::new());
        let trading = Trading::new_cyclic(
            Arc::new(tokio::sync::Mutex::new(players.clone())),
            store.clone(),
            FIXSessionManager::new(Arc::new(fix_tx)),
            Arc::new(MarketView::new()),
            bus.clone(),
            metrics.clone(),
            HashSet::from(["AAPL".to_string()]),
        );
        let (mut rx, mut targeted) = subscribe(&bus, "alice");
        trading.submit(order("C1", "AAPL", Side::Buy, 1.0, 1.0), "alice", false).await;
        let events = json(&drain(&mut rx, &mut targeted));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["label"], json!(sent("BUY", 1, "AAPL", 1.0)));
        assert_eq!(events[1], error("Failed to send FIX order: FIX engine queue disconnected", "error"));
        assert_eq!(players.pending_removed(), vec![("alice".to_string(), "C1".to_string())]);
        assert!(trading.idempotency_key_for_test("C1").is_none());
        let record = store.record(&order_idempotency_key("alice", "C1")).unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.response, Some(events[1].clone()));
    }

    // ── cancel ──

    async fn cancel(rig: &Rig, clord_id: &str, symbol: Option<&str>, qty: Option<f64>) -> Vec<(Option<String>, WsEvent)> {
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        rig.trading.cancel(clord_id, symbol, qty, "alice").await;
        drain(&mut rx, &mut targeted)
    }

    #[tokio::test]
    async fn cancel_removes_the_pending_order_announces_it_and_sends_a_cancel_request() {
        let rig = new_rig();
        submit(&rig, order("C1", "MSFT", Side::Buy, 1.0, 1.0)).await;
        assert!(rig.fix_rx.try_recv().is_ok());
        let events = cancel(&rig, "C1", Some("msft"), Some(0.0)).await;
        assert_eq!(json(&events).len(), 1);
        assert_eq!(json(&events)[0]["label"], json!("CANCEL ✕ (C1)"));
        assert_eq!(json(&events)[0]["tag"], json!("send"));
        assert_eq!(rig.players.pending_removed(), vec![("alice".to_string(), "C1".to_string())]);
        assert_eq!(rig.metrics.cancel_orders.load(std::sync::atomic::Ordering::Relaxed), 1);
        let bytes = rig.fix_rx.try_recv().unwrap();
        let text = String::from_utf8_lossy(&bytes.data[..bytes.len as usize]).to_string();
        assert!(text.contains("\u{01}35=F\u{01}"), "{text}");
        assert!(text.contains("\u{01}41=C1\u{01}"), "{text}");
        assert!(text.contains("\u{01}55=MSFT\u{01}"), "{text}");
    }

    #[tokio::test]
    async fn cancel_without_a_symbol_defaults_to_aapl() {
        let rig = new_rig();
        let events = cancel(&rig, "C1", None, None).await;
        assert_eq!(json(&events)[0]["label"], json!("CANCEL ✕ (C1)"));
        let bytes = rig.fix_rx.try_recv().unwrap();
        let text = String::from_utf8_lossy(&bytes.data[..bytes.len as usize]).to_string();
        assert!(text.contains("\u{01}55=AAPL\u{01}"), "{text}");
    }

    #[tokio::test]
    async fn cancel_of_an_unsupported_symbol_is_rejected() {
        let rig = new_rig();
        let events = cancel(&rig, "C1", Some("TSLA"), None).await;
        assert_eq!(json(&events), vec![rejection("C1", "Unsupported symbol 'TSLA'.")]);
        assert!(rig.players.pending_removed().is_empty());
        assert!(rig.fix_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_failed_cancel_send_publishes_the_error() {
        let (fix_tx, fix_rx) = crossbeam_channel::unbounded();
        drop(fix_rx);
        let trading = Trading::new_cyclic(
            Arc::new(tokio::sync::Mutex::new(FakePlayerService::with_player("alice", 1_000.0))),
            Arc::new(crate::trading::idempotency::InMemoryIdempotencyStore::new()),
            FIXSessionManager::new(Arc::new(fix_tx)),
            Arc::new(MarketView::new()),
            EventBus::new(),
            Arc::new(MarketMetrics::new()),
            HashSet::from(["AAPL".to_string()]),
        );
        let (mut rx, mut targeted) = subscribe(trading_events(&trading), "alice");
        trading.cancel("C1", Some("AAPL"), None, "alice").await;
        let events = json(&drain(&mut rx, &mut targeted));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["label"], json!("CANCEL ✕ (C1)"));
        assert_eq!(events[1], error("Failed to send FIX cancel: FIX engine queue disconnected", "error"));
    }

    fn trading_events(trading: &Arc<TestTrading>) -> &EventBus {
        trading.events()
    }
}

#[cfg(test)]
mod side_tests {
    use super::Side;

    #[test]
    fn only_the_fix_values_are_sides() {
        assert_eq!(Side::from_wire("1"), Some(Side::Buy));
        assert_eq!(Side::from_wire("2"), Some(Side::Sell));
        for bad in ["", "0", "3", "BUY", "sell", " 1", "1 ", "11"] {
            assert_eq!(Side::from_wire(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn fix_values_and_labels() {
        assert_eq!((Side::Buy.as_fix(), Side::Buy.as_fix_str(), Side::Buy.label()), (1, "1", "BUY"));
        assert_eq!((Side::Sell.as_fix(), Side::Sell.as_fix_str(), Side::Sell.label()), (2, "2", "SELL"));
    }
}

#[cfg(test)]
mod envelope_tests {
    use super::execution_tests::{drain, exec_report, json, new_rig, recipients, subscribe, ALICE};
    use super::*;
    use serde_json::json;

    /// Bob is connected too: the broadcasts reach him, alice's own messages do not.
    #[tokio::test]
    async fn targeted_events_reach_only_their_recipient_and_broadcasts_reach_everyone() {
        let rig = new_rig();
        let (mut alice_rx, mut alice_targeted) = subscribe(&rig.bus, "alice");
        let (mut bob_rx, mut bob_targeted) = subscribe(&rig.bus, "bob");

        rig.trading.submit(submit_tests::order("C1", "AAPL", Side::Buy, 1.0, 100.0), "alice", false).await;
        let sent = drain(&mut alice_rx, &mut alice_targeted);
        assert_eq!(recipients(&sent), vec![ALICE]);
        assert_eq!(json(&sent)[0]["label"], json!("SENT ▶  (BUY 1 AAPL @ 100)"));
        assert!(json(&sent)[0].get("recipient").is_none(), "no recipient on the wire");
        assert!(drain(&mut bob_rx, &mut bob_targeted).is_empty(), "bob sees nothing of alice's order");

        // An aggressor fill: the trade tape is a broadcast, the report is alice's.
        rig.trading.on_execution(&exec_report(1, 2, 1, 100.0, 1.0, 0.0, true), "alice").await;
        let alice_got = drain(&mut alice_rx, &mut alice_targeted);
        assert_eq!(recipients(&alice_got), vec![None, ALICE]);
        assert!(matches!(alice_got[0].1, WsEvent::Trades { .. }));
        assert!(matches!(alice_got[1].1, WsEvent::FixMessage { .. }));

        let bob_got = drain(&mut bob_rx, &mut bob_targeted);
        assert_eq!(recipients(&bob_got), vec![None], "bob gets the trade, not the report");
        assert!(matches!(bob_got[0].1, WsEvent::Trades { .. }));
    }

    #[tokio::test]
    async fn publishing_to_a_user_without_a_socket_is_a_no_op() {
        let rig = new_rig();
        let (mut rx, mut targeted) = subscribe(&rig.bus, "alice");
        assert_eq!(rig.bus.publish_to("nobody", WsEvent::Status { connected: true }), 0);
        assert_eq!(rig.bus.publish_to("alice", WsEvent::Status { connected: true }), 1);
        assert_eq!(rig.bus.publish(WsEvent::Status { connected: false }), 1);
        let events = drain(&mut rx, &mut targeted);
        assert_eq!(recipients(&events), vec![ALICE, None]);
        assert_eq!(json(&events), vec![serde_json::json!({"type":"status","connected":true}), serde_json::json!({"type":"status","connected":false})]);
    }
}

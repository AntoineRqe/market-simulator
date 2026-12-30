/// Persistent per-player FIX TCP session manager.
///
/// The background reader task lives independently of any WebSocket connection:
/// it continuously applies execution reports via gRPC to the player service
/// even when the browser is offline, and publishes them to the event bus for
/// display when the browser reconnects.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::TrySendError;
use fix::engine::FixRawMsg;
use sqlx::PgPool;
use tokio::sync::mpsc;
use types::consts::RB_SIZE;
use types::ExecutionReportMessage;

use crate::market_view::{MarketView, ORDERBOOK_FLUSH_INTERVAL_MS, OrderBookDebouncer, publish_dirty_order_books};
use crate::clients::player::PlayerClient;
use crate::server::Metrics;
use crate::dto::ws::{TradeView, WsEvent};
use crate::state::EventBus;
use crate::trading::display::{classify_fix_msg, pretty_fix_for_display};
use utils::market_name;

// ── Session ───────────────────────────────────────────────────────────────────

pub struct FIXSession {
    /// Per-player response channel used by FIX outbound engine routing.
    pub response_tx: mpsc::Sender<ExecutionReportMessage<RB_SIZE>>,
    /// Set to `true` to tear down the session (e.g. on server shutdown).
    pub stop: Arc<AtomicBool>,
}

// ── Manager ───────────────────────────────────────────────────────────────────

/// Thread-safe registry of live FIX sessions, keyed by username.
#[derive(Clone)]
pub struct FIXSessionManager {
    fix_tx: Arc<crossbeam_channel::Sender<FixRawMsg<RB_SIZE>>>,
    inner: Arc<Mutex<HashMap<String, FIXSession>>>,
}

impl FIXSessionManager {
    pub fn new(fix_tx: Arc<crossbeam_channel::Sender<FixRawMsg<RB_SIZE>>>) -> Self {
        FIXSessionManager {
            fix_tx,
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Return (or create) the per-player FIX response channel.
    ///
    /// The background reader task is spawned automatically and handles:
    ///
    /// - Calling `player_client.apply_fix_execution_report()` via gRPC for every
    ///   execution report received, regardless of WebSocket state.
    /// - Publishing every received message to the event bus so connected
    ///   browser clients can display it.
    /// - Updating the backend order book from ExecutionReport fields.
    ///
    /// This no longer creates a TCP socket; backend injects FIX directly via channel.
    pub fn get_or_create_session(
        &self,
        username: &str,
        player_client: Arc<tokio::sync::Mutex<PlayerClient>>,
        market_db_pool: PgPool,
        idempotency_keys: Arc<Mutex<HashMap<String, String>>>,
        bus: &EventBus,
        metrics: Arc<Metrics>,
        market_view: Arc<MarketView>,
    ) -> mpsc::Sender<ExecutionReportMessage<RB_SIZE>> {
        let mut sessions = self.inner.lock().unwrap();
        // Cache sessions by both username and market to prevent cross-market session reuse
        let session_key = format!("{}:{}", username, market_name());

        if let Some(session) = sessions.get(&session_key) {
            tracing::debug!(
                "[{}] Reusing existing FIX session for '{username}'",
                market_name()
            );
            return session.response_tx.clone();
        }

        let (response_tx, mut response_rx) = mpsc::channel::<ExecutionReportMessage<RB_SIZE>>(1024);
        let stop = Arc::new(AtomicBool::new(false));
        // Session cache key includes market to avoid cross-market session reuse
        let session_key = format!("{}:{}", username, market_name());

        {
            let username = username.to_string();
            let stop_flag = Arc::clone(&stop);
            let player_client = player_client.clone();
            let bus = bus.clone();
            let sessions_ref = Arc::clone(&self.inner);
            let metrics = Arc::clone(&metrics);
            let market_view = market_view.clone();
            let market_db_pool = market_db_pool.clone();
            let idempotency_keys = Arc::clone(&idempotency_keys);
            let session_key = session_key.clone();

            // Spawn the background reader task for this session.
            tokio::spawn(async move {
                let mut debouncer = OrderBookDebouncer::default();
                let mut order_book_flush_tick =
                    tokio::time::interval(Duration::from_millis(ORDERBOOK_FLUSH_INTERVAL_MS));
                order_book_flush_tick
                    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                tracing::info!(
                    "[{}] FIX session reader started for '{username}'",
                    market_name()
                );

                while !stop_flag.load(Ordering::Relaxed) {
                    tokio::select! {
                        maybe_msg = response_rx.recv() => match maybe_msg {
                            Some(exec_msg) => {
                                let exec_start_time = std::time::Instant::now();
                                let exec_data = &exec_msg.exec_report_data;

                                // Reconstruct raw FIX bytes for gRPC call (client display)
                                let raw_msg = exec_msg.fix_data[..exec_msg.fix_len as usize].to_vec();
                                let body = pretty_fix_for_display(&raw_msg);

                                // Apply execution report via gRPC to player service
                                let mut client = player_client.lock().await;
                                if let Err(e) =
                                    client.apply_fix_execution_report(&username, &body).await
                                {
                                    tracing::error!(
                                        "[{}] FIX execution report failed for username='{username}' | error='{e}' | full_fix_msg='{body}'",
                                        market_name()
                                    );
                                    // Also log at debug level with structured format for easier parsing
                                    tracing::debug!(
                                        "[{}] execution_report_error: username='{}', error='{}', msg_len={}, first_100_chars='{}'",
                                        market_name(),
                                        username,
                                        e,
                                        body.len(),
                                        body.chars().take(100).collect::<String>()
                                    );
                                }
                                drop(client); // Release lock before publishing

                                // Persist the latest FIX response for idempotent replays.
                                let cl_ord_id = exec_data.cl_ord_id.clone();
                                let response_event = WsEvent::FixMessage {
                                    label: classify_fix_msg(&raw_msg),
                                    body: body.clone(),
                                    tag: "feed".into(),
                                    recipient: Some(username.clone()),
                                };
                                let idempotency_key = {
                                    let map = idempotency_keys.lock().unwrap();
                                    map.get(&cl_ord_id).cloned()
                                };
                                if let Some(idempotency_key) = idempotency_key {
                                    if let Err(e) = db::update_idempotency_key_response(
                                        &market_db_pool,
                                        &idempotency_key,
                                        "completed",
                                        serde_json::to_value(&response_event).unwrap(),
                                    )
                                    .await
                                    {
                                        tracing::error!(
                                            "[{}] Failed to persist FIX response for idempotency: {}",
                                            market_name(),
                                            e
                                        );
                                    }
                                    if is_terminal_ord_status(exec_data.ord_status) {
                                        let mut map = idempotency_keys.lock().unwrap();
                                        map.remove(&cl_ord_id);
                                    }
                                }

                                // Update backend order book from per-message parsed exec_data.
                                market_view.update_from_exec_report(exec_data);

                                // Mark symbol dirty; snapshots are coalesced and flushed on tick.
                                debouncer.mark_dirty(&exec_data.symbol);

                                // Track execution latency
                                let exec_elapsed_ms = exec_start_time.elapsed().as_millis() as u64;
                                if let Ok(mut samples) = metrics.execution_latency_ms.lock() {
                                    samples.push(exec_elapsed_ms);
                                }

                                // Publish trade tape only for aggressor (taker) exec reports.
                                if exec_data.is_aggressor
                                    && (exec_data.ord_status == 1 || exec_data.ord_status == 2)
                                {
                                    metrics
                                        .trades
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                                    let trade_qty = (exec_data.qty - exec_data.leaves_qty).max(0.0);
                                    let trade_price = exec_data.price;

                                    if !(trade_price.is_finite()
                                        && trade_price > 0.0
                                        && trade_qty.is_finite()
                                        && trade_qty > 0.0)
                                    {
                                        tracing::debug!(
                                            "[{}] Skipping trade event: invalid LastPx/LastQty for cl_ord_id={}",
                                            market_name(),
                                            exec_data.cl_ord_id
                                        );
                                        continue;
                                    }

                                    let trade_view = TradeView {
                                        id: exec_data.order_id,
                                        symbol: exec_data.symbol.clone(),
                                        price: trade_price,
                                        quantity: trade_qty,
                                        cl_ord_id: exec_data.cl_ord_id.clone(),
                                    };
                                    market_view.record_trade(trade_view.clone());
                                    bus.publish(WsEvent::Trades {
                                        trades: vec![trade_view],
                                    });
                                }

                                // Broadcast so connected browser clients can display it.
                                bus.publish(response_event);
                            },
                            None => {
                                tracing::info!(
                                    "[{}] FIX session channel closed for '{username}'",
                                    market_name()
                                );
                                break;
                            }
                        },
                        _ = order_book_flush_tick.tick() => {
                            publish_dirty_order_books(&mut debouncer, &market_view, &bus);
                        }
                    }
                }

                // Flush any pending snapshots before exiting the session reader.
                publish_dirty_order_books(&mut debouncer, &market_view, &bus);

                sessions_ref.lock().unwrap().remove(&session_key);
                tracing::debug!(
                    "[{}] FIX session reader exited for '{username}'",
                    market_name()
                );
            });
        }

        tracing::info!(
            "[{}] New FIX session created for '{username}'",
            market_name()
        );
        sessions.insert(
            session_key,
            FIXSession {
                response_tx: response_tx.clone(),
                stop,
            },
        );
        response_tx
    }

    pub async fn send_fix(
        &self,
        username: &str,
        bytes: &[u8],
        player_client: Arc<tokio::sync::Mutex<PlayerClient>>,
        market_db_pool: PgPool,
        idempotency_keys: Arc<Mutex<HashMap<String, String>>>,
        bus: &EventBus,
        metrics: Arc<Metrics>,
        market_view: Arc<MarketView>,
    ) -> Result<(), String> {
        if bytes.len() > RB_SIZE {
            return Err(format!(
                "FIX message too large: {} bytes (max {})",
                bytes.len(),
                RB_SIZE
            ));
        }

        let response_tx = self.get_or_create_session(
            username,
            player_client,
            market_db_pool,
            idempotency_keys,
            bus,
            metrics,
            market_view,
        );

        let mut pending = FixRawMsg::<RB_SIZE>::new(bytes, Some(response_tx));
        loop {
            match self.fix_tx.try_send(pending) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    return Err("FIX engine queue disconnected".to_string());
                }
                Err(TrySendError::Full(returned)) => {
                    pending = returned;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }
    }

    /// Gracefully tear down all active sessions (called on server shutdown).
    pub fn shutdown_all(&self) {
        let sessions = self.inner.lock().unwrap();
        for (username, session) in sessions.iter() {
            session.stop.store(true, Ordering::Relaxed);
            tracing::debug!(
                "[{}] FIX session shutdown requested for '{username}'",
                market_name()
            );
        }
        // Drop the sessions, which will cause the async tasks to see stop flag and exit
        // The streams will be closed automatically when dropped
    }
}

fn is_terminal_ord_status(ord_status: u8) -> bool {
    matches!(ord_status, 2 | 3 | 4 | 8)
}

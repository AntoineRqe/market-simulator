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
use tokio::sync::mpsc;
use types::consts::RB_SIZE;
use types::ExecutionReportMessage;

use crate::market_view::{
    ORDERBOOK_FLUSH_INTERVAL_MS, MarketView, OrderBookDebouncer, publish_dirty_order_books,
};
use crate::state::EventBus;
use futures::future::BoxFuture;
use utils::market_name;

/// Processes one execution report for one user: `(username, report)`.
/// A boxed closure (not a third trait): only the players service, the idempotency
/// store and the token verifier get a trait. Built by `Trading::new_cyclic`.
pub type ReportHandler = Arc<
    dyn Fn(String, ExecutionReportMessage<RB_SIZE>) -> BoxFuture<'static, ()> + Send + Sync,
>;

/// What a session reader task needs besides the FIX response channel.
#[derive(Clone)]
pub struct SessionDeps {
    pub on_report: ReportHandler,
    pub market_view: Arc<MarketView>,
    pub events: EventBus,
}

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
    /// - Handing every execution report to the trading feature, which applies it
    ///   to the player's portfolio regardless of WebSocket state.
    /// - Publishing every received message to the event bus so connected
    ///   browser clients can display it.
    /// - Updating the backend order book from ExecutionReport fields.
    ///
    /// This no longer creates a TCP socket; backend injects FIX directly via channel.
    pub fn get_or_create_session(
        &self,
        username: &str,
        deps: &SessionDeps,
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
            let on_report = Arc::clone(&deps.on_report);
            let bus = deps.events.clone();
            let sessions_ref = Arc::clone(&self.inner);
            let market_view = deps.market_view.clone();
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
                                // Everything a report causes (player portfolio, idempotent
                                // replay, book update, metrics, trade tape) is decided by
                                // the trading feature; the session only forwards it.
                                let symbol = exec_msg.exec_report_data.symbol.clone();
                                (on_report)(username.clone(), exec_msg).await;

                                // Mark symbol dirty; snapshots are coalesced and flushed on tick.
                                debouncer.mark_dirty(&symbol);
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
        deps: &SessionDeps,
    ) -> Result<(), String> {
        if bytes.len() > RB_SIZE {
            return Err(format!(
                "FIX message too large: {} bytes (max {})",
                bytes.len(),
                RB_SIZE
            ));
        }

        let response_tx = self.get_or_create_session(username, deps);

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

use crate::auth::{require_admin, TokenVerifier};
use crate::trading::{NewOrder, Side};
use crate::http::server::{Services, Metrics};
use crate::dto::ws::{BrowserCommand, WsParams, WsEvent};
use crate::state::BusEvent;
use axum::{
    Extension,
    extract::{
        ConnectInfo, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::IntoResponse,
};
use futures::{sink::SinkExt, stream::StreamExt};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use utils::market_name;

const PLAYER_STATE_FEED_DEBOUNCE_MS: u64 = 75;

struct VisitorCounterGuard {
    counter: Arc<std::sync::atomic::AtomicUsize>,
    total_counter: Arc<std::sync::atomic::AtomicUsize>,
    bus: crate::state::EventBus,
}

impl Drop for VisitorCounterGuard {
    fn drop(&mut self) {
        let after = self
            .counter
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(1);
        let total = self
            .total_counter
            .load(std::sync::atomic::Ordering::Relaxed);
        self.bus.publish(WsEvent::VisitorCount {
            count: after,
            total_count: total,
        });
    }
}

fn is_expected_ws_disconnect(err_text: &str) -> bool {
    let text = err_text.to_ascii_lowercase();
    text.contains("without closing handshake")
        || text.contains("connection reset")
        || text.contains("broken pipe")
        || text.contains("connection closed")
}


/// WebSocket handler for incoming browser connections. Authenticates the token, sets up the FIX session, and enters a loop to handle messages in both directions.
/// Arguments:
/// - `ws`: The WebSocket upgrade request from Axum.
/// - `state`: Shared application state containing the event bus, player store, FIX session manager, and order book.
/// - `params`: Query parameters from the WebSocket connection URL, expected to contain `token` and `username` for authentication.
/// - `addr`: The client's socket address, used for logging and recording connection info in the player store.
/// Returns:
/// - An HTTP response that upgrades to a WebSocket connection if authentication succeeds, or an error
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Services>,
    Extension(metrics): Extension<Arc<Metrics>>,
    Query(params): Query<WsParams>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    let token = params.token.unwrap_or_default();
    let username = match params.username {
        Some(u) if !u.is_empty() => u,
        _ => return (StatusCode::UNAUTHORIZED, "Missing username parameter").into_response(),
    };

    if token.is_empty() {
        return (StatusCode::UNAUTHORIZED, "Missing token parameter").into_response();
    }

    ws.on_upgrade(move |socket| handle_socket(socket, state, metrics, username, token, addr))
}

/// Main loop for handling a WebSocket connection with a browser client. Listens for events from the FIX engine and messages from the browser, and routes them appropriately.
/// Arguments:
/// - `socket`: The WebSocket connection to the browser client.
/// - `state`: Shared application state containing the event bus, player store, FIX session manager, and order book.
/// - `username`: The authenticated username (sent by the browser after login).
/// - `token`: The bearer token from the Player Service (sent by the browser).
/// - `addr`: The client's socket address, used for logging and recording connection info in the player store.
async fn handle_socket(
    socket: WebSocket,
    state: Services,
    metrics: Arc<Metrics>,
    username: String,
    token: String,
    _addr: SocketAddr,
) {
    // Validate the token before proceeding (local JWT today; the verifier is
    // chosen at startup so an OIDC one can be added without touching this loop)
    let principal = match state.verifier.verify(&token).await {
        Ok(principal) => {
            // Verify that the token's username matches the query parameter username
            if principal.username != username {
                tracing::warn!(
                    "[{}] Token/username mismatch: token claims '{}' but got query param '{}'",
                    market_name(),
                    principal.username,
                    username
                );
                // Send error message and disconnect
                let mut sender = socket;
                let _ = sender
                    .send(Message::Text(
                        serde_json::to_string(&WsEvent::Status {
                            connected: false,
                            recipient: None,
                        })
                        .unwrap()
                        .into(),
                    ))
                    .await;
                return;
            }
            principal
        }
        Err(e) => {
            tracing::warn!("[{}] Invalid JWT token: {}", market_name(), e);
            // Send error message and disconnect
            let mut sender = socket;
            let _ = sender
                .send(Message::Text(
                    serde_json::to_string(&WsEvent::Status {
                        connected: false,
                        recipient: None,
                    })
                    .unwrap()
                    .into(),
                ))
                .await;
            return;
        }
    };

    // Split into sender and receiver so we can use both concurrently
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.bus.subscribe();
    let mut targeted_rx = state.bus.subscribe_targeted(&username);
    let ws_metrics = state.bus.metrics();
    // Same rule as before the verifier boundary: the token says admin, or the
    // (token-matched) username is `admin`, case-insensitively.
    let is_admin = principal.is_admin;

    let current_visitors = state
        .active_visitors
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .saturating_add(1);

    // TODO : Add latency by increasing hte counter in the upgrade loop, need to be moved on a cold path
    // Record the visit with the gRPC player service
    let all_time_visitors = state.player_client.lock().await.record_visit().await;
    // Sync the in-memory AtomicUsize with the newly persisted total
    state.total_visitors.store(
        all_time_visitors as usize,
        std::sync::atomic::Ordering::Relaxed,
    );

    // Publish the updated visitor count to all connected clients so they see the new count immediately.
    state.bus.publish(WsEvent::VisitorCount {
        count: current_visitors,
        total_count: all_time_visitors as usize,
    });

    let _visitor_guard = VisitorCounterGuard {
        counter: Arc::clone(&state.active_visitors),
        total_counter: Arc::clone(&state.total_visitors),
        bus: state.bus.clone(),
    };

    // Browser connected — tell this user that the FIX engine is ready.
    state.bus.publish(WsEvent::Status {
        connected: true,
        recipient: Some(username.clone()),
    });

    // Also send it directly to this socket immediately.
    // This keeps first-render UX deterministic even if targeted queue delivery is delayed.
    let status = serde_json::to_string(&WsEvent::Status {
        connected: true,
        recipient: None,
    })
    .unwrap();
    let _ = send_text_message(&mut sender, status.into(), ws_metrics.clone()).await;

    // Send the player's current state (tokens + pending orders) on every new connection.
    send_player_state(&mut sender, &state, &username, is_admin).await;

    // Send current order book state for all symbols
    send_order_book_snapshots(&mut sender, &state).await;

    // Send trades snapshot for price chart initialization
    send_trades_snapshot(&mut sender, &state).await;

    tracing::debug!("[{}] Browser WebSocket connected", market_name());
    let mut player_state_dirty = false;
    let mut player_state_flush_armed = false;
    let mut player_state_flush_sleep =
        Box::pin(tokio::time::sleep(std::time::Duration::from_secs(86_400)));

    loop {
        tokio::select! {
            // ── FIX engine → browser ─────────────────────────────────────
            result = rx.recv() => {
                match result {
                    Ok(bus_event) => {
                        if handle_bus_event(
                            bus_event,
                            &username,
                            &mut sender,
                            ws_metrics.as_ref(),
                            &mut player_state_dirty,
                            &mut player_state_flush_armed,
                            &mut player_state_flush_sleep,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("[{}] Browser lagged, dropped {n} events", market_name());
                        if let Some(metrics) = ws_metrics.as_ref() {
                            metrics
                                .websocket_lagged_events
                                .fetch_add(n as usize, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            // ── targeted events → browser ────────────────────────────────
            result = targeted_rx.recv() => {
                match result {
                    Ok(bus_event) => {
                        if handle_bus_event(
                            bus_event,
                            &username,
                            &mut sender,
                            ws_metrics.as_ref(),
                            &mut player_state_dirty,
                            &mut player_state_flush_armed,
                            &mut player_state_flush_sleep,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("[{}] Targeted browser stream lagged, dropped {n} events", market_name());
                        if let Some(metrics) = ws_metrics.as_ref() {
                            metrics
                                .websocket_lagged_events
                                .fetch_add(n as usize, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            // ── debounced player-state refresh (feed/command-triggered) ──
            _ = &mut player_state_flush_sleep, if player_state_flush_armed => {
                player_state_flush_armed = false;
                if player_state_dirty {
                    player_state_dirty = false;
                    send_player_state(&mut sender, &state, &username, is_admin).await;
                }
            }

            // ── browser → FIX engine ──────────────────────────────────────
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        // Handle the browser command, which may involve sending FIX messages over TCP to the engine. The FIX session thread will process those messages and publish events back to the bus, which will then be sent to this browser as needed.
                        handle_browser_message(&text, &state, &metrics, &username, is_admin).await;
                        // Coalesce post-command state refreshes with feed-triggered refreshes.
                        player_state_dirty = true;
                        if !player_state_flush_armed {
                            player_state_flush_armed = true;
                            player_state_flush_sleep.as_mut().reset(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(PLAYER_STATE_FEED_DEBOUNCE_MS),
                            );
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        tracing::debug!("[{}] Browser disconnected", market_name());
                        break;
                    }
                    Some(Err(e)) => {
                        let err_text = e.to_string();
                        if is_expected_ws_disconnect(&err_text) {
                            tracing::debug!("[{}] WebSocket disconnected: {}", market_name(), err_text);
                        } else {
                            tracing::warn!("[{}] WebSocket error: {}", market_name(), err_text);
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    // WebSocket disconnected — FIX session stays alive for offline portfolio updates.
    state.bus.publish(WsEvent::Status {
        connected: false,
        recipient: Some(username),
    });
}

async fn handle_bus_event(
    bus_event: BusEvent,
    username: &str,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    ws_metrics: Option<&Arc<types::MarketMetrics>>,
    player_state_dirty: &mut bool,
    player_state_flush_armed: &mut bool,
    player_state_flush_sleep: &mut std::pin::Pin<Box<tokio::time::Sleep>>,
) -> Result<(), ()> {
    let BusEvent {
        event,
        published_at,
    } = bus_event;
    let allow_event = match &event {
        WsEvent::FixMessage {
            recipient: Some(recipient),
            ..
        } => recipient == username,
        WsEvent::Status {
            recipient: Some(recipient),
            ..
        } => recipient == username,
        _ => true,
    };

    if !allow_event {
        return Ok(());
    }

    if let WsEvent::FixMessage { tag, .. } = &event {
        if tag == "feed" {
            // Coalesce high-frequency feed updates and send player state
            // on a short trailing debounce window.
            *player_state_dirty = true;
            if !*player_state_flush_armed {
                *player_state_flush_armed = true;
                player_state_flush_sleep.as_mut().reset(
                    tokio::time::Instant::now()
                        + std::time::Duration::from_millis(PLAYER_STATE_FEED_DEBOUNCE_MS),
                );
            }
        }
    }

    let json = serde_json::to_string(&event).unwrap();
    if send_text_message(sender, json.into(), ws_metrics.cloned())
        .await
        .is_err()
    {
        return Err(());
    }

    if let Some(metrics) = ws_metrics {
        let elapsed_us = published_at.elapsed().as_micros() as u64;
        if let Ok(mut samples) = metrics.websocket_fanout_to_browser_latency_us.lock() {
            samples.push(elapsed_us);
        }
    }

    Ok(())
}

/// Send player to the browser so it can display the current token balance, pending orders, and holdings.
/// This is called on every new connection and after every relevant event (like order updates or executions) to keep the browser in sync with the latest state.
async fn send_player_state(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    state: &Services,
    username: &str,
    is_admin: bool,
) {
    let started = Instant::now();
    // Acquire and release the lock before the match to avoid deadlock:
    // holding the guard across the match scrutinee would prevent the None arm
    // from re-acquiring the lock for get_order_owners().
    let player_state_opt = state
        .player_client
        .lock()
        .await
        .get_player_state(username)
        .await;

    match player_state_opt {
        Some(player_state) => {
            let event = WsEvent::PlayerState {
                username: player_state.username,
                tokens: player_state.tokens,
                pending_orders: player_state.pending_orders.into_iter().map(Into::into).collect(),
                holdings: player_state.holdings.into_iter().map(|(s, h)| (s, h.into())).collect(),
                order_owners: player_state.order_owners,
                is_admin,
                visitor_count: state
                    .active_visitors
                    .load(std::sync::atomic::Ordering::Relaxed),
                total_visitor_count: state
                    .total_visitors
                    .load(std::sync::atomic::Ordering::Relaxed),
                id_suffix: player_state.id_suffix,
            };
            let json = serde_json::to_string(&event).unwrap();
            let _ = send_text_message(sender, json.into(), state.bus.metrics()).await;
        }
        None => {
            // Player not found, send empty state
            let order_owners = state.player_client.lock().await.get_order_owners().await;
            let event = WsEvent::PlayerState {
                username: username.to_string(),
                tokens: 0.0,
                pending_orders: Vec::new(),
                holdings: std::collections::HashMap::new(),
                order_owners,
                is_admin,
                visitor_count: state
                    .active_visitors
                    .load(std::sync::atomic::Ordering::Relaxed),
                total_visitor_count: state
                    .total_visitors
                    .load(std::sync::atomic::Ordering::Relaxed),
                id_suffix: String::new(),
            };
            let json = serde_json::to_string(&event).unwrap();
            let _ = send_text_message(sender, json.into(), state.bus.metrics()).await;
        }
    }

    if let Some(metrics) = state.bus.metrics() {
        if let Ok(mut samples) = metrics.websocket_player_state_send_latency_us.lock() {
            samples.push(started.elapsed().as_micros() as u64);
        }
    }
}

/// Send full order book state to the browser client.
async fn send_order_book_snapshots(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    state: &Services,
) {
    let events = state.market_view.snapshot_events();

    for event in events {
        // Send the full order book state for this symbol.
        let json = serde_json::to_string(&event).unwrap();
        let _ = send_text_message(sender, json.into(), state.bus.metrics()).await;
    }
}

/// Send trades snapshot to the browser for price chart initialization.
async fn send_trades_snapshot(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    state: &Services,
) {
    let (trades, trades_count) = {
        let trades: Vec<crate::dto::ws::TradeView> = state.market_view.trades_snapshot();
        let count = trades.len();
        (trades, count)
    };

    let event = WsEvent::Trades { trades };
    let json = serde_json::to_string(&event).unwrap();
    let _ = send_text_message(sender, json.into(), state.bus.metrics()).await;

    if trades_count > 0 {
        tracing::debug!(
            "[{}] Sent {} trades to client for chart initialization",
            market_name(),
            trades_count
        );
    }
}

async fn send_text_message(
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    text: String,
    metrics: Option<Arc<Metrics>>,
) -> Result<(), ()> {
    let started = Instant::now();
    let result = sender
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ());
    if let Some(metrics) = metrics {
        if let Ok(mut samples) = metrics.websocket_send_latency_us.lock() {
            samples.push(started.elapsed().as_micros() as u64);
        }
    }
    result
}

/// Handle a command received from the browser client. This may involve sending FIX messages over TCP to the engine, which will then process them and publish events back to the bus.
async fn handle_browser_message(
    text: &str,
    state: &Services,
    metrics: &Arc<Metrics>,
    username: &str,
    is_admin: bool,
) {
    tracing::debug!("[{}] Received message from browser: {text}", market_name());
    let cmd: BrowserCommand = match serde_json::from_str(text) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "[{}] Invalid browser command: {e} — raw: {text}",
                market_name()
            );
            return;
        }
    };

    match cmd {
        BrowserCommand::Order {
            clord_id,
            symbol,
            qty,
            price,
            side,
            sender,
            target,
        } => {
            // Reject unknown sides before anything else: the BUY/SELL balance checks
            // in `submit` only know BUY and SELL.
            let command = BrowserCommand::Order {
                clord_id,
                symbol,
                qty,
                price,
                side,
                sender,
                target,
            };
            match new_order(command, username) {
                Ok(order) => {
                    state.trading.submit(order, username, is_admin).await;
                }
                Err(rejection) => {
                    state.bus.publish(rejection);
                }
            }
        }

        BrowserCommand::Cancel {
            clord_id,
            symbol,
            qty,
        } => {
            state
                .trading
                .cancel(&clord_id, symbol.as_deref(), qty, username)
                .await;
        }

        BrowserCommand::ResetSeq => {
            if !require_admin(&state.bus, username, is_admin) {
                return;
            }
            // We'll handle sequence numbers in the FIX engine
            // For now just ack it
            state.bus.publish(WsEvent::FixMessage {
                label: "INFO".into(),
                body: "Sequence number reset.".into(),
                tag: "info".into(),
                recipient: Some(username.to_string()),
            });
        }

        BrowserCommand::ClearBook => {
            if !require_admin(&state.bus, username, is_admin) {
                return;
            }
            use grpc::proto::ResetRequest;
            use grpc::proto::market_control_client::MarketControlClient;
            match MarketControlClient::connect(state.grpc_addr.clone()).await {
                Ok(mut client) => match client.reset_market(ResetRequest {}).await {
                    Ok(resp) => {
                        let r = resp.into_inner();
                        let (tag, label, body, recipient) = if r.success {
                            let (players_touched, orders_removed) =
                                state.player_client.lock().await.reset_market_state().await;
                            let cleared_symbols = state.market_view.clear();


                            let timestamp_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|duration| duration.as_millis() as u64)
                                .unwrap_or(0);

                            for symbol in cleared_symbols {
                                state.bus.publish(WsEvent::OrderBook {
                                    symbol,
                                    bids: Vec::new(),
                                    asks: Vec::new(),
                                    timestamp_ms,
                                });
                            }

                            (
                                "info",
                                "RESET ✓  Order book and database cleared.".to_string(),
                                format!(
                                    "{} Player state cleared: {} pending order(s) removed across {} player(s).",
                                    r.message, orders_removed, players_touched
                                ),
                                None,
                            )
                        } else {
                            (
                                "err",
                                format!("RESET FAILED: {}", r.message),
                                r.message,
                                Some(username.to_string()),
                            )
                        };
                        state.bus.publish(WsEvent::FixMessage {
                            label,
                            body,
                            tag: tag.into(),
                            recipient,
                        });
                    }
                    Err(e) => {
                        state.bus.publish(WsEvent::FixMessage {
                            label: "ERROR".into(),
                            body: format!("gRPC ResetMarket call failed: {e}"),
                            tag: "err".into(),
                            recipient: Some(username.to_string()),
                        });
                    }
                },
                Err(e) => {
                    state.bus.publish(WsEvent::FixMessage {
                        label: "ERROR".into(),
                        body: format!("Failed to connect to gRPC server: {e}"),
                        tag: "err".into(),
                        recipient: Some(username.to_string()),
                    });
                }
            }
        }

        BrowserCommand::ResetTokens => {
            if !require_admin(&state.bus, username, is_admin) {
                return;
            }

            let players_reset = state.player_client.lock().await.reset_all_tokens().await;
            if players_reset > 0 {
                state.bus.publish(WsEvent::FixMessage {
                    label: "INFO".into(),
                    body: format!("Reset token balances for {players_reset} player(s)."),
                    tag: "info".into(),
                    recipient: None,
                });
            } else {
                state.bus.publish(WsEvent::FixMessage {
                    label: "ERROR".into(),
                    body: "Unable to reset tokens: no players found.".into(),
                    tag: "err".into(),
                    recipient: Some(username.to_string()),
                });
            }
        }

        BrowserCommand::Disconnect => {
            state.bus.publish(WsEvent::Status {
                connected: false,
                recipient: Some(username.to_string()),
            });
        }

        BrowserCommand::UiOrderLatency { latency_ms } => {
            if let Ok(mut samples) = metrics.ui_order_round_trip_latency_ms.lock() {
                samples.push(latency_ms);
            }
        }

        BrowserCommand::GetPlayerState => {
            // No-op here: handle_socket sends PlayerState after each browser command.
            tracing::debug!(
                "[{}] Browser requested immediate player state",
                market_name()
            );
        }
    }
}

/// The only place a browser command becomes an order. A side other than the
/// FIX values "1" (buy) or "2" (sell) yields the rejection event instead.
fn new_order(cmd: BrowserCommand, username: &str) -> Result<NewOrder, WsEvent> {
    let BrowserCommand::Order {
        clord_id,
        symbol,
        qty,
        price,
        side,
        sender,
        target,
    } = cmd
    else {
        unreachable!("only the Order arm converts to a NewOrder")
    };

    let side = match Side::from_wire(&side) {
        Some(side) => side,
        None => {
            return Err(WsEvent::FixMessage {
                label: format!("REJECTED ✕ [{}]", clord_id),
                body: format!("Invalid side '{}'.", side),
                tag: "err".into(),
                recipient: Some(username.to_string()),
            })
        }
    };

    Ok(NewOrder {
        clord_id,
        symbol,
        qty,
        price,
        side,
        sender,
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn browser_order(side: &str) -> BrowserCommand {
        BrowserCommand::Order {
            clord_id: "C1".into(),
            symbol: "AAPL".into(),
            qty: 10.0,
            price: 100.0,
            side: side.into(),
            sender: None,
            target: None,
        }
    }

    #[test]
    fn a_browser_order_becomes_a_new_order_with_a_typed_side() {
        for (wire, side) in [("1", Side::Buy), ("2", Side::Sell)] {
            let order = new_order(browser_order(wire), "alice").expect("valid side");
            assert_eq!(order.side, side);
            assert_eq!(order.clord_id, "C1");
            assert_eq!(order.symbol, "AAPL");
            assert_eq!((order.qty, order.price), (10.0, 100.0));
        }
    }

    #[test]
    fn any_side_but_one_or_two_is_the_invalid_side_rejection() {
        for bad in ["", "0", "3", "BUY", "sell", " 1", "1 ", "11"] {
            let event = new_order(browser_order(bad), "alice").expect_err("invalid side");
            assert_eq!(
                serde_json::to_value(&event).unwrap(),
                serde_json::json!({
                    "type": "fix_message",
                    "label": "REJECTED ✕ [C1]",
                    "body": format!("Invalid side '{bad}'."),
                    "tag": "err",
                    "recipient": "alice",
                }),
                "{bad:?}"
            );
        }
    }
}

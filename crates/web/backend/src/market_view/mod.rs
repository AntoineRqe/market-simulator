//! The market's view of itself: the order book built from execution reports and
//! the recent-trade tape, plus the per-session 50 ms snapshot flush.

pub mod order_book;

use crate::dto::ws::{TradeView, WsEvent};
use crate::state::EventBus;
use order_book::{OrderBookState, SymbolOrderBook};
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use types::ExecReportData;

/// Recent trades kept in memory for the price chart.
const TRADE_TAPE_CAP: usize = 200;

/// The market's own view: the order book built from execution reports and the
/// recent-trade tape. HTTP code never locks either; it goes through these methods.
pub struct MarketView {
    book: Arc<Mutex<OrderBookState>>,
    trades: Mutex<VecDeque<TradeView>>,
}

impl Default for MarketView {
    fn default() -> Self {
        Self::new()
    }
}

impl MarketView {
    pub fn new() -> Self {
        Self {
            book: Arc::new(Mutex::new(OrderBookState::new())),
            trades: Mutex::new(VecDeque::new()),
        }
    }

    /// A view over an order book the caller already owns (the root crate creates
    /// one at startup and hands it to the web server). The tape starts empty.
    pub fn from_shared_order_book(book: Arc<Mutex<OrderBookState>>) -> Self {
        Self {
            book,
            trades: Mutex::new(VecDeque::new()),
        }
    }

    /// Apply an execution report to the book of its symbol.
    pub fn update_from_exec_report(&self, exec: &ExecReportData) {
        self.with_order_book(|book| {
            let symbol_book = book.get_or_create(&exec.symbol);
            update_symbol_from_exec_report(exec, symbol_book);
        });
    }

    /// Append a trade to the tape, dropping the oldest beyond [`TRADE_TAPE_CAP`].
    pub fn record_trade(&self, trade: TradeView) {
        let mut trades = self.trades.lock().unwrap();
        trades.push_back(trade);
        while trades.len() > TRADE_TAPE_CAP {
            trades.pop_front();
        }
    }

    /// A copy of the trade tape, oldest first.
    pub fn trades_snapshot(&self) -> Vec<TradeView> {
        self.trades.lock().unwrap().iter().cloned().collect()
    }

    /// One `OrderBook` event per symbol with a book, with the connection logs.
    /// A `Vec`, so no lock is held while the events are sent.
    pub fn snapshot_events(&self) -> Vec<WsEvent> {
        // Clone the books data so we don't hold the lock
        let (books, total_bid_levels, total_ask_levels) = {
            let ob = self.book.lock().unwrap();
            let total_bid_levels: usize = ob.books.values().map(|book| book.bids.len()).sum();
            let total_ask_levels: usize = ob.books.values().map(|book| book.asks.len()).sum();

            tracing::info!(
                "[{}] Order book summary before WS snapshot: symbols={}, bid_levels={}, ask_levels={}",
                utils::market_name(),
                ob.books.len(),
                total_bid_levels,
                total_ask_levels
            );

            (ob.books.clone(), total_bid_levels, total_ask_levels)
        };

        if books.is_empty() {
            tracing::warn!(
                "[{}] Order book is empty at client connection",
                utils::market_name()
            );
        } else if total_bid_levels == 0 && total_ask_levels == 0 {
            tracing::warn!(
                "[{}] Order book has symbols but no price levels at client connection",
                utils::market_name()
            );
        }

        let mut events = Vec::with_capacity(books.len());
        for (symbol, book) in books {
            tracing::debug!(
                "[{}] Sending {} bids and {} asks for {}",
                utils::market_name(),
                book.bids.len(),
                book.asks.len(),
                symbol
            );
            events.push(WsEvent::OrderBook {
                symbol,
                bids: book.l3_bids_sorted(),
                asks: book.l3_asks_sorted(),
                timestamp_ms: book.last_update_ms,
            });
        }
        events
    }

    /// Drop every book and return the symbols they were for, so the caller can
    /// publish empty books for them.
    pub fn clear(&self) -> Vec<String> {
        self.with_order_book(|book| {
            let symbols: Vec<String> = book.books.keys().cloned().collect();
            book.books.clear();
            symbols
        })
    }

    /// Startup only: direct access to the order book for seeding it from the
    /// engine's dump. Nothing else may lock the book.
    pub(crate) fn with_order_book<R>(&self, f: impl FnOnce(&mut OrderBookState) -> R) -> R {
        let mut book = self.book.lock().unwrap();
        f(&mut book)
    }
}

/// Apply one execution report to one symbol's book (status transition, then the
/// passive-side consumption for an aggressor fill).
/// Update backend order book based on ExecutionReport status.
pub(crate) fn update_symbol_from_exec_report(exec: &ExecReportData, symbol_book: &mut SymbolOrderBook) {
    tracing::debug!(
        "[ORDER BOOK UPDATE] symbol={}, order_id={}, cl_ord_id={}, ord_status={}, side={}, price={}, qty={}",
        exec.symbol,
        exec.order_id,
        exec.cl_ord_id,
        exec.ord_status,
        exec.side,
        exec.price,
        exec.qty
    );

    match exec.ord_status {
        0 => {
            // New: add or update order
            tracing::debug!(
                "[ORDER BOOK UPDATE] Adding new order: order_id={}, cl_ord_id={}",
                exec.order_id,
                exec.cl_ord_id
            );
            symbol_book.add_or_update_order(
                exec.order_id,
                exec.side,
                exec.price,
                exec.qty,
                Some(exec.cl_ord_id.clone()),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
            );
        }
        1 => {
            // PartialFill: update qty to leaves_qty
            tracing::debug!(
                "[ORDER BOOK UPDATE] Partial fill: order_id={}, new_qty={}",
                exec.order_id,
                exec.leaves_qty
            );
            symbol_book.modify_order(
                exec.order_id,
                exec.price,
                exec.leaves_qty,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
            );
        }
        2 | 3 | 4 | 8 => {
            // Filled (2), DoneForDay (3), Canceled (4): remove from order book
            tracing::debug!(
                "[ORDER BOOK UPDATE] Deleting order: order_id={}, status={}",
                exec.order_id,
                exec.ord_status
            );
            symbol_book.delete_order(
                exec.order_id,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
            );
        }
        _ => {} // Unknown status, ignore
    }

    // For taker-side fills, also consume liquidity from the passive side at LastPx/LastQty.
    // This keeps the displayed L3/L2 book quantities in sync with executed trades.
    let trade_qty = (exec.qty - exec.leaves_qty).max(0.0);
    if exec.is_aggressor && matches!(exec.ord_status, 1 | 2) && trade_qty.is_finite() && trade_qty > 0.0
    {
        symbol_book.apply_trade(
            exec.side,
            trade_qty,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        );
    }
}

/// Coalesces OrderBook snapshot publishes by symbol.
/// Under load we only publish the latest snapshot per dirty symbol on a fixed cadence.
pub(crate) const ORDERBOOK_FLUSH_INTERVAL_MS: u64 = 50;

#[derive(Default)]
pub(crate) struct OrderBookDebouncer {
    /// Symbols with dirty (changed) order books
    dirty_symbols: HashSet<String>,
}

impl OrderBookDebouncer {
    pub(crate) fn mark_dirty(&mut self, symbol: &str) {
        self.dirty_symbols.insert(symbol.to_string());
    }

    pub(crate) fn take_dirty_symbols(&mut self) -> Vec<String> {
        self.dirty_symbols.drain().collect()
    }
}

/// Publish an `OrderBook` event for every dirty symbol that has a book.
/// Each session task owns its own debouncer, so two sessions seeing the same
/// report both publish — that is today's behaviour and is kept.
pub(crate) fn publish_dirty_order_books(
    debouncer: &mut OrderBookDebouncer,
    market_view: &MarketView,
    bus: &EventBus,
) {
    for symbol in debouncer.take_dirty_symbols() {
        let event = market_view.with_order_book(|book| {
            book.get(&symbol).map(|symbol_book| WsEvent::OrderBook {
                symbol: symbol.clone(),
                bids: symbol_book.l3_bids_sorted(),
                asks: symbol_book.l3_asks_sorted(),
                timestamp_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
            })
        });
        if let Some(event) = event {
            bus.publish(event);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::ws::{TradeView, WsEvent};
    use crate::state::EventBus;
    use std::collections::HashSet;
    use std::sync::Arc;
    use types::ExecReportData;

    fn exec(order_id: u64, status: u8, side: u8, price: f64, qty: f64, leaves: f64) -> ExecReportData {
        ExecReportData {
            order_id,
            cl_ord_id: format!("C{order_id}"),
            symbol: "AAPL".into(),
            side,
            ord_status: status,
            is_aggressor: false,
            price,
            qty,
            leaves_qty: leaves,
        }
    }

    fn trade(id: u64) -> TradeView {
        TradeView {
            id,
            symbol: "AAPL".into(),
            price: 100.0,
            quantity: 1.0,
            cl_ord_id: format!("C{id}"),
        }
    }

    // ── update_from_exec_report on a SymbolOrderBook ──

    #[test]
    fn a_new_order_is_added_to_its_side() {
        let mut book = order_book::SymbolOrderBook::new("AAPL".into());
        update_symbol_from_exec_report(&exec(1, 0, 1, 100.5, 10.0, 10.0), &mut book);
        let bids = book.l3_bids_sorted();
        assert_eq!(bids.len(), 1);
        assert_eq!(bids[0].order_id, "1");
        assert_eq!(bids[0].price, 100.5);
        assert_eq!(bids[0].quantity, 10.0);
        assert_eq!(bids[0].cl_ord_id.as_deref(), Some("C1"));
        assert!(book.l3_asks_sorted().is_empty());
    }

    #[test]
    fn a_partial_fill_leaves_the_remaining_quantity() {
        let mut book = order_book::SymbolOrderBook::new("AAPL".into());
        update_symbol_from_exec_report(&exec(1, 0, 2, 100.0, 10.0, 10.0), &mut book);
        update_symbol_from_exec_report(&exec(1, 1, 2, 100.0, 10.0, 4.0), &mut book);
        let asks = book.l3_asks_sorted();
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].quantity, 4.0);
    }

    #[test]
    fn every_terminal_status_removes_the_order() {
        for status in [2u8, 3, 4, 8] {
            let mut book = order_book::SymbolOrderBook::new("AAPL".into());
            update_symbol_from_exec_report(&exec(1, 0, 1, 100.0, 10.0, 10.0), &mut book);
            assert_eq!(book.l3_bids_sorted().len(), 1, "status {status}");
            update_symbol_from_exec_report(&exec(1, status, 1, 100.0, 10.0, 0.0), &mut book);
            assert!(book.l3_bids_sorted().is_empty(), "status {status}");
        }
    }

    #[test]
    fn an_aggressor_fill_consumes_the_passive_side() {
        let mut book = order_book::SymbolOrderBook::new("AAPL".into());
        update_symbol_from_exec_report(&exec(7, 0, 2, 100.0, 10.0, 10.0), &mut book);
        let mut taker = exec(9, 2, 1, 100.0, 4.0, 0.0);
        taker.is_aggressor = true;
        update_symbol_from_exec_report(&taker, &mut book);
        let asks = book.l3_asks_sorted();
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].quantity, 6.0);
    }

    #[test]
    fn a_non_aggressor_fill_does_not_consume_the_passive_side() {
        let mut book = order_book::SymbolOrderBook::new("AAPL".into());
        update_symbol_from_exec_report(&exec(7, 0, 2, 100.0, 10.0, 10.0), &mut book);
        update_symbol_from_exec_report(&exec(9, 2, 1, 100.0, 4.0, 0.0), &mut book);
        assert_eq!(book.l3_asks_sorted()[0].quantity, 10.0);
    }

    #[test]
    fn an_unknown_status_is_ignored() {
        let mut book = order_book::SymbolOrderBook::new("AAPL".into());
        update_symbol_from_exec_report(&exec(1, 0, 1, 100.0, 10.0, 10.0), &mut book);
        update_symbol_from_exec_report(&exec(1, 7, 1, 100.0, 10.0, 10.0), &mut book);
        assert_eq!(book.l3_bids_sorted()[0].quantity, 10.0);
    }

    // ── MarketView ──

    #[test]
    fn update_from_exec_report_creates_the_symbol_book() {
        let view = MarketView::new();
        assert!(view.snapshot_events().is_empty());
        view.update_from_exec_report(&exec(1, 0, 1, 100.0, 10.0, 10.0));
        let events = view.snapshot_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], WsEvent::OrderBook { symbol, bids, .. } if symbol == "AAPL" && bids.len() == 1));
    }

    #[test]
    fn the_trade_tape_is_capped_at_200_entries() {
        let view = MarketView::new();
        for id in 0..205 {
            view.record_trade(trade(id));
        }
        let tape = view.trades_snapshot();
        assert_eq!(tape.len(), 200);
        assert_eq!(tape[0].id, 5, "the oldest trades are dropped first");
        assert_eq!(tape[199].id, 204);
    }

    #[test]
    fn trades_snapshot_returns_a_copy_in_order() {
        let view = MarketView::new();
        assert!(view.trades_snapshot().is_empty());
        view.record_trade(trade(1));
        view.record_trade(trade(2));
        let tape = view.trades_snapshot();
        assert_eq!(tape.len(), 2);
        assert_eq!(tape[0].id, 1);
        assert_eq!(tape[1].id, 2);
    }

    #[test]
    fn clear_returns_the_symbols_that_had_books_and_empties_the_view() {
        let view = MarketView::new();
        let mut other = exec(2, 0, 1, 1.0, 1.0, 1.0);
        other.symbol = "MSFT".into();
        view.update_from_exec_report(&exec(1, 0, 1, 100.0, 10.0, 10.0));
        view.update_from_exec_report(&other);
        let mut cleared = view.clear();
        cleared.sort();
        assert_eq!(cleared, vec!["AAPL".to_string(), "MSFT".to_string()]);
        assert!(view.snapshot_events().is_empty());
        assert!(view.clear().is_empty());
    }

    // ── Debouncer and flush ──

    #[test]
    fn the_flush_interval_is_50_ms() {
        assert_eq!(ORDERBOOK_FLUSH_INTERVAL_MS, 50);
    }

    #[test]
    fn the_debouncer_marks_and_drains_symbols_without_duplicates() {
        let mut debouncer = OrderBookDebouncer::default();
        assert!(debouncer.take_dirty_symbols().is_empty());
        debouncer.mark_dirty("AAPL");
        debouncer.mark_dirty("AAPL");
        debouncer.mark_dirty("MSFT");
        let dirty: HashSet<String> = debouncer.take_dirty_symbols().into_iter().collect();
        assert_eq!(dirty, HashSet::from(["AAPL".to_string(), "MSFT".to_string()]));
        assert!(debouncer.take_dirty_symbols().is_empty());
    }

    #[test]
    fn publish_dirty_order_books_publishes_one_event_per_dirty_symbol_with_a_book() {
        let bus = EventBus::new();
        let view = Arc::new(MarketView::new());
        let mut other = exec(2, 0, 1, 1.0, 1.0, 1.0);
        other.symbol = "MSFT".into();
        view.update_from_exec_report(&exec(1, 0, 1, 100.0, 10.0, 10.0));
        view.update_from_exec_report(&other);

        let mut debouncer = OrderBookDebouncer::default();
        debouncer.mark_dirty("AAPL");
        debouncer.mark_dirty("TSLA"); // no book for this one
        debouncer.mark_dirty("MSFT");

        let mut receiver = bus.subscribe();
        publish_dirty_order_books(&mut debouncer, &view, &bus);
        let events = receiver
            .try_recv()
            .into_iter()
            .chain(std::iter::from_fn(|| receiver.try_recv().ok()))
            .map(|e| e.event)
            .collect::<Vec<_>>();
        let mut symbols = events
            .iter()
            .filter_map(|e| match e {
                WsEvent::OrderBook { symbol, .. } => Some(symbol.clone()),
                other => panic!("unexpected event {other:?}"),
            })
            .collect::<Vec<_>>();
        symbols.sort();
        assert_eq!(symbols, vec!["AAPL", "MSFT"]);
        assert!(debouncer.take_dirty_symbols().is_empty());
    }

    #[test]
    fn publish_dirty_order_books_publishes_nothing_for_an_empty_set() {
        let bus = EventBus::new();
        let view = Arc::new(MarketView::new());
        let mut debouncer = OrderBookDebouncer::default();
        let mut receiver = bus.subscribe();
        publish_dirty_order_books(&mut debouncer, &view, &bus);
        assert!(receiver.try_recv().is_err());
    }
}

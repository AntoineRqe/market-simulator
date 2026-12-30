# Backend restructure: feature modules with a service layer

Date: 2026-12-30
Status: revised after review, not yet implemented
Scope: `crates/web/backend`

## Intent

The backend works, but its structure makes it hard to change:

- `ws.rs` is 1,316 lines. `handle_browser_message` alone contains symbol checks, idempotency claims and replays, balance and holding checks, pending-order bookkeeping, FIX message building and error publishing, all inline in one `match`.
- What happens when a fill arrives is decided in the web layer, inside the per-user session task in `fix_session.rs`.
- `AppState` is a bag of eleven fields, four of them `Arc<Mutex<...>>` (`player_client`, `order_book`, `trades_queue`, `idempotency_keys`) that handlers lock by hand, and `get_or_create_session` and `send_fix` each take eight or nine arguments pulled from it.
- Modules are split by technology (`ws`, `state`, `server`, `login`) rather than by what the backend does.

This is a structural cleanup for its own sake. The goal is a backend organised by feature, where each feature owns its state and exposes methods, and the HTTP layer only parses, calls a feature and publishes the result.

## Goals

- Reorganise `crates/web/backend` into feature modules (layout below).
- Move order submission, cancellation and execution handling out of `ws.rs` and `fix_session.rs` into a `trading` module.
- Replace hand-locked `AppState` fields with feature-owned state behind methods.
- Define the players-service boundary as a trait (`PlayerService`) so the trading logic can be exercised against a fake in tests.
- Define the idempotency-storage boundary as a second small trait (`IdempotencyStore`) with an in-memory fake, so the whole order lifecycle can be tested in-process without PostgreSQL.
- Define the token-verification boundary as a third trait (`TokenVerifier`) returning a domain `Principal`, with the current HS256 check as its only adapter, so an OIDC adapter can be added later without touching the WebSocket handler (see "Auth seam").
- Introduce a neutral `dto` module that owns every shape that crosses the HTTP or WebSocket boundary, replacing the ad-hoc `serde_json::json!` responses with typed structs pinned by golden-JSON tests (see "DTOs").
- Add unit tests where they need no database or network.
- Keep every observable behaviour identical, except for the one change listed under "Deliberate behaviour changes", which is confined to the last code step. (The invalid-side fix described there was landed separately, before this restructure starts.)

## Non-goals

- No behaviour changes, bug fixes or "cleanup" of logic while moving it. Quirks listed under "Behaviours to preserve" stay exactly as they are. The only exception is the entry under "Deliberate behaviour changes", made in its own step after everything else is green.
- No change to the browser protocol until that last step: the JSON of `WsEvent` and `BrowserCommand` is byte-for-byte the same, so `crates/web/frontend` is untouched. The last step removes one field from the `WsEvent` JSON (`recipient`), which the frontend does not read.
- No change to the matching pipeline in `src/` (engines, channels, thread pinning). Only `use` lines in `src/main.rs` and `src/startup.rs` may change, if a type moves.
- Token **minting** stays as it is: the local login handler and the players service keep calling `players::generate_token`, and the login endpoints keep their concrete `PlayerClient` call. Only token **verification** moves behind a port (`TokenVerifier`, see "Auth seam"), with a single adapter that wraps `players::validate_token` unchanged. The login handler is deliberately not ported: with OIDC the browser logs in at the identity provider and the handler goes away, so a port for it would have one user. The OIDC work itself is a separate design (`papers/oidc-login-design.md`).
- The backend keeps depending on the `players` crate for shared types (`PendingOrder`, `HoldingSummary`, proto types). Untangling that is out of scope.
- No new database abstractions beyond the two idempotency functions described under "IdempotencyStore trait". Every other call into the `db` crate stays direct.

## Anti-goals (a failure even if it compiles)

- A rename of `AppState` to `Services` with the same raw `Arc<Mutex<..>>` fields still locked from HTTP handlers.
- Traits for every dependency. Exactly three boundaries get a trait: the players-service client, the idempotency store and the token verifier. The first two are the ones a test needs to swap; the third is there because a second real implementation (OIDC) is planned, which is the condition under which approach B below was rejected.
- A change to any metric name, log message text, FIX field layout or idempotency hash format.
- A change in what the browser receives, in event order or content, other than the entry under "Deliberate behaviour changes".
- A DTO whose serialized JSON differs from the `json!` literal or derived output it replaces, outside that entry. Every DTO has a golden test that would catch this.
- DTOs that import from `trading`, `session`, `market_view` or `http` (they would turn the neutral module into a cycle). `dto` may depend only on external crates and on the shared `players` types.

## Constraints

- Rust edition 2024, Axum 0.8, tokio, tonic 0.13, sqlx 0.8. No new crate dependencies. In particular there is no `async-trait`, so `PlayerService` and `IdempotencyStore` use native return-position `impl Future` in traits (see their sections) and `Trading` is generic over `P` and `I` (static dispatch). No `dyn PlayerService`, `dyn IdempotencyStore` or `dyn TokenVerifier`: the verifier is chosen at startup through an enum that implements the trait (see "Auth seam"). The one `dyn` is the `ReportHandler` closure used by the session layer (see "Session"), built on `futures::future::BoxFuture` from the existing `futures` dependency.
- Building the backend needs nightly Rust (`fix` uses `#![feature(portable_simd)]`) and `protoc`; run `cargo +nightly check -p backend`, `cargo +nightly test -p backend` and `cargo +nightly build`.
- The backend has one existing unit test in `metrics.rs`, plus the two side-validation tests in `ws.rs`. There is no integration or end-to-end test, so regressions are caught by the new unit tests plus the manual checks below.
- Idempotency keys and request hashes are persisted in PostgreSQL. `order_idempotency_key` and `order_request_hash` must produce identical strings to today, or existing rows will be treated as mismatched payloads.
- The functions the root crate calls must remain available with the same names and signatures, so `src/main.rs`, `src/bin/gateway.rs` and `src/startup.rs` keep compiling: `backend::run_login_gateway`, `backend::run_web_server`, `backend::MarketInfo`, and the types `backend::order_book::OrderBookState`, `backend::server::Metrics`, `backend::state::EventBus`. Because the modules `order_book`, `server` and `state` no longer exist after the move, `lib.rs` declares small shim modules (see "Public surface") so these three paths keep resolving.
- No module may be named `grpc`: the backend imports the external `grpc` crate (`grpc::proto::...`) in `ws.rs` and `server.rs`, and a local `mod grpc` would shadow it at the crate root. The client module is called `clients`.
- Metrics are recorded through `Arc<types::MarketMetrics>` (aliased `Metrics`). Every counter and histogram sample that is pushed today must still be pushed, from the same situation, with the same value.

## Approaches considered

**A. Feature modules with a service layer (chosen).** Reorganise by feature; each feature owns its state and exposes methods; traits only at the three boundaries named under "Anti-goals". Fixes the three problems with no new dependencies and no behaviour change. Leaves room for fuller ports later.

**B. Full hexagonal architecture (ports and adapters).** Same idea with a pure domain core and a trait for every dependency (order book store, event publisher, idempotency store, player service). Rejected for now: every port would have exactly one implementation, which adds indirection paid on every change with nothing gained until a second UI or transport appears.

**C. Actor model.** Sessions and the order book view become actors owning their state behind mailboxes. Rejected: this is a rewrite of the connection layer rather than a cleanup, it would need a new dependency or a lot of hand-written actor code, and the shared state is small enough that mutexes are not a real problem.

## Target layout

```text
crates/web/backend/src/
  lib.rs              module list + re-exports that keep the paths in "Constraints" working
  events.rs           EventBus, BusEvent            (from state.rs)
  dto/                neutral wire types; depends on nothing in this crate (see "DTOs")
    mod.rs
    ws.rs             WsEvent, BrowserCommand, WsParams, TradeView, L3OrderView,
                      PendingOrderDto, HoldingDto     (from state.rs, ws.rs, order_book.rs)
    rest.rs           LoginResponse, ErrorResponse, TradesResponse, GatewayErrorResponse,
                      MarketLoginRequest, MarketLoginReply, GatewayLoginRequest,
                      GatewayLoginResponse, MarketCredentials   (from login.rs, gateway.rs)
  http/
    mod.rs
    server.rs         run_web_server, serve, router, AppState/Services construction, shutdown_signal,
                      load_initial_order_book     (from server.rs)
    ws.rs             ws_handler, handle_socket, handle_browser_message (dispatch plus the admin arms
                      ResetSeq, ClearBook, ResetTokens), handle_bus_event, send_player_state,
                      send_order_book_snapshots, send_trades_snapshot, send_text_message,
                      VisitorCounterGuard, is_expected_ws_disconnect; converts BrowserCommand
                      to trading::NewOrder (the only place that does)
    login.rs          api_login_handler, api_trades_handler   (from login.rs)
    gateway.rs        run_login_gateway and its handlers      (from gateway.rs)
  auth/
    mod.rs            Principal, AuthError, TokenVerifier trait, Verifier enum, is_admin_user,
                      plus today's MarketInfo, advertised_markets, admin_password, require_admin
                      (SessionInfo, unused today, is removed: Principal replaces it)
    local.rs          LocalJwtVerifier: wraps players::validate_token (HS256, JWT_SECRET)
  trading/
    mod.rs            Trading: submit, cancel, on_execution; idempotency bookkeeping; validation;
                      Side (added in the last step)
    fix.rs            build_new_order_single, build_order_cancel_request, wrap, checksum, fix_now, next_seq, SEQ, SOH
    display.rs        pretty_fix, pretty_fix_for_display, classify_fix_msg, trim_fixed_decimal
    idempotency.rs    IdempotencyStore trait, DbIdempotencyStore, InMemoryIdempotencyStore (tests)
  market_view/
    mod.rs            MarketView: owns OrderBookState + trades queue;
                      update_from_exec_report, publish_dirty_order_books (the dirty-symbol
                      set itself stays per session, see "MarketView")
    order_book.rs     PriceLevel, L3Order, SymbolOrderBook, OrderBookState,
                      stable_order_id_from_cl_ord_id   (from order_book.rs)
  session/
    mod.rs            FIXSession, FIXSessionManager, SessionDeps, ReportHandler   (from fix_session.rs)
  clients/
    mod.rs
    player.rs         PlayerService trait + PlayerClient (from player_client.rs)
  metrics.rs          unchanged
```

## Where each piece of today's code goes

| Today | New home | Notes |
|---|---|---|
| `state.rs` `EventBus`, `BusEvent`, `recipient_key`, capacities | `events.rs` | unchanged logic |
| `state.rs` `WsEvent`, `BrowserCommand`, `TradeView` | `dto/ws.rs` | definitions unchanged, including serde attributes, until the last step (`recipient`) |
| `order_book.rs` `L3OrderView` | `dto/ws.rs` | definition unchanged; `market_view` builds it |
| `ws.rs` `WsParams` | `dto/ws.rs` | |
| `login.rs` response `json!` blocks, `gateway.rs` response and request `json!` blocks, `GatewayLoginRequest`, `GatewayLoginResponse`, `MarketCredentials`, `api_trades_handler` response | `dto/rest.rs` | see "DTOs" |
| `ws.rs` `handle_browser_message` `Order` arm: sender/target resolution, `normalize_symbol`, supported-symbol check, `order_idempotency_key`, `order_request_hash`, idempotency claim and replay, BUY/SELL checks, `add_pending_order`, idempotency map insert, `build_new_order_single`, `send_fix`, rollback on send failure | `trading::Trading::submit` | see "Trading" |
| `ws.rs` `handle_browser_message` `Cancel` arm | `trading::Trading::cancel` | |
| `ws.rs` `ResetSeq`, `ClearBook`, `ResetTokens` arms | stay in `http/ws.rs`, as private helper functions called from the dispatch | these are admin commands, not trading; they call `MarketControl` gRPC, the shared player client and `MarketView`. No separate `admin` module. |
| `ws.rs` `Disconnect`, `UiOrderLatency`, `GetPlayerState` arms | stay in `http/ws.rs` | trivial |
| `ws.rs` `build_new_order_single`, `build_order_cancel_request`, `wrap`, `checksum`, `fix_now`, `next_seq`, `SEQ`, `SOH` | `trading/fix.rs` | |
| `fix_session.rs` `pretty_fix`, `pretty_fix_for_display`, `classify_fix_msg`, `trim_fixed_decimal` | `trading/display.rs` | |
| `fix_session.rs` session reader task body: `apply_fix_execution_report`, idempotency completion (`update_idempotency_key_response`, remove map entry on terminal status), aggressor trade tape push + `WsEvent::Trades`, `WsEvent::FixMessage` publication, execution latency sample, `trades` counter | `trading::Trading::on_execution` | |
| `fix_session.rs` `is_terminal_ord_status` | `trading/mod.rs` | used by `on_execution` |
| `fix_session.rs` `update_backend_order_book_from_exec_report` | `market_view::MarketView::update_from_exec_report` | operate on `&mut SymbolOrderBook` internally so it can be unit-tested without the mutex |
| `fix_session.rs` `OrderBookDebouncer`, `publish_dirty_order_books`, `ORDERBOOK_FLUSH_INTERVAL_MS` | `market_view` | the type and function move; each session task still creates its own debouncer instance |
| `fix_session.rs` `FIXSession`, `FIXSessionManager`, `get_or_create_session`, `send_fix`, `shutdown_all` | `session/mod.rs` | see "Session" |
| `order_book.rs` everything except `L3OrderView` | `market_view/order_book.rs` | unchanged logic |
| `ws.rs` `handle_socket`, `handle_bus_event`, `send_player_state`, `send_order_book_snapshots`, `send_trades_snapshot`, `send_text_message`, `VisitorCounterGuard`, `ws_handler`, `is_expected_ws_disconnect`, `PLAYER_STATE_FEED_DEBOUNCE_MS` | `http/ws.rs` | the WebSocket loop stays; it calls `Trading` instead of doing the work |
| `ws.rs` token validation at the top of `handle_socket` (`players::validate_token`, `claims.is_admin \|\| username == "admin"`) | `auth::TokenVerifier::verify` (adapter `auth/local.rs`) returning a `Principal` | the username-equals-query-param check stays in `http/ws.rs`; the caller keeps sending the same `Status { connected: false }` event on any failure. See "Auth seam" |
| `login.rs` | `http/login.rs` | unchanged logic |
| `gateway.rs` | `http/gateway.rs` | unchanged logic |
| `auth.rs` | `auth/mod.rs` | existing items unchanged; `Principal`, `AuthError`, `TokenVerifier`, `Verifier`, `is_admin_user` added; unused `SessionInfo` removed |
| `player_client.rs` `PlayerClient`, `AuthenticationResult`, `PlayerStateView` | `clients/player.rs` | plus the new trait |
| `server.rs` `AppState`, `run_web_server`, `serve`, `shutdown_signal`, `load_initial_order_book`, `format_error_chain` | `http/server.rs` | |
| `metrics.rs` | `metrics.rs` | unchanged |

## Design of the pieces

### `PlayerService` trait (`clients/player.rs`)

One trait method per public method `PlayerClient` has today, with the same names and signatures: `authenticate_or_register`, `get_player_state`, `get_holdings_summary`, `get_order_owners`, `add_pending_order`, `remove_pending_order`, `record_visit`, `active_visitors`, `total_visitors`, `update_visitors`, `reset_tokens`, `reset_market_state`, `reset_all_tokens`, `apply_fix_execution_report`. `set_metrics` and `connect`/`from_channel` stay inherent methods on `PlayerClient` and are not part of the trait. `PlayerClient` implements the trait.

Methods are written as `fn name(&mut self, ..) -> impl Future<Output = ..> + Send` (return-position `impl Trait`, no macro), not `async fn`. The session reader task that awaits `trading.on_execution` is started with `tokio::spawn` from generic code, and the compiler cannot prove the future of a generic `P`'s `async fn` method is `Send` unless the trait says so. Call sites are unchanged (`client.get_player_state(name).await`) and no dependency is added.

### `IdempotencyStore` trait (`trading/idempotency.rs`)

Two methods, mirroring the two free functions in the `db` crate that the trading code calls today:

```rust
pub trait IdempotencyStore: Send + Sync {
    fn claim(&self, key: &str, request_hash: Option<&str>)
        -> impl Future<Output = Result<db::IdempotencyClaim, sqlx::Error>> + Send;
    fn store_response(&self, key: &str, status: &str, response: serde_json::Value)
        -> impl Future<Output = Result<(), sqlx::Error>> + Send;
}
```

- `DbIdempotencyStore` holds the `PgPool` and calls `db::claim_idempotency_key` and `db::update_idempotency_key_response` unchanged. It is the only implementation used at runtime.
- `InMemoryIdempotencyStore` (under `#[cfg(test)]`) keeps a `HashMap<String, IdempotencyRecord>` in a `Mutex` with the same semantics: `claim` returns `Inserted` for a new key and `Existing(record)` otherwise; `store_response` overwrites status and response. It can be told to return an error to test the failure paths.
- The return type stays `sqlx::Error` so the production implementation needs no error conversion. The in-memory fake fails with `sqlx::Error::PoolClosed` or a similar existing variant.

### Auth seam (`auth/`)

Today `handle_socket` calls `players::validate_token` and then derives `is_admin` itself. That ties the WebSocket path to one token format (HS256 with a shared `JWT_SECRET`). The seam below changes nothing observable; it only gives a second verifier somewhere to plug in.

```rust
pub struct Principal {
    pub username: String,   // the internal key used everywhere today (players, FIX sessions, bus routing)
    pub subject: String,    // stable identity from the token; the local adapter sets it equal to username
    pub is_admin: bool,     // already resolved; handlers never re-derive it
}

pub enum AuthError { Invalid(String) }   // message is logged as today ("Invalid JWT token: {e}"), never sent to the browser

pub trait TokenVerifier: Send + Sync {
    fn verify(&self, token: &str) -> impl Future<Output = Result<Principal, AuthError>> + Send;
}

#[derive(Clone)]
pub enum Verifier { Local(Arc<LocalJwtVerifier>) }   // an Oidc(..) variant is added by the OIDC design
impl TokenVerifier for Verifier { /* match and delegate */ }

pub fn is_admin_user(username: &str, token_claims_admin: bool) -> bool {
    token_claims_admin || username.eq_ignore_ascii_case("admin")
}
```

- The method is async although the local adapter is not: the OIDC adapter must be able to refresh its signing keys over the network, and the signature must not change when it arrives.
- `LocalJwtVerifier::verify` calls `players::validate_token` unchanged, then builds the `Principal` with `is_admin_user(&claims.username, claims.is_admin)`. That is exactly the rule in "Behaviours to preserve"; it now lives in one place.
- `handle_socket` calls `services.verifier.verify(&token).await`, then performs the existing check that `principal.username == username` (the query parameter), and on either failure sends the same `Status { connected: false, recipient: None }` and returns. The warning log texts stay as they are.
- `Verifier` is an enum rather than a generic parameter on `Services` so the Axum state type does not spread a type parameter through every handler, and rather than `dyn` because `TokenVerifier` uses return-position `impl Future`.
- `require_admin` is unchanged and keeps taking the `is_admin` bool.
- Not in this design: a port for login, for provisioning, or for the gateway. The login handler stays concrete (see "Non-goals"), and the OIDC design adds one method to `PlayerService` for provisioning rather than a new trait.

### `Trading` (`trading/mod.rs`)

`Trading<P: PlayerService, I: IdempotencyStore>` owns:

- `players: Arc<tokio::sync::Mutex<P>>`. This is the same handle `Services` holds for the non-trading calls (login, visitors, admin resets, `send_player_state`), cloned from one `Arc`. The lock is needed because the trait methods take `&mut self`. As today, it is held only for the duration of a single player-service call, never across idempotency-store or event-bus work.
- `idempotency: I` — all reads and writes of the idempotency table go through it
- `idempotency_keys: Mutex<HashMap<String, String>>` (`cl_ord_id` to idempotency key) — the single owner of this map, used by both `submit` and `on_execution`
- `sessions: FIXSessionManager` (to inject FIX bytes)
- `market_view: Arc<MarketView>` (updated and read by `on_execution`)
- `events: EventBus` (to publish `SENT` and error events exactly where they are published today)
- `metrics: Arc<Metrics>`
- `supported_symbols: HashSet<String>`
- `session_deps: SessionDeps` (built in the constructor, see "Session"), handed to `sessions.send_fix` on every submit and cancel

`Trading` has no public `new`. It is built with `Trading::new_cyclic(..) -> Arc<Self>`, which uses `Arc::new_cyclic`: the `ReportHandler` stored in `session_deps` captures a `Weak<Trading>` and calls `on_execution` through it (see "Session"). This is how the dependency between `Trading` and the session reader tasks is broken: tasks never hold a strong reference to `Trading`, and nothing outside `Trading` has to name its generic parameters. If the `Weak` cannot be upgraded (shutdown), the report is dropped.

`Trading` publishes its own events through `events`, exactly where today's code publishes them. There is no `OrderOutcome` type; `submit` and `cancel` return `()`.

Methods:

```rust
pub struct NewOrder { pub clord_id: String, pub symbol: String, pub qty: f64, pub price: f64,
                      pub side: String, pub sender: Option<String>, pub target: Option<String> }

impl<P: PlayerService + Send + 'static, I: IdempotencyStore + 'static> Trading<P, I> {
    pub async fn submit(&self, order: NewOrder, username: &str, is_admin: bool);
    pub async fn cancel(&self, clord_id: &str, symbol: Option<String>, qty: Option<f64>, username: &str);
    pub async fn on_execution(&self, report: &ExecutionReportMessage<RB_SIZE>, username: &str);
}
```

The set of events published, their order, their recipients and their JSON must be the same as today. (Until the last step, "recipient" is a field of the event, as now. The last step moves it to the bus envelope; see "Deliberate behaviour changes".)

In the last step `NewOrder.side` becomes `Side` (`Buy` or `Sell`, with `as_fix() -> &'static str` returning `"1"` or `"2"`), a type-only refactor: `submit` can then no longer see an unknown side, which today's code already guarantees because `handle_browser_message` rejects it first (see "Behaviours to preserve"). Until then it is the raw `String`.

The steps of `submit`, in today's order, are:

1. Resolve `sender_id` (fallback `username`; the literal `"BROWSER"`, case-insensitive, is treated as absent) and `target_id` (fallback `"SERVER1"`).
2. Normalise the symbol; if unsupported, publish `REJECTED ✕ [clord_id]` "Unsupported symbol 'X'." with tag `err` to the user and return.
3. Build the idempotency key and request hash; `idempotency.claim`.
   - `Inserted`: continue.
   - `Existing(record)` with matching hash (or a record without a hash): publish `IN PROGRESS`, the stored response, or the matching `ERROR` event per today's code and return.
   - `Existing(record)` with a different hash: publish `REJECTED ✕` "Idempotency key reused with a different order payload." with tag `err`, persist it as the key's `failed` response, and return.
   - `Err`: publish `ERROR` "Unable to reserve idempotency key." and return.
4. Fetch player state once.
5. BUY: if `qty * price` is finite and positive and the player exists, compute reserved notional from pending BUY orders and reject with `REJECTED ✕` "Insufficient tokens for BUY order: required {r:.2}, available {a:.2}." when short. The rejection is persisted as the key's `failed` response before being published.
6. SELL (non-admin, finite positive qty, player exists): compute owned quantity minus reserved SELL quantity for the symbol and reject with `REJECTED ✕` "Insufficient equity inventory for SELL {SYMBOL}: required {q:.0}, available {a:.0}." likewise. `submit` therefore needs to know whether the caller is admin; pass `is_admin: bool` in.
7. `add_pending_order`; on failure publish `REJECTED ✕` "Unable to record pending order." (persisted as `failed`) and return.
8. Insert `cl_ord_id -> idempotency_key` into the map.
9. Increment `order_events`; push the elapsed ms into `order_latency_ms` (measured from the start of `submit`).
10. Build the FIX NewOrderSingle; publish `SENT ▶  (BUY|SELL qty symbol @ price)` with `pretty_fix` body and tag `send`.
11. `sessions.send_fix`. On error: `remove_pending_order`, remove the map entry, persist and publish `ERROR` "Failed to send FIX order: {e}" with tag `error`.

`cancel` follows the `Cancel` arm in the same way (see "Behaviours to preserve" for the `AAPL` default).

The balance and holding checks in steps 5 and 6 are extracted as pure functions over player state so they can be tested:

```rust
fn buy_check(tokens: f64, reserved_buy_notional: f64, qty: f64, price: f64) -> Result<(), (f64, f64)>; // Err((required, available))
fn sell_check(owned_qty: f64, reserved_sell_qty: f64, qty: f64) -> Result<(), (f64, f64)>;
```

The `1e-9` tolerance in both comparisons is preserved.

### `on_execution`

Called by the session reader task for every execution report. It performs, in today's order:

1. `apply_fix_execution_report` through `PlayerService` (lock held only for this call); log errors as today.
2. Build the `WsEvent::FixMessage` with `classify_fix_msg` label, `pretty_fix_for_display` body and tag `feed`.
3. If the `cl_ord_id` has an idempotency key, store the event as the key's `completed` response through `IdempotencyStore`; remove the map entry if `is_terminal_ord_status`.
4. `market_view.update_from_exec_report(exec_data)`. The session task marks the symbol dirty in its own debouncer right after `on_execution` returns. The session task is sequential (one `select!` loop), so no tick can run in between and the observable result is the same as today, where the mark happens at this point.
5. Push the elapsed ms into `execution_latency_ms`.
6. If the report is the aggressor and `ord_status` is 1 or 2: increment `trades`; if `qty - leaves_qty` and `price` are finite and positive, push the `TradeView` on the trade tape (capped at 200) and publish `WsEvent::Trades`; otherwise skip the remaining steps for this report, as the `continue` does today.
7. Publish the `FixMessage` event.

The `continue` in step 6 skips step 7 only. The builder must keep that.

### `MarketView` (`market_view`)

Owns `OrderBookState` and the trades `VecDeque` behind one `std::sync::Mutex`-protected struct (or the same two separate mutexes as today; the builder's choice). Exposes:

- `update_from_exec_report(&self, exec: &ExecReportData)`
- `publish_dirty_order_books(&self, debouncer: &mut OrderBookDebouncer, events: &EventBus)` (the 50 ms flush)
- `snapshot_events(&self) -> Vec<WsEvent>` (a `Vec`, so no mutex guard escapes) and the logs `send_order_book_snapshots` emits today
- `trades_snapshot(&self) -> Vec<TradeView>`
- `record_trade(&self, TradeView)`
- `clear(&self) -> Vec<String>` for `ClearBook`, returning the symbols cleared so the caller can publish empty books

The dirty-symbol set is **not** shared. Today every session reader task has its own `OrderBookDebouncer` and its own 50 ms tick, so when a trade produces reports for two users' sessions, both tasks publish an `OrderBook` event for that symbol. That stays: each session task creates its own debouncer, marks the symbol dirty itself after calling `update_from_exec_report`, flushes on its own tick and flushes once more before it exits. A single shared set would publish fewer events and record fewer latency samples, which this restructure may not do.

HTTP code never locks the order book or the trades queue directly.

### `Session` (`session/mod.rs`)

`FIXSessionManager::get_or_create_session(username, deps: &SessionDeps)` and `send_fix(username, bytes, deps: &SessionDeps)` take one struct instead of eight arguments. The session layer is **not generic** and does not name `Trading`, `PlayerClient` or `DbIdempotencyStore`:

```rust
pub type ReportHandler = Arc<
    dyn Fn(String, ExecutionReportMessage<RB_SIZE>) -> futures::future::BoxFuture<'static, ()>
        + Send + Sync,
>;

#[derive(Clone)]
pub struct SessionDeps {
    pub on_report: ReportHandler,   // (username, report) -> processes one execution report
    pub market_view: Arc<MarketView>,
    pub events: EventBus,
}
```

`BoxFuture` comes from `futures`, which the backend already depends on. A boxed closure is used instead of a third trait because only two boundaries get a trait (see "Anti-goals"); it is a plain function value, not a dependency to be faked.

`Trading::new_cyclic` builds the production `ReportHandler`: a closure that captures a `Weak<Trading<P, I>>`, upgrades it and awaits `on_execution(&report, &username)`. Tests build `Trading` with fakes the same way, so a real `FIXSessionManager` and its reader task can be exercised without `PlayerClient` or PostgreSQL.

The reader task's loop stays as it is: on each report it awaits `(deps.on_report)(username, report)` and then marks the report's symbol dirty in its own debouncer; on the 50 ms tick it calls `market_view.publish_dirty_order_books(&mut debouncer, &events)`. Metrics are recorded inside `Trading::on_execution`, so the session needs no `Metrics`.

The session task must keep running when the WebSocket disconnects. It holds only `Weak<Trading>` (through the handler) plus `Arc<MarketView>` and `EventBus`, so it does not keep `Trading` alive and there is no `Arc` cycle through `FIXSessionManager`.

### HTTP layer (`http/`)

`Services` replaces `AppState` as the Axum state. It holds `Arc<Trading<PlayerClient, DbIdempotencyStore>>`, `Arc<MarketView>`, `EventBus`, `FIXSessionManager`, `Verifier`, the `Arc<tokio::sync::Mutex<PlayerClient>>` (the same `Arc` that `Trading` holds) for the non-trading calls (`send_player_state`, login, visitor counts, admin resets), the visitor counters, `PgPool` for the web layer's own reads, `supported_symbols`, `grpc_addr`. Fields that are not `Arc<Mutex<..>>` today (counters) stay as they are.

`handle_browser_message` becomes a dispatch:

```rust
match cmd {
    BrowserCommand::Order { .. } => services.trading.submit(order, &username, is_admin).await,
    BrowserCommand::Cancel { .. } => services.trading.cancel(..).await,
    BrowserCommand::ResetSeq => reset_seq(..).await,        // private helpers in http/ws.rs
    BrowserCommand::ClearBook => clear_book(..).await,
    BrowserCommand::ResetTokens => reset_tokens(..).await,
    // Disconnect, UiOrderLatency, GetPlayerState: as today
}
```

### DTOs (`dto/`)

`dto` is a leaf module: it is imported by `trading`, `market_view`, `session`, `events` and `http`, and imports nothing from them. Its only dependencies are `serde`, `serde_json` and the shared `players` types. This is why the wire types do not live under `http/`: `trading` publishes `WsEvent`, and `trading` must not depend on `http`.

**`dto/ws.rs`** holds the existing wire types with their definitions and serde attributes unchanged: `WsEvent` (tag `type`), `BrowserCommand` (tag `action`), `WsParams`, `TradeView`, `L3OrderView` (already a view type; `market_view` builds it). New in this module:

- `PendingOrderDto { cl_ord_id, symbol, side, qty, price }` and `HoldingDto { quantity, avg_price }`, with `From<players::PendingOrder>` and `From<players::HoldingSummary>`. Field names, order and types match the originals, so the JSON is identical. `WsEvent::PlayerState` uses them in place of the `players` types. The `players` crate is then only named in `dto`, `clients` and the proto conversions.
- `side` stays a `String` ("1"/"2") on every wire type. The typed `Side` exists only on the trading side of the boundary.

**`dto/rest.rs`** replaces every `serde_json::json!` response and request in `login.rs` and `gateway.rs`:

| DTO | Replaces | Shape |
|---|---|---|
| `LoginResponse` | market login success (admin and player) | `{token, username, is_admin}`; the admin path sets `username: "admin"`, `is_admin: true` |
| `ErrorResponse` | market login 401 and 500 | `{error}` |
| `TradesResponse` | `api_trades_handler` | `{success: true, trades: [TradeView]}` |
| `GatewayErrorResponse` | gateway 503, 500, 502 | `{error, code}` |
| `MarketLoginRequest` (serialize only) | the outbound `json!({username, password})` to each market | `{username, password}` |
| `MarketLoginReply` | the `.get("token")` / `.get("is_admin")` parsing of a market's reply | see below |
| `GatewayLoginRequest`, `GatewayLoginResponse`, `MarketCredentials` | the existing private structs | moved, unchanged |

`MarketInfo` stays in `auth/mod.rs`: it is also configuration, and `src/bin/gateway.rs` constructs it.

`MarketLoginReply` is not a plain `#[derive(Deserialize)]`, because today's parsing is lenient on purpose: a body that is not valid JSON becomes `{}`, a missing or non-string `token` becomes `""`, and a missing or non-bool `is_admin` becomes `false`. It is built with `MarketLoginReply::from_payload(&serde_json::Value)` that reproduces exactly those fallbacks. The gateway's 401 passthrough (forwarding the last market's 401 payload verbatim) stays a `serde_json::Value`, because its content is not ours to type.

**Conversions.** Domain to DTO (`From` impls, for example `PendingOrder` to `PendingOrderDto`) live in `dto`. DTO to domain (`BrowserCommand::Order` to `trading::NewOrder`) lives in `http/ws.rs` only, so `dto` never names a `trading` type.

**Conventions.** No `deny_unknown_fields` (request acceptance must not change). Plain names inside `dto::`; a `Dto` suffix only where the name would collide with the domain type it mirrors. Handlers build DTOs and call `Json(..)`; they no longer assemble JSON by hand.

**Golden tests.** Before a shape is moved or replaced, the exact JSON it produces today is captured as a literal in the test. Each test asserts `serde_json::to_value(&dto) == json!(<literal>)` for serialized types and that the old body still parses for deserialized ones. Cases that must be covered: every `WsEvent` variant (including `recipient: None` omitted and `Some` present, until the last step), every `BrowserCommand` variant, each `skip_serializing_if` and `#[serde(default)]`, and for `MarketLoginReply` the lenient fallbacks above.

### Public surface (`lib.rs`)

Keep `pub use` for `run_login_gateway`, `run_web_server`, `MarketInfo`, `AuthenticationResult`, `PlayerClient`, `EventBus`. The three paths used by `src/` resolve through shim modules declared in `lib.rs`, so `src/` needs no edits:

```rust
pub mod order_book { pub use crate::market_view::order_book::*; }   // backend::order_book::OrderBookState
pub mod server     { pub use crate::http::server::*; }              // backend::server::Metrics (must be pub in http/server.rs)
pub mod state      { pub use crate::events::*; }                    // backend::state::EventBus
```

## Tests to add

All without a database or network:

- `auth/local.rs`: a token from `players::generate_token("alice", false)` verifies to a `Principal { username: "alice", subject: "alice", is_admin: false }`; `generate_token("bob", true)` gives `is_admin: true`; `generate_token("Admin", false)` gives `is_admin: true` (case-insensitive username rule); a tampered token, an empty string and `"invalid.token.here"` give `AuthError::Invalid`. `is_admin_user` truth table. An expired token is not tested here because backend has no JWT encoder dependency; that case is covered where the OIDC verifier brings its own test keys.
- `trading/fix.rs`: `wrap` produces a correct `9=` length and `10=` checksum; `build_new_order_single` contains `35=D`, `11=` the cl_ord_id, `54=` the side, `38=`, `44=` with four decimals and `40=2`; `build_order_cancel_request` contains `35=F` and `41=` the original cl_ord_id. Tests must not depend on the absolute sequence number or timestamp.
- `trading` hashes: `order_idempotency_key` and `order_request_hash` are deterministic and match fixed expected strings computed from today's implementation (so the format cannot drift).
- `trading` checks: `buy_check` and `sell_check` accept at the boundary within `1e-9` and reject below it; report `required` and `available` as today's messages print them.
- `trading/display.rs`: `pretty_fix_for_display` trims the listed tags and leaves others; `classify_fix_msg` labels each known type.
- `market_view`: `update_from_exec_report` on a `SymbolOrderBook` for a new order, a partial fill, each terminal status and an aggressor trade; the trade tape cap of 200; `OrderBookDebouncer` marks and drains symbols, and `publish_dirty_order_books` publishes one event per dirty symbol that has a book and nothing for a symbol without one.
- A `FakePlayerService` implementing `PlayerService` with configurable results: player state to return, whether `add_pending_order` succeeds, and whether `apply_fix_execution_report` fails.
- An `InMemoryIdempotencyStore` (see "IdempotencyStore trait").
- A `FIXSessionManager` built on a crossbeam channel whose receiver is kept alive for the success path, and one whose receiver has been dropped so `send_fix` fails with "FIX engine queue disconnected". The session layer is not generic, so these are combined with `Trading::new_cyclic` over the fakes; the reader task spawned by `send_fix` runs under `#[tokio::test]`.

Together these test the order lifecycle in a `#[tokio::test]`, with a `tokio::sync::broadcast` receiver subscribed to the event bus to collect published events, compared as JSON against the expected `WsEvent`s. Events are collected into an ordered `Vec` and compared as a whole, so order is pinned as well as content:

- Submitting a new order publishes the `SENT ▶` event, adds the pending order through `PlayerService`, records the `cl_ord_id` in the idempotency map, and the FIX bytes on the channel are a NewOrderSingle for that `cl_ord_id`.
- Submitting the same order again finds the stored `completed` response and publishes it; the player service sees no second pending order and nothing is sent to the engine.
- Submitting the same `cl_ord_id` with a different price is rejected with the payload-mismatch message, the key's stored response is that rejection, and nothing is sent.
- A claim that returns an existing record with status `processing` publishes the `IN PROGRESS` event.
- A claim that returns an error publishes the `ERROR` "Unable to reserve idempotency key." event; nothing else happens.
- A BUY with insufficient tokens publishes the tokens rejection, the key's stored response is that rejection, and the player service receives no pending order. Same for a SELL with insufficient holdings; an admin placing that SELL is accepted.
- An unsupported symbol publishes the unsupported-symbol rejection and claims no idempotency key.
- When `add_pending_order` returns false, the pending-order rejection is published and stored, and nothing is sent.
- When `send_fix` fails, the pending order is removed through `PlayerService`, the `cl_ord_id` is removed from the idempotency map, and the `ERROR` "Failed to send FIX order: .." event is published and stored.
- `cancel` removes the pending order, publishes the `CANCEL ✕` event and sends an OrderCancelRequest naming the original `cl_ord_id`; the `AAPL` default and the unsupported-symbol rejection are covered.
- `on_execution` calls `apply_fix_execution_report`, stores the `completed` response under the right key, removes the map entry only for a terminal status (`2`, `3`, `4`, `8`), updates the market view, publishes `WsEvent::Trades` only for an aggressor with status `1` or `2` and a positive finite price and quantity, and publishes the `FixMessage` event last.
- `on_execution` for an aggressor report with status `1` or `2` and a zero or non-finite price or quantity publishes neither `Trades` nor the `FixMessage` event, still increments `trades`, still stores the `completed` response and still updates the market view.
- A report fed through the real `FIXSessionManager` reader task (via the `ReportHandler` built by `Trading::new_cyclic`) reaches `on_execution`, and the symbol is flushed as an `OrderBook` event on the next tick. Two sessions receiving reports for the same symbol each publish an `OrderBook` event.
- Dropping the last `Arc<Trading>` makes the handler drop later reports without panicking.

Until the last step, comparing events as JSON (with `recipient` included) also pins the browser protocol. The last step changes these tests to compare `(recipient, event)` pairs taken from the bus envelope.

DTO tests (golden JSON, see "DTOs"):

- `dto/ws.rs`: one test per `WsEvent` variant against a literal captured from today's code, covering `recipient` omitted and present; one parsing test per `BrowserCommand` variant, including optional fields absent; `WsParams` with and without each query field; `PendingOrderDto` and `HoldingDto` serialize identically to the `players` types they replace.
- `dto/rest.rs`: each response DTO against the literal of the `json!` block it replaces, including the admin variant of `LoginResponse`; `GatewayLoginRequest` and the outbound `MarketLoginRequest` produce `{username, password}`; `MarketLoginReply::from_payload` for a full reply, `{}`, a non-JSON body, a JSON body that is not an object, a non-string `token` and a non-bool `is_admin`.
- Invalid side (already covered by the two tests in `ws.rs`, which move with the code in steps 5b and 6): exactly `"1"` and `"2"` are accepted; empty, `"0"`, `"3"`, `"BUY"`, `"sell"`, `" 1"`, `"1 "` and `"11"` are rejected; the rejection event JSON is `{"type":"fix_message","label":"REJECTED ✕ [C1]","body":"Invalid side '3'.","tag":"err","recipient":"alice"}`. Add a lifecycle test that an order with side `"3"` publishes only that rejection, claims no idempotency key, adds no pending order and sends nothing. Once `Side` exists (last step), the conversion test covers the same strings.
- Last step: `WsEvent` JSON no longer contains `recipient`, for every variant; a targeted event reaches only its recipient and an untargeted event reaches everyone.

## Manual checks after each step

Run the stack with `docker-compose -f deployment/docker-compose.yml up` and confirm on the NASDAQ web UI:

1. Login works for a player and for admin.
2. On connect, the browser receives status, player state, order book snapshots for every symbol and the trades snapshot. Opening the socket with a tampered token, or with a `username` query parameter that differs from the token's username, yields a single `status` event with `connected: false` and the socket closes.
3. A BUY order shows `SENT`, then an execution report; the pending order and token balance update as before.
4. Submitting the same order again (same cl_ord_id and payload) replays the stored response; a different payload under the same cl_ord_id is rejected with the idempotency message.
5. A BUY beyond available tokens and a SELL beyond holdings are rejected with today's messages.
6. A CANCEL shows `CANCEL ✕` and the order leaves the pending list.
7. A fill updates the order book view within about 50 ms and, for the aggressor, appends to the trade tape and chart.
8. Visitor counts increment and decrement on connect and disconnect.
9. Admin `ResetTokens` and `ClearBook` behave as before.
10. `/metrics` still reports the same metric names.

Checks 1 to 10 are run after the last structural step (before the behaviour changes), so any regression is attributable. After the last step, run this as well:

11. In the browser's network tab, WebSocket frames for `fix_message` and `status` events no longer contain a `recipient` key, and the UI behaves as in checks 2 to 6 (targeted messages still reach only the right player; test with two browsers logged in as different players).
Check 5 also covers the invalid side, which is already rejected before this restructure starts: send a hand-crafted order command with `side` set to `"3"` (browser console on the open socket). It is rejected with `Invalid side '3'.`, nothing is sent to the engine, and the pending list and token balance do not change.

## Steps

All steps are implemented in one continuous run. The implementer runs `cargo +nightly check -p backend`, `cargo +nightly test -p backend` and `cargo +nightly build` (whole workspace, so `src/` is covered) after each step. The manual checks cannot be run by the implementer: they need the docker-compose stack and a browser, and the Docker daemon was not running on this machine when the design was written. They are handed over once, as a checklist, when all steps are done, and the owner runs them before the change is merged. The owner may instead ask for a stop after any step to run part of the checklist early.

1. Create `clients/player.rs` with the `PlayerService` trait; move `PlayerClient` there unchanged and implement the trait. Create `trading/idempotency.rs` with the trait, `DbIdempotencyStore` and the in-memory fake. Add `FakePlayerService`. Turn `auth.rs` into `auth/mod.rs` and add `auth/local.rs` with `Principal`, `AuthError`, `TokenVerifier`, `Verifier`, `LocalJwtVerifier`, `is_admin_user` and their tests. Nothing calls them yet.
2. Move the pure helpers with their tests: `trading/fix.rs`, `trading/display.rs`, the hash functions and `buy_check`/`sell_check` (the latter extracted from `ws.rs` without changing the call sites yet). **Before moving the hash functions**, run today's `order_idempotency_key` and `order_request_hash` on a few fixed inputs and paste the outputs into the tests as literals.
3. Create `dto/ws.rs`. First write the golden tests for every `WsEvent` and `BrowserCommand` variant against today's output, then move `WsEvent`, `BrowserCommand`, `WsParams`, `TradeView` and `L3OrderView` there unchanged and add `PendingOrderDto` and `HoldingDto` with their `From` impls. `WsEvent::PlayerState` switches to the DTOs. Callers only change their `use` lines.
4. Move `order_book.rs` and the exec-report update into `market_view`; switch callers.
5. Split in two, each ending with `cargo check`/`test`/`build` green:
   - **5a. `on_execution` and the session boundary.** Create `Trading` with `new_cyclic`, `SessionDeps` and `ReportHandler`; move the reader-task body into `Trading::on_execution` unchanged; make `FIXSessionManager` take `SessionDeps`; introduce `Services` in place of `AppState` (holding the `Verifier`, built from `LocalJwtVerifier` at startup), with `Trading` and `Services` sharing one `Arc<Mutex<PlayerClient>>`. `submit`/`cancel` stay in `ws.rs` for now and reach the idempotency map and session manager through `pub(crate)` accessors on `Trading`.
   - **5b. `submit` and `cancel`.** Move the `Order` and `Cancel` arms into `Trading::submit` and `cancel`; remove the temporary accessors; add the lifecycle tests.
6. Move the WebSocket loop, login and gateway under `http/`; add the `lib.rs` shim modules and re-exports. `handle_socket` switches from `players::validate_token` to `services.verifier.verify`, as described under "Auth seam". In the same step create `dto/rest.rs`: first write the golden tests against the literals in today's `json!` blocks, then replace each block, the outbound login request and the `.get(..)` parsing with the DTOs, keeping every status code and the 401 passthrough.
7. Update `README.md` (Crates table, backend description) and `papers/architecture.md` (Backend section) to the new layout. Do not fix unrelated doc drift in this change.
8. **Final step** (own reviewable diff, after checks 1 to 10 have passed on the result of step 7). The owner runs check 11.
   - 8a. Typed `Side` (no behaviour change): add `Side` in `trading`, switch `NewOrder.side` to it, and move `is_valid_order_side` and `invalid_side_rejection` into the `BrowserCommand` to `NewOrder` conversion in `http/ws.rs`, publishing the same rejection before `submit` is called. Replace the `side == "1"` and `side == "2"` string comparisons and `side.parse().unwrap_or(1)` in `Trading` with matches on `Side`.
   - 8b. Deliberate behaviour change, `recipient` envelope: remove `recipient` from `WsEvent::FixMessage` and `WsEvent::Status`; add `recipient: Option<String>` to `BusEvent`; add `EventBus::publish_to(username, event)` next to `publish(event)`; switch every call site; filter in `handle_bus_event` on the envelope; update the golden tests and the lifecycle tests as described under "Tests to add".
   - 8c. Update the docs touched in step 7 if they describe the recipient behaviour (`crates/web/README.md` mentions filtering by recipient).

## Deliberate behaviour changes

One, made in step 8b and nowhere else. Everything else in this document is behaviour-preserving.

### Landed before the restructure: invalid order side is rejected

This was a bug, so it was fixed as a small standalone patch in `ws.rs` ahead of everything above (it is no longer part of this design's steps, only something the restructure must preserve).

Before the patch, `side` was a free string. Only `"1"` was treated as BUY and only `"2"` as SELL, so any other value (for example `"3"`) skipped both the token check and the holdings check, was stored as a pending order with that raw side, was labelled `SELL` in the `SENT ▶` event, and was sent to the engine as a BUY because of `side.parse().unwrap_or(1)`. That bypassed the balance rules.

After the patch, in `handle_browser_message`: any `side` other than exactly `"1"` or `"2"` publishes to the user a `FixMessage` with label `REJECTED ✕ [clord_id]`, body `Invalid side '{raw}'.` and tag `err` (same shape as the unsupported-symbol rejection), and returns before anything else in the `Order` arm runs: no idempotency key is claimed and nothing is stored. If both side and symbol are invalid, the side message wins. The wire type keeps `side: String`, so a bad value never fails JSON parsing (which would drop the whole command silently). Valid orders are unaffected, and `order_idempotency_key` and `order_request_hash` receive `"1"` or `"2"` exactly as before, so existing idempotency rows still match. The helpers are `is_valid_order_side` and `invalid_side_rejection`, with unit tests in `ws.rs`.

### In step 8b: `recipient` is no longer part of the event JSON
Today `WsEvent::FixMessage` and `WsEvent::Status` carry `recipient` as a serialized field, which is routing data that the browser receives and ignores (the frontend source does not reference it). After the change it lives on the bus envelope (`BusEvent.recipient`), `EventBus::publish_to(username, event)` replaces the `recipient: Some(..)` pattern, `EventBus::publish(event)` broadcasts, and `handle_bus_event` filters on the envelope. Routing is unchanged: the same events reach the same users in the same order. Only the bytes of two event types change, by the loss of one key.

## Behaviours to preserve

These look like bugs or oddities. They are kept on purpose; fixing any of them is a separate change.

- A cancel without a symbol defaults the symbol to `"AAPL"`, which is then rejected as unsupported on markets that do not list it.
- `ResetSeq` only acknowledges; it does not reset anything in the FIX engine.
- An aggressor report with a non-finite or non-positive trade quantity or price skips publishing its own `FixMessage` event.
- `is_admin` is true when the token claim says so or when the username is `admin` (case-insensitive). This rule is local-token behaviour: it lives in `is_admin_user`, used only by `LocalJwtVerifier`. The OIDC verifier must not use it (see the OIDC design).
- The WebSocket upgrade requires a non-empty `username` and `token` query parameter, the token must verify, and the verified username must equal the query `username` exactly (case-sensitive); any failure after the upgrade sends `Status { connected: false, recipient: None }` and closes the socket.
- Failed idempotency-key claims, request-hash mismatches and send failures each persist a `failed` response and publish before returning.
- The visitor counters are `AtomicUsize` on the state, with the total re-synced from the players service on each connect.
- The trade tape is capped at 200 entries in memory; on startup it is seeded with the last 10 trades from the database.
- Order book flush interval is 50 ms; player-state refresh debounce is 75 ms.
- An order whose `side` is not exactly `"1"` or `"2"` is rejected with `Invalid side '{raw}'.` before the symbol check, before any idempotency claim and before `Trading::submit` (see "Deliberate behaviour changes"). This is a fix that already shipped; do not regress it while moving the `Order` arm.

## Left to the builder

- Whether `MarketView` uses one mutex or three.
- File-private helper names inside each module.

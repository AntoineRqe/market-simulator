# Web backend: implementation plan

Date: 2026-12-30
Status: ready to hand over
Scope: `crates/web/backend`, plus `crates/web/players`, `crates/web/frontend`, `deployment/` for phase B
Audience: the agent (or agents) implementing the two designs. You have not seen the conversation that produced them; everything you need is in this file and the two papers it points to.

## What you are building

Two pieces of work, in this order:

- **Phase A, restructure.** Reorganise `crates/web/backend` into feature modules with a service layer, typed DTOs and three trait boundaries, with **no change in observable behaviour** (except one deliberate change in the very last step). Design: [`backend-feature-modules-design.md`](backend-feature-modules-design.md).
- **Phase B, OIDC login.** Add an `OidcVerifier`, player provisioning, a Rauthy reference setup and a frontend PKCE flow. Local password mode stays the default and must not change. Design: [`oidc-login-design.md`](oidc-login-design.md).

The designs are the source of truth. This plan only sequences them, adds gates and collects the traps. If this plan and a design disagree, the design wins; tell the owner.

Step names below: **R1 to R8** are the restructure's steps 1 to 8, **O0 to O7** are the OIDC paper's steps 0 to 7. R5 is split into R5a and R5b, R8 into R8a, R8b and R8c, as in the paper.

## Read first (in this order)

1. `papers/backend-feature-modules-design.md`, all of it. Pay particular attention to "Anti-goals", "Behaviours to preserve", "Steps" and "Tests to add".
2. `papers/oidc-login-design.md`, all of it, but only after phase A is done.
3. Today's code: `crates/web/backend/src/{ws,fix_session,state,server,login,gateway,auth,order_book,player_client,lib}.rs`, `crates/web/players/{proto/players.proto,src/service.rs,src/players/}` and `src/main.rs`, `src/bin/gateway.rs`, `src/startup.rs` in the root crate (these three call into the backend and must keep compiling untouched).

## Ground rules

- **Behaviour-preserving means byte-preserving.** Event order, event JSON, FIX field layout, idempotency key and hash strings, log message text, metric names and every status code stay as they are. The one allowed exception is R8b.
- **Capture before you move.** For anything with a wire or storage format (every `WsEvent` and `BrowserCommand` variant, every `json!` response, `order_idempotency_key`, `order_request_hash`), write the golden test against **today's** output first, see it pass on the old code, then move the code and keep it passing.
- **No new dependencies in phase A.** Phase B may add `jsonwebtoken` to the backend (reuse the version `players` already uses) and `oidc-client-ts` to the frontend.
- **No `async-trait`, no `dyn` for `PlayerService`, `IdempotencyStore` or `TokenVerifier`.** Use return-position `impl Future<..> + Send` in the traits. The only `dyn` is the `ReportHandler` closure.
- **Do not name a module `grpc`.** It would shadow the external `grpc` crate. The module is `clients`.
- **Do not edit `src/` in the root crate** (except `use` lines if a type really moved; the `lib.rs` shims are there so that none move).
- **Do not fix anything you notice** that is not in the design (see "Behaviours to preserve"). Write it in the hand-over notes instead.
- Commits: one per step (R5 and R8 one per sub-step), message style `[Market Simulator] <what>`, matching `git log`. No co-author trailers. Work on a branch (`backend-restructure` for phase A, `oidc-login` for phase B). Do not push, merge or rebase onto anything; the owner does that.
- Never print, log or commit secrets, tokens or passwords. `.agent-scripts/` rules from the workspace policy apply if you need a long script; the Rauthy bootstrap script in O1 is a deliverable under `deployment/`, which is different.

## Environment and the gate every step must pass

Needs nightly Rust (`fix` uses `portable_simd`) and `protoc`. On this machine nightly is installed (not the default) and `protoc` is installed via Homebrew.

```sh
cargo +nightly check -p backend
cargo +nightly test -p backend
cargo +nightly build            # whole workspace, so src/ and the gateway binary are covered
```

All three green, with no new warnings introduced by your change, is the gate for every step. Phase B steps that touch `players` also run `cargo +nightly test -p players`, and frontend steps run the frontend build and its tests (see `crates/web/frontend/package.json`).

**Baseline first.** Before touching anything, run the gate once and note the existing test count and any pre-existing warnings, so you can tell your regressions from old noise. Current known state: `cargo +nightly test -p backend` passes with 3 tests (one in `metrics.rs`, two side-validation tests in `ws.rs`).

**What you cannot run.** The manual checks need the docker-compose stack and a browser; the Docker daemon was not running when the designs were written. Do not try to fake them. Produce the checklist (copied from the design, with check 5 including the `side: "3"` case) in your hand-over notes and stop at the owner gates below.

## Owner gates (stop here and report)

| Gate | After | Owner runs | Then |
|---|---|---|---|
| G1 | R7 | manual checks 1 to 10 of the restructure paper | owner says go for R8 |
| G2 | R8c | check 11, then merge phase A | phase B starts from the merged result |
| G3 | O4 and O6 | OIDC manual checks 1 to 4, 6 to 10, 12 once the `oidc` compose profile is up | owner says go for O7 |

If the owner asks you to run straight through, still report at each gate and keep going only if told to. Never merge your own branch.

## Phase A: restructure

Order is strict. R1 first; R2, R3, R4 touch different files but all rewrite `use` lines in `ws.rs`/`fix_session.rs`, so run them one after another, not in parallel.

### R1. Traits, fakes and the auth seam (size M)

- `clients/player.rs`: move `PlayerClient` from `player_client.rs` unchanged; add the `PlayerService` trait with one method per public method (list in the design), written as `fn x(&mut self, ..) -> impl Future<Output = ..> + Send`. `set_metrics`, `connect`, `from_channel` stay inherent. `PlayerClient` implements the trait.
- `trading/idempotency.rs`: `IdempotencyStore`, `DbIdempotencyStore` (calls `db::claim_idempotency_key` and `db::update_idempotency_key_response` unchanged), `InMemoryIdempotencyStore` under `#[cfg(test)]` with a switch to fail.
- A `FakePlayerService` for tests (configurable player state, `add_pending_order` result, `apply_fix_execution_report` failure).
- `auth.rs` becomes `auth/mod.rs`; add `auth/local.rs` with `Principal`, `AuthError`, `TokenVerifier`, `Verifier`, `LocalJwtVerifier`, `is_admin_user`. Remove the unused `SessionInfo`. Keep `MarketInfo`, `advertised_markets`, `admin_password`, `require_admin` as they are.
- Tests: the `auth/local.rs` list in the design.
- Nothing calls the new items yet, so expect `dead_code` warnings; silence them narrowly with `#[allow(dead_code)]` and a comment that R5/R6 removes it, or use the items in a test.
- Done when: gate green; `lib.rs` still exports what `src/` uses.

### R2. Pure helpers (size S)

- **First**, run today's `order_idempotency_key` and `order_request_hash` on at least four fixed inputs (include a symbol in lower case, a price with many decimals, a side of `"1"` and `"2"`, a non-ASCII clord id) and paste the outputs as string literals into tests. Only then move them.
- Create `trading/fix.rs` (`build_new_order_single`, `build_order_cancel_request`, `wrap`, `checksum`, `fix_now`, `next_seq`, `SEQ`, `SOH`), `trading/display.rs` (`pretty_fix`, `pretty_fix_for_display`, `classify_fix_msg`, `trim_fixed_decimal`), the hash functions, and `buy_check`/`sell_check` extracted as pure functions (`1e-9` tolerance preserved). Call sites in `ws.rs`/`fix_session.rs` switch to them, nothing else changes.
- Tests: the `trading/fix.rs`, hash, check and display items in the design. Do not assert absolute sequence numbers or timestamps.

### R3. `dto/ws.rs` (size M)

- Golden tests first, against today's JSON, for every `WsEvent` variant (with `recipient` omitted and present), every `BrowserCommand` variant (optional fields absent), `WsParams` with and without each field.
- Move `WsEvent`, `BrowserCommand`, `WsParams`, `TradeView`, `L3OrderView` into `dto/ws.rs` with definitions and serde attributes untouched. Add `PendingOrderDto` and `HoldingDto` with `From` impls; `WsEvent::PlayerState` switches to them. Test they serialize identically to the `players` types.
- `dto` imports only external crates and `players` types. Check this: no `use crate::trading|session|market_view|http` in `dto/`.
- Callers change `use` lines only.

### R4. `market_view` (size M)

- Move `order_book.rs` (everything except `L3OrderView`) to `market_view/order_book.rs`; create `MarketView` owning `OrderBookState` and the trade tape; move `update_backend_order_book_from_exec_report` (as `update_from_exec_report`, operating on `&mut SymbolOrderBook` internally), `OrderBookDebouncer`, `publish_dirty_order_books`, `ORDERBOOK_FLUSH_INTERVAL_MS`.
- Keep the **dirty-symbol set per session** (each session task has its own debouncer). Do not share it.
- Tests: the `market_view` list in the design (new order, partial fill, each terminal status, aggressor trade, tape cap 200, debouncer behaviour).

### R5a. `on_execution`, session boundary, `Services` (size L)

- Create `Trading<P, I>` with `Trading::new_cyclic(..) -> Arc<Self>` (`Arc::new_cyclic`), `SessionDeps { on_report, market_view, events }` and `ReportHandler` (boxed closure capturing a `Weak<Trading>`). If the `Weak` cannot upgrade, drop the report silently.
- Move the session reader task body into `Trading::on_execution` in today's order (7 steps in the design). Keep the quirk: in step 6 a non-finite or non-positive trade qty or price skips **only** the final `FixMessage` publication (and the tape and `Trades` event), exactly like today's `continue`; `trades` is still incremented, the `completed` response is still stored, the market view is still updated.
- `FIXSessionManager::get_or_create_session(username, &SessionDeps)` and `send_fix(username, bytes, &SessionDeps)`. The session layer is not generic. Mark the symbol dirty in the session's own debouncer right after `on_execution` returns.
- Introduce `Services` in place of `AppState`; it holds the `Verifier` (built from `LocalJwtVerifier` at startup). `Trading` and `Services` share one `Arc<tokio::sync::Mutex<PlayerClient>>`. The player lock is held for one player-service call at a time, never across idempotency or bus work.
- `submit` and `cancel` stay in `ws.rs` for now, reaching the idempotency map and session manager through temporary `pub(crate)` accessors on `Trading`.
- Hazards: futures spawned with `tokio::spawn` must be `Send` (this is why the traits use `impl Future + Send`); no `Arc` cycle (`Trading` to sessions to `Trading`); the session task must keep running after the WebSocket closes.

### R5b. `submit` and `cancel` (size L)

- Move the `Order` and `Cancel` arms into `Trading::submit(order, username, is_admin)` and `cancel(..)`, following the 11 steps in the design in the same order and with the same message texts. Remove the temporary accessors.
- The invalid-side check **stays in `ws.rs`'s `Order` arm, ahead of the symbol check and of any idempotency claim, so `submit` never sees a bad side** (it is already landed; do not regress it). It moves in R8a.
- `cancel` without a symbol defaults to `"AAPL"` (preserved quirk).
- Add the full lifecycle test list from the design (`#[tokio::test]`, a `broadcast` receiver on the bus collecting an ordered `Vec` of events compared as JSON). This is the main safety net; do not skip cases.

### R6. `http/` move, shims, `dto/rest.rs` (size L)

- Move `ws.rs` WebSocket loop, `login.rs`, `gateway.rs`, `server.rs` under `http/`. `ResetSeq`, `ClearBook`, `ResetTokens` stay in `http/ws.rs` as private helpers; `Disconnect`, `UiOrderLatency`, `GetPlayerState` stay as they are. The `BrowserCommand` to `trading::NewOrder` conversion lives only in `http/ws.rs`.
- `handle_socket` calls `services.verifier.verify(&token).await`, then checks `principal.username == username` (query param, case-sensitive). On any failure: the same `Status { connected: false, recipient: None }`, same log lines, return.
- `lib.rs` shims (`order_book`, `server`, `state`) and the `pub use` list so `backend::run_login_gateway`, `run_web_server`, `MarketInfo`, `order_book::OrderBookState`, `server::Metrics`, `state::EventBus` keep resolving. `Metrics` must be `pub` in `http/server.rs`.
- `dto/rest.rs`: golden tests against today's `json!` literals first; then `LoginResponse` (admin variant has `username: "admin"`, `is_admin: true`), `ErrorResponse`, `TradesResponse`, `GatewayErrorResponse`, `MarketLoginRequest`, `MarketLoginReply::from_payload` (lenient fallbacks: non-JSON body becomes `{}`, non-string `token` becomes `""`, non-bool `is_admin` becomes `false`), the moved gateway structs. The gateway's 401 passthrough stays a raw `serde_json::Value` (it forwards the **last** market's 401). Every status code unchanged. No `deny_unknown_fields`.
- Done when: `cargo +nightly build` still compiles `src/main.rs`, `src/bin/gateway.rs`, `src/startup.rs` **without edits**.

### R7. Docs (size S)

- Update `README.md` (crates table, backend description) and `papers/architecture.md` (Backend section) to the new layout. No unrelated doc fixes.
- Hand-over notes for **G1**: the manual checklist, the list of quirks you noticed but kept, and the final file tree of `crates/web/backend/src`.

**Stop at G1.**

### R8. Final, three separate commits (after G1)

- **R8a, typed `Side` (no behaviour change).** `Side { Buy, Sell }` with `as_fix()`; `NewOrder.side` becomes `Side`; move `is_valid_order_side` and `invalid_side_rejection` into the `BrowserCommand` to `NewOrder` conversion, publishing the same rejection before `submit` is called; replace `side == "1"`, `side == "2"` and `side.parse().unwrap_or(1)` in `Trading` with matches on `Side`. The rejection JSON must still be exactly `{"type":"fix_message","label":"REJECTED ✕ [C1]","body":"Invalid side '3'.","tag":"err","recipient":"alice"}`.
- **R8b, recipient envelope (deliberate change).** Remove `recipient` from `WsEvent::FixMessage` and `WsEvent::Status`; add `recipient: Option<String>` to `BusEvent`; `EventBus::publish_to(username, event)` next to `publish(event)`; switch every call site; filter in `handle_bus_event` on the envelope. Update golden tests (no `recipient` key in any variant) and make the lifecycle tests compare `(recipient, event)` pairs.
- **R8c.** Docs that mention recipient filtering (`crates/web/README.md`).

**Stop at G2** (owner runs check 11, merges).

## Phase B: OIDC login (starts after G2)

Before O1, confirm with the owner the six open questions in the OIDC paper's "Open questions". Until told otherwise, use the defaults in the paper: refuse-and-log on username collision with a local account; WebSocket subprotocol token transport; one audience for all markets; no mid-connection expiry handling; self-registration off in the reference IdP.

### O0. Prerequisite

Phase A merged; restructure check 2 passes. Nothing to implement.

### O1. Reference IdP, no app code (size M) *(independent; can start in parallel with anything, even phase A)*

- `deployment/rauthy/`: instructions, a bootstrap script using the admin API where practical, a `rauthy` service in `deployment/docker-compose.yml` behind an `oidc` compose profile so the default stack stays in `local` mode. Pin the image version when you do this and re-check Rauthy's current docs for: public client with S256 PKCE, JWT access tokens, custom user attribute `market_username` mapped into the access token through a custom scope, role `market-admin`, `roles` claim, immutable usernames, self-registration off, token lifetime 5 to 15 minutes. Where the paper's description of Rauthy no longer matches its docs, follow the docs and report the difference.
- Test users `alice` (player) and `root` (admin), development setup only.
- Verify by hand: decode an access token and record `iss`, `aud`, the username claim, the roles claim, the signing algorithm and the size. Put these in the hand-over notes; they fill the config values for O2 and O4.
- In parallel: find out whether the nginx image in `deployment/` is built against OpenSSL 3.5 or newer and negotiates `X25519MLKEM768`. Report the result and, if it does not, what to change. This is a deployment finding, not app code.

### O2. `OidcVerifier` (size L)

- `auth/oidc.rs`, config parsing (`AUTH_MODE` and the `OIDC_*` table), `Verifier::Oidc(Arc<OidcVerifier>)`. Steps 0 to 5 of the verifier exactly as written: size cap first, `none` and all `HS*` rejected before any key lookup, algorithm taken from the JWK and checked against `OIDC_ALLOWED_ALGS`, `kid` required, JWKS refetch on unknown `kid` rate-limited, `iss` exact, `aud` contains, `exp`/`nbf` with skew, `azp` equals the client id if present, username and roles by dotted-path claim, `is_admin` only from the role (never from the username).
- JWKS parsed key by key: unsupported `kty`/`alg` entries (for example `AKP`) are skipped and logged once.
- Startup: discovery with retry/backoff for `OIDC_STARTUP_TIMEOUT_SECS`, then exit with a clear error; issuer mismatch in the discovery document is a startup error; later refresh failures keep serving cached keys.
- Tests: the whole verifier and discovery list in the paper, with test key pairs checked in as fixtures (RSA and Ed25519) and a loopback axum JWKS server on `127.0.0.1:0`. No external network.
- Not wired to anything but the enum.

### O3. Players: `subject` and provisioning (size L)

- `players.proto`: `EnsurePlayer` RPC. `Player.subject: Option<String>` with `#[serde(default)]`. `PlayerService::ensure_player(username, subject)`; update `PlayerClient` and `FakePlayerService`.
- Rules from the paper: first login creates the player with `INITIAL_TOKENS`, `subject`, an `id_suffix` from SHA-256 of `sub` (4 uppercase hex chars) and a **random 32-byte** password hash; later logins require the same `subject`; an existing player without `subject` is refused and logged; `authenticate_or_register` refuses accounts that have a `subject`.
- **Do not reuse `ensure_player_exists` as it is** (it stores the hash of a fixed placeholder string, and a non-argon2 marker would be compared as plaintext).
- Tests: the players list in the paper. Run `cargo +nightly test -p players`.

### O4. Backend wiring (size M)

- `GET /api/auth/config` (market and gateway) with `AuthConfigResponse` in `dto/rest.rs` and a golden test per mode; `410 Gone` with `GatewayErrorResponse { error: "Password login is disabled.", code: "LOGIN_DISABLED" }` on `POST /api/login` in OIDC mode; `ensure_player` in `handle_socket` after verification and before `record_visit`, OIDC mode only, failure treated like a failed verification; subprotocol token transport (`Sec-WebSocket-Protocol: bearer, <token>`, server selects `bearer`; query-string token not accepted in OIDC mode; local mode unchanged).
- In OIDC mode `JWT_SECRET` and `MARKET_SIMULATOR_ADMIN_PWD` are ignored.
- Local mode must be provably unchanged: the existing golden tests stay green untouched.
- Check that no log line or nginx access-log format records the token or the query string.

### O5. Frontend (size L) *(can start once the `/api/auth/config` shape is fixed, using a mock; does not need O2 to run)*

- `oidc-client-ts` `UserManager` with PKCE S256, `automaticSilentRenew`, `WebStorageStateStore` on `sessionStorage`; `login.html` branches on `/api/auth/config` (local form untouched; OIDC shows "Sign in" and handles `?code=&state=`, shows IdP `error`/`error_description`); `auth.ts` returns the manager's current access token and the same token for every market in OIDC mode; no `auth_password` written, no credential handoff in the URL; `websocket.ts` uses the subprotocol form and fetches the current token on every reconnect, sending the user to sign in if renewal fails; logout is `signoutRedirect` plus clearing storage and closing sockets.
- Unit tests for the config-driven branch and per-market token selection.

### O6. Gateway (size S)

- Gateway serves `/api/auth/config`, disables credential proxying in OIDC mode, keeps it in local mode.

**Stop at G3.**

### O7. Docs (size S)

- `README.md`, `papers/architecture.md` (auth section), the environment-variable table, the deployment guide for registering redirect URIs, and the "using Keycloak instead" note with the values from the paper. Update the roadmap in `README.md` (move the web backend items to "Done").

## Things that will bite you

- Tokens: `jsonwebtoken` has no ML-DSA. Do not try to add it. The verifier only needs to be agile (allowed algorithms from config, tolerant JWKS).
- A WebSocket subprotocol header may only contain token characters; JWTs are fine. nginx forwards it by default but verify it (OIDC manual check 9).
- Keycloak-style issuer rules are the reason `OIDC_ISSUER` and `OIDC_DISCOVERY_URL` are separate settings; keep them separate.
- `Principal.username` still keys everything (players, FIX sessions, bus routing, idempotency `sender_id`). Do not re-key on `sub`.
- Admin in local mode: token claim **or** username `admin` (case-insensitive). In OIDC mode: IdP role only.
- `ResetSeq` only acknowledges and does nothing else. Keep it.
- Visitor counters stay `AtomicUsize`, re-synced from the players service on each connect.
- `cargo +nightly build` compiling the whole workspace is the check that you did not break `src/`. `cargo check -p backend` alone does not prove it.

## When to stop and ask

Stop and report, with the exact error or conflict, if:

- a golden test written against today's output cannot pass on today's code (the design's assumption about the current behaviour is wrong);
- keeping behaviour identical would require a new dependency in phase A, a trait beyond the three, or a change under `src/`;
- the compiler cannot prove a future `Send` after the shapes in the design (do not switch to `async-trait` or `dyn` on your own);
- a Rauthy setting in the paper does not exist or works differently;
- you find a real bug while moving code. Describe it, preserve it, and do not fix it in the same change.

## Hand-over notes (written at each gate)

Short and factual: what was done per step and its commit hash, the gate output (test counts, warnings), the manual checklist still to run and which checks it covers, quirks noticed but preserved, anything that deviated from the design and why.

## Definition of done

- **Phase A:** all R-steps committed on their branch, gate green, G1 and G2 passed, `src/` untouched, no `recipient` key in any `WsEvent` JSON, `ws.rs` reduced to the dispatch and admin helpers.
- **Phase B:** all O-steps committed, gate green, G3 passed, OIDC manual checks 1 to 12 passed by the owner, `AUTH_MODE=local` behaviour and tests unchanged, README roadmap updated.

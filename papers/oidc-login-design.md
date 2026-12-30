# OIDC login: browser redirect with PKCE, backend as resource server

Date: 2026-12-30
Status: draft, not yet implemented
Scope: `crates/web/backend`, `crates/web/players`, `crates/web/frontend`, `deployment/`
Depends on: `papers/backend-feature-modules-design.md` (the "Auth seam": `Principal`, `TokenVerifier`, `Verifier`, `LocalJwtVerifier`, and the `dto/` module). Do not start before that restructure has landed.

## Intent

Today a player logs in with a username and password. The first login registers the account. The players service mints an HS256 token and every market verifies it with the shared `JWT_SECRET`. The password is also kept in the browser's `sessionStorage` so the frontend can log in to the other markets through the gateway.

The goal is to let an external identity provider (Rauthy as the reference setup because it is small and post-quantum-ready; Keycloak or any OIDC-compliant provider that issues JWT access tokens also works, see "Provider choice") do the authentication, with these properties:

- The backend never sees a password in OIDC mode.
- The browser performs the Authorization Code flow with PKCE (public client, no client secret in the browser).
- The backend is a pure resource server: it verifies the IdP's access token and maps it to a `Principal`.
- One login covers all markets: the same access token is accepted by every market and the gateway no longer proxies credentials.
- Local password mode keeps working. It stays the default and is what development, CI and `tools/load_test.py` use.

## Goals

- Add `AUTH_MODE=local|oidc` (default `local`). In `local` mode nothing observable changes.
- Add an `OidcVerifier` that implements `TokenVerifier` and is selected at startup through the `Verifier` enum.
- Provision a player record on first OIDC login, tied to the token's `sub`.
- Decide admin from an IdP role, never from the username.
- Replace the browser's password handling with an OIDC client flow, including token refresh.
- Ship a reference IdP setup (Rauthy) in `deployment/` so the whole flow runs locally with `docker-compose`, and document what any other provider must provide.
- Stay crypto-agile: the verifier takes its algorithm list from configuration and tolerates key types it does not know, so ML-DSA (RFC 9964) can be enabled later without redesign (see "Post-quantum readiness").

## Non-goals

- No change to the matching pipeline, the FIX flow, trading logic, the event protocol or the metrics.
- No backend-mediated login (no password grant, no server-side code exchange, no backend session cookies). Chosen flow: browser redirect with PKCE.
- No token introspection, back-channel logout or revocation checks in this change. See "Known limits".
- No migration of existing local players to IdP accounts, and no account-linking UI. Linking is a manual, admin-run operation (see "Players and provisioning").
- No self-service user management in the application. Users, passwords, MFA and social logins are configured in the IdP.
- Moving the local login handler behind a port. In OIDC mode it is disabled, not abstracted.

## Anti-goals (a failure even if it compiles)

- Any code path in OIDC mode that accepts an HS256 token, a token with `alg: none`, or a token signed by a key not in the IdP's JWKS.
- Granting admin because the username is `admin`, in OIDC mode.
- Letting an OIDC user log in as, or take over, an existing local player.
- A change to local-mode behaviour: same endpoints, same responses, same tokens.
- Logging a token, a code, a refresh token or a password, at any level.

## Constraints

- The restructure's design rules apply to new backend code: no `async-trait`, no `dyn` for the verifier, events and DTO shapes unchanged. This paper may add crate dependencies (the restructure may not): `jsonwebtoken` to the backend (already in the tree through `players`; reuse the same version) and, in the frontend, `oidc-client-ts`. `reqwest` is already a backend dependency and is used for discovery and JWKS.
- All identities in the system are still keyed by `username` (player store, FIX sessions, bus routing, idempotency `sender_id`). In OIDC mode `Principal.username` is taken from a configurable claim (default `preferred_username`) and `Principal.subject` carries `sub`. Re-keying everything on `sub` is out of scope.
- TLS terminates at nginx in front of the markets and the gateway. The IdP must be reachable by the browser at a public HTTPS URL.

## The flow

```text
 Browser                         Gateway/Market              IdP (Rauthy)          Players service
    |  GET /api/auth/config  ------->|                          |                        |
    |  <-- {mode:"oidc", issuer, client_id, ...}                |                        |
    |  generate code_verifier, state, nonce                     |                        |
    |  redirect /authorize?code_challenge=S256(...)  ---------->|                        |
    |                                       user logs in, MFA, etc.                       |
    |  <-- redirect {gateway}/?code=...&state=...  -------------|                        |
    |  POST /token (code + code_verifier)  -------------------->|                        |
    |  <-- access_token (+ refresh_token, id_token)             |                        |
    |  WebSocket /ws  (access token)  ->|                       |                        |
    |                                   | verify signature, iss, aud, exp (cached JWKS)  |
    |                                   | Principal{username, subject, is_admin}         |
    |                                   | EnsurePlayer(username, subject) -------------->|
    |  <-- status, player state, order books, ...               |                        |
    |  ... before expiry: refresh_token grant (browser -> IdP) -> new access token       |
```

1. The login page asks the page host for `GET /api/auth/config`. In `local` mode it answers `{"mode":"local"}` and the existing password form is shown. In `oidc` mode it answers `{"mode":"oidc","oidc":{"issuer","client_id","scopes","audience"}}` and the page shows a "Sign in" button.
2. `oidc-client-ts` (`UserManager`, `response_type: "code"`) does discovery, generates `code_verifier`, `state` and `nonce`, and redirects. PKCE method is S256 only.
3. The redirect URI is the login page itself (`{public base}/`), which completes the exchange and then navigates to `/app`. No new gateway route is needed. Every deployment's exact URI is registered at the IdP.
4. The access token is kept by the client library (`sessionStorage`, same exposure as today's token) and handed to every market. All markets accept the same token, so `marketTokens` is filled with the same value for each market and the cross-market re-login path in `getMarketAuthToken` is not used.
5. Silent renewal uses the refresh token (rotation enabled at the IdP where supported) shortly before expiry. A reconnecting WebSocket always asks the library for the current token.

## Backend design

### `OidcVerifier` (`auth/oidc.rs`)

Added as the second variant of `Verifier`: `Oidc(Arc<OidcVerifier>)`. `verify(token)`:

0. Reject any token longer than `OIDC_MAX_TOKEN_BYTES` (default 8192) before parsing anything.
1. Decode the header. Reject unless `alg` is in `OIDC_ALLOWED_ALGS` (default `RS256,ES256,EdDSA`) and equals the algorithm of the key found, and `kid` is present. `none` and all `HS*` algorithms are rejected before any key lookup, and can never be added to the allowed list. The expected algorithm comes from the JWK, never from the token header. This closes the algorithm-confusion attack.
2. Find the key by `kid` in the cached JWKS. On an unknown `kid`, refetch the JWKS once, rate-limited (at most once per `OIDC_JWKS_MIN_REFRESH_SECS`, default 30). A token with a random `kid` must not cause a fetch per request.
3. Verify the signature and the registered claims: `iss` exactly equal to `OIDC_ISSUER`, `aud` containing `OIDC_AUDIENCE`, `exp` and `nbf` with `OIDC_CLOCK_SKEW_SECS` leeway (default 60). If `azp` is present it must equal `OIDC_CLIENT_ID`.
4. Map claims to a `Principal`: `username` from `OIDC_USERNAME_CLAIM` (a dotted path, default `preferred_username`, must resolve to a non-empty string in the **access token**), `subject` from `sub`, `is_admin` true only if `OIDC_ADMIN_ROLE` is in the array at `OIDC_ROLES_CLAIM` (a dotted path, default `roles`). Per-provider values are in "Provider choice". `is_admin_user` and the `admin`-username rule are **not** used here.
5. Any failure becomes `AuthError::Invalid(reason)`: logged server-side (reason only, never the token), invisible to the browser, which receives the same `Status { connected: false }` as today.

JWKS lifecycle: loaded at startup through the discovery document. If the IdP is not reachable at startup the backend retries with backoff for `OIDC_STARTUP_TIMEOUT_SECS` (default 60, to tolerate the IdP starting after the market in docker-compose) and then exits with a clear error. After startup, fetch failures keep serving the cached keys (stale-while-error) and are logged and counted.

The JWKS is parsed key by key: the document is read as JSON, and each entry is deserialized on its own. An entry with a `kty` or `alg` the verifier does not support (for example an `AKP` ML-DSA key before support exists, or an RSA key whose algorithm is not allowed) is skipped and logged once, and the other keys stay usable. A provider that starts publishing a new key type must not take login down.

Discovery and the expected issuer are separate settings, because some providers (Keycloak is the known case) put the hostname they were *called with* in `iss`: the browser reaches `https://id.example.com/...` while the backend may reach `http://idp:8080/...`. `OIDC_ISSUER` is the value that must appear in `iss` (the public URL); `OIDC_DISCOVERY_URL` optionally overrides where discovery is fetched. Where a provider supports it, pin its public hostname so `iss` is stable.

### Configuration

| Variable | Default | Meaning |
|---|---|---|
| `AUTH_MODE` | `local` | `local` or `oidc`. Anything else is a startup error. |
| `OIDC_ISSUER` | required in oidc | expected `iss` |
| `OIDC_DISCOVERY_URL` | `{issuer}/.well-known/openid-configuration` | where to fetch discovery |
| `OIDC_AUDIENCE` | required in oidc | required `aud` entry, one value shared by all markets (for example `market-simulator`) |
| `OIDC_CLIENT_ID` | required in oidc | client id given to the browser; also the expected `azp` |
| `OIDC_ALLOWED_ALGS` | `RS256,ES256,EdDSA` | signature algorithms the verifier accepts; `ML-DSA-44` and friends become valid values when support lands |
| `OIDC_MAX_TOKEN_BYTES` | `8192` | tokens larger than this are rejected before parsing; sized to carry an ML-DSA token |
| `OIDC_USERNAME_CLAIM` | `preferred_username` | dotted path of the claim that becomes `Principal.username`; must be present in the access token |
| `OIDC_ADMIN_ROLE` | `market-admin` | role that makes `is_admin` true |
| `OIDC_ROLES_CLAIM` | `roles` | dotted path to the roles array (Keycloak: `realm_access.roles`) |
| `OIDC_CLOCK_SKEW_SECS` | `60` | leeway on `exp` and `nbf` |
| `OIDC_JWKS_MIN_REFRESH_SECS` | `30` | minimum interval between key refetches |
| `OIDC_STARTUP_TIMEOUT_SECS` | `60` | how long to retry discovery at startup |

In `oidc` mode `JWT_SECRET` and `MARKET_SIMULATOR_ADMIN_PWD` are ignored.

### HTTP surface in each mode

| Endpoint | `local` | `oidc` |
|---|---|---|
| market `POST /api/login`, gateway `POST /api/login` | as today | `410 Gone`, `GatewayErrorResponse { error: "Password login is disabled.", code: "LOGIN_DISABLED" }`. Creates no accounts. |
| `GET /api/auth/config` (market and gateway) | `{"mode":"local"}` | `{"mode":"oidc","oidc":{...}}` |
| `GET /api/markets`, `GET /api/trades`, `/metrics` | as today | as today |
| `GET /ws` | `LocalJwtVerifier` | `OidcVerifier`, then provisioning |

`AuthConfigResponse` is a new DTO in `dto/rest.rs` with a golden test per mode. It contains only public values.

### WebSocket token transport

Today the token travels in the query string (`?token=...&username=...`), where proxies and access logs can record it. IdP access tokens are larger and more sensitive, so in OIDC mode the frontend offers the token as a WebSocket subprotocol: `new WebSocket(url, ["bearer", accessToken])`. The server selects `bearer`, reads the token from `Sec-WebSocket-Protocol`, and does not accept a query-string token in OIDC mode. Local mode keeps accepting the query string unchanged (and may accept the subprotocol form too). JWTs only contain characters that are valid in a subprotocol token. The `username` query parameter stays and is still compared with the verified username. nginx passes the header by default; this is verified in the manual checks.

### Players and provisioning

`PlayerService` (restructure design) gains one method, `ensure_player(username, subject) -> Result<PlayerProfile { id_suffix, created }, String>`, backed by a new `EnsurePlayer` RPC in `players.proto`. It is called in `handle_socket` right after a successful verification and before `record_visit`, in OIDC mode only. Failure is treated like a failed verification (same `Status { connected: false }`).

Player store changes:

- `Player` gains `subject: Option<String>` with `#[serde(default)]`, so the existing rows deserialize unchanged. A non-null `subject` marks the account as externally managed.
- First login (no player with that username): create the player with `INITIAL_TOKENS`, `subject` set, and a password hash of 32 random bytes. The existing `ensure_player_exists` must **not** be reused as is: it stores the hash of the fixed string `"admin-session-placeholder"`, so in local mode anyone typing that string would be logged in as that player. A non-argon2 marker value (such as `"!"`) would be worse, because `verify_or_upgrade_password` compares non-argon2 stored values as plaintext.
- Later logins: the stored `subject` must equal the token's `sub`. A mismatch is refused and logged, and is not silently re-linked.
- An existing player with **no** `subject` (a local account) is refused for OIDC login with the same log line. This is what stops an IdP user named `alice` from inheriting the local `alice`. Linking a local account to an IdP identity is a manual operation: set `subject` on the row (SQL or a one-off command in the players service) after confirming they are the same person.
- `authenticate_or_register` (local login) refuses accounts that have a `subject`, so a provisioned account cannot be entered with a guessed password if local mode is ever switched on again.
- `id_suffix` for a provisioned player is computed once at creation from `subject` (uppercase hex, 4 characters, taken from the SHA-256 of `sub`) and stored. It is only a uniqueness aid for ClOrdIDs and, as today, is not checked for collisions. Local players keep the suffix derived from their password hash.

Because player records still key on `username`, the IdP must make usernames immutable (Rauthy's default; Keycloak: turn "Edit username" off). If the IdP username for a `sub` ever changes, the stored `subject` no longer matches the record for the new name, so the login is refused instead of creating a duplicate. That is the intended failure mode.

### Admin

In OIDC mode `Principal.is_admin` is true only when the IdP role is present. The `admin` username has no special meaning, `MARKET_SIMULATOR_ADMIN_PWD` is not consulted and the admin login branch does not exist. `require_admin` and the admin commands are unchanged: they only see the resolved bool. Revoking the role takes effect on the next connection, not on an open socket (see "Known limits").

## Frontend design

- `auth.ts` gains an OIDC branch built on `oidc-client-ts` (`UserManager` with PKCE, `automaticSilentRenew`, `WebStorageStateStore` on `sessionStorage`). `getAuthToken()` returns the manager's current access token.
- `login.html`: calls `/api/auth/config`; local mode keeps today's form untouched; OIDC mode shows a single "Sign in" button and handles `?code=&state=` on load (`signinRedirectCallback`), then goes to `/app`. Errors from the IdP (`error`, `error_description` in the callback) are shown on the page.
- In OIDC mode `auth_password` is never written, the URL handoff of credentials to `/app` is not used, and `getMarketAuthToken` returns the same access token for every market.
- `websocket.ts`: in OIDC mode use the subprotocol form above; on reconnect always fetch the current token from the manager first. If renewal fails, send the user back to sign in.
- Logout calls the manager's `signoutRedirect` (RP-initiated logout), clears storage and closes the sockets.

## Provider choice

What the application needs from an IdP (anything that provides all of these works, nothing else is assumed):

1. Authorization Code flow with PKCE S256 for a public client, and the refresh-token grant.
2. **JWT** access tokens (verifiable offline against the JWKS). An IdP that issues opaque access tokens would need an introspection call per connection, which this design does not include.
3. In the access token: `iss`, `aud`, `exp`, `sub`, a stable username claim, and a roles or groups array.
4. A discovery document and a JWKS endpoint.
5. Immutable usernames, and an admin UI or API to create users.

State of the candidates on 2026-12-30 (idle memory figures are single third-party or self-reported readings, no load):

| Provider | Idle RAM | Access-token claims | Signing | ML-DSA (post-quantum) |
|---|---|---|---|---|
| **Rauthy** (reference) | about 35 to 57 MB | `roles` and `groups` arrays; `preferred_username` is **not** in the access token (id token only, with `profile`); `aud` is the client id plus configured default audiences | EdDSA default per client; RS256 available | merged 2026-12-04 behind an opt-in flag (`pqc_signatures_enabled`), ML-DSA-44 and 65 for signing; its maintainer advises against using it yet |
| Authelia | about 92 MB | file or LDAP users, no admin UI; JWT access-token profile to be verified at implementation | RS256 and others | ML-DSA JOSE signatures since 4.39.21 (2026-09-03); a fix for unusable ML-DSA access tokens landed 2026-12-27 |
| Pocket ID | about 18 to 64 MB | passkey-only login (no passwords) | not evaluated | not evaluated |
| Dex | about 25 to 50 MB | static passwords or upstream connectors, no user admin | not evaluated | not evaluated |
| Keycloak | 1 GB or more | `preferred_username` in the access token, roles at `realm_access.roles`, needs an audience mapper | RS256 and others | no released support; tracked upstream, targeted for Keycloak 27 |

Why Rauthy: it is the smallest option that has password and passkey login, an admin UI, public-client PKCE with refresh tokens, JWT access tokens with a roles claim, per-client choice of signing algorithm, and an ML-DSA path that is already implemented. Pocket ID would force every player to enrol a passkey. Authelia and Dex have no user-management UI. Keycloak has no post-quantum signing release.

Per-provider settings:

| Setting | Rauthy | Keycloak |
|---|---|---|
| `OIDC_AUDIENCE` | the client id (it is in `aud` by default) | a dedicated audience added with an audience mapper (the default `aud` is `account`) |
| `OIDC_USERNAME_CLAIM` | a custom attribute mapped into the **access token** through a custom scope, for example `custom.market_username` (or the claim name if `claims_at_root` is set) | `preferred_username` |
| `OIDC_ROLES_CLAIM` | `roles` | `realm_access.roles` |
| `OIDC_ALLOWED_ALGS` | `EdDSA` (the client default), or `RS256` if the client is set to it | `RS256` |
| Notes | the `profile`-scope `preferred_username` exists only in the id token since v0.33.0 | pin the public hostname so `iss` is stable; turn "Edit username" off |

If a provider cannot put a username into the access token, the fallback is to read it from the userinfo endpoint once per connection. That is not implemented here; the decision is to use a custom attribute mapped into the access token (see "Decisions taken").

## Reference IdP setup (Rauthy)

Committed under `deployment/rauthy/` as step-by-step instructions plus a script that uses the admin API where practical:

- Client `market-simulator-web`: confidential **off** (public client; S256 PKCE is then required by Rauthy), flows `authorization_code` and `refresh_token` only, allowed scopes `openid`, `profile`, `roles` and one custom scope that carries the username attribute into the access token, exact redirect URIs and allowed origins per deployment (for example `http://localhost:9875/` for dev), access token lifetime 5 to 15 minutes.
- A custom user attribute `market_username` (set equal to the login name) mapped by a custom scope into the access token. Usernames immutable (the default).
- Role `market-admin`, assigned to an admin test user. Test users `alice` (player) and `root` (admin) exist in the dev setup only. Self-registration off by default.
- `docker-compose.yml`: a `rauthy` service (image version pinned at implementation time, embedded database, memory settings from its tuning guide), and the markets and gateway given the `OIDC_*` variables behind a compose profile so the default stack stays in `local` mode.
- A short "using Keycloak instead" note with the values from the table above. It is documented, not shipped.

## Post-quantum readiness

Where post-quantum matters for this system, in order of urgency:

1. **TLS key exchange (urgent).** Recorded traffic can be decrypted later if the key exchange is broken, so login traffic, tokens and trading sessions should use a hybrid key exchange now. This is independent of the IdP and of OIDC. The hybrid group `X25519MLKEM768` is the standard choice and is on by default in current Chrome, Edge, Firefox and Safari 26. nginx negotiates it automatically when built against OpenSSL 3.5 or newer with TLS 1.3 (check `nginx -V`; many distributions and base images still ship OpenSSL 3.0). Rust TLS (`rustls` 0.23.27 or newer with the `aws-lc-rs` provider) enables it by default; the `ring` provider does not. This is a deployment requirement here, not application code: build or pick an nginx image with OpenSSL 3.5+, restrict to TLS 1.3 if older clients are not needed (TLS 1.2 connections stay classical), and record the negotiated group in the access log (`$ssl_curve`).
2. **Token signatures (not urgent, but prepare).** A signature cannot be attacked retroactively: forging a token needs a quantum computer at the time of use, and access tokens live minutes. The exposure is the IdP's long-lived signing key. ML-DSA for JOSE is now a standard (RFC 9964, May 2026; key type `AKP`, algorithms `ML-DSA-44`, `ML-DSA-65`, `ML-DSA-87`), and the SLH-DSA companion was approved by the IESG on 2026-12-17. Support in the ecosystem is new and young, so the decision is to be **ready, not enabled**.
3. **Symmetric and hash primitives (no action).** The local HS256 token, Argon2 password hashing and the PKCE SHA-256 challenge are not broken by quantum computers at current sizes. The only action is to keep `JWT_SECRET` at 256 bits or more (the development fallback is not acceptable outside development).
4. **Passkeys and WebAuthn** are an IdP and authenticator matter and need nothing from this codebase.

What readiness requires in the design (all already reflected above):

- **Algorithm agility.** The allowed algorithms are configuration (`OIDC_ALLOWED_ALGS`), and the algorithm used is the one on the JWK, including the `alg` member of an `AKP` key. Adding ML-DSA is a new arm in one function plus a library that can verify it.
- **Tolerant JWKS parsing.** Unknown key types are skipped, not fatal (see the verifier).
- **A token size budget.** An ML-DSA-44 signature is 2420 bytes and ML-DSA-65 is 3309, so a token is roughly 4 to 5 KB (Rauthy quotes about 4.9k characters for ML-DSA-65). Consequences: tokens must not travel in URLs (the OIDC-mode subprotocol transport already avoids the query string; this makes it a requirement); nginx must allow it (`large_client_header_buffers 4 16k`, checked in the manual list); the verifier rejects anything above `OIDC_MAX_TOKEN_BYTES`; and RP-initiated logout, which puts `id_token_hint` in the URL, must not send a post-quantum id token that way (one provider already returns 431 for this, and fixed access-token bugs on 2026-12-27). Decide the logout shape when enabling it.
- **Library.** The backend verifier is built on `jsonwebtoken`, which has no ML-DSA yet (an open pull request adds ML-DSA-44/65/87 and `AKP` keys, waiting on its next major release). `jwt-simple` (ML-DSA since 0.13) and `jose-rs` (opt-in `post-quantum` feature, also composite algorithms from a draft) already have it. JWS verification is not hand-rolled. The `TokenVerifier` port keeps this swap inside `auth/oidc.rs`.
- **Migration path.** (1) Today: EdDSA or RS256 tokens. (2) When a verified library release and an IdP release you trust both exist: add `ML-DSA-44` to `OIDC_ALLOWED_ALGS`; the IdP publishes classical and ML-DSA keys side by side, so nothing breaks. (3) Switch the IdP client's signing algorithm to ML-DSA-44; old tokens expire within minutes. (4) Later remove the classical algorithms from the list. Hybrid or composite JWS algorithms are still drafts and are not planned.
- **Enablement trigger (decided).** ML-DSA token signing is enabled only when both conditions hold:
  1. The backend can verify ML-DSA through a stable `jsonwebtoken` release, or through a deliberate switch to another maintained JOSE library (inside `auth/oidc.rs`; the `TokenVerifier` port and callers do not change).
  2. The IdP ships ML-DSA signing in a release that its own maintainers recommend for production use (for Rauthy: the opt-in flag is no longer described as "do not use yet").

  There is no calendar date. Until both hold, `OIDC_ALLOWED_ALGS` stays classical. When both hold, follow the migration path above, starting with a test run of the manual checks that use a ~6 KB token.
- **Not now:** switching on ML-DSA signing in any IdP. The Rauthy maintainer's own advice is not to use it yet (very large tokens, few clients), and Authelia's access-token fix is days old.

## Security notes

- PKCE with S256, `state` and `nonce` validated by the client library; no implicit flow; redirect URIs matched exactly by the IdP.
- Algorithm pinned from the JWK and checked against `OIDC_ALLOWED_ALGS`; `kid` required; `iss`, `aud`, `exp` mandatory; bounded skew; JWKS refetch rate-limited; token size capped.
- TLS in front of the services uses a hybrid post-quantum key exchange (see "Post-quantum readiness").
- No token, code or password in any log line. The existing debug log of the raw browser command does not include tokens (they are not in the command), but the WebSocket request URL must be checked: confirm the `tower-http` layers and nginx access logs do not record the query string once local mode stops being the only path.
- Players provisioned from OIDC have an unguessable local password hash and are marked with `subject`, so the local login cannot reach them.
- Auth failures are logged with the reason and the `sub` if known, never the token.

## Known limits (accepted for v1)

- A token is verified when the WebSocket is opened. An open socket stays open after the token expires, the user is disabled or loses the admin role, exactly as today with the 24-hour HS256 token. Closing sockets at expiry would disconnect every user every few minutes with short-lived tokens, so it is not done. A back-channel logout endpoint or a periodic re-check can follow later.
- Tokens live in `sessionStorage`, with the same XSS exposure as today's token (the password exposure is gone).
- Usernames longer or with characters the FIX engine or the order-book key would not accept are not rejected here: the username claim is trusted as a name. IdP policy should restrict it.
- Players keep keying on `username` rather than `sub`.

## Tests

Backend, no external network (loopback test servers only):

- `OidcVerifier` against test key pairs checked in as fixtures (one RSA, one Ed25519), with the JWKS served by an in-test axum server on `127.0.0.1:0`: valid token (for each key type) gives the expected `Principal`; a token whose `alg` is not in `OIDC_ALLOWED_ALGS` is rejected even with a valid signature; a token above `OIDC_MAX_TOKEN_BYTES` is rejected without parsing; a JWKS that also contains an `AKP` key and a key of an unknown `kty` still verifies tokens signed by the supported keys (unsupported entries skipped, logged once); wrong `iss`; wrong `aud`; expired; `nbf` in the future; missing `kid`; unknown `kid` triggers exactly one refetch and a second unknown `kid` within the minimum interval triggers none; `alg: none`; an HS256 token whose secret is the public key bytes (algorithm confusion) is rejected; a token signed with another key is rejected; `azp` mismatch; role present gives `is_admin: true`, role absent or user named `admin` without the role gives `false`; an empty or missing username claim is rejected; dotted-path overrides work for both the username and roles claims (for example `custom.market_username` and `realm_access.roles`).
- Discovery: issuer mismatch between the document and `OIDC_ISSUER` is a startup error; unreachable IdP is retried then fails after the timeout; stale keys keep working when a refresh fails.
- Config: `AUTH_MODE=oidc` without a required variable fails at startup with the variable name.
- `AuthConfigResponse` golden JSON for both modes; the disabled `/api/login` returns 410 with the documented body in OIDC mode and behaves as today in local mode.
- Players: first login creates a player with `subject`, `INITIAL_TOKENS` and an `id_suffix` derived from `sub`; second login with the same `sub` is accepted and creates nothing; different `sub` for the same username is refused; a local player without `subject` is refused; `authenticate_or_register` refuses a provisioned account; provisioned accounts cannot be entered with the placeholder string or an empty password.
- Subprotocol transport: token read from `Sec-WebSocket-Protocol` in OIDC mode, a query-string token is ignored in OIDC mode, and local mode still accepts the query string.

Frontend: unit tests for the config-driven branch (local form versus sign-in button) and for token selection per market in each mode.

## Manual checks

Against the compose stack with the `oidc` profile:

1. Sign in as `alice` through the IdP, land on `/app`, connect to every market with the same token, see player state and order books, place and cancel an order.
2. `alice` is not admin; admin commands are refused with the `ADMIN ONLY` message. `root` can run `ResetTokens` and `ClearBook`.
3. A user whose username is `admin` but who lacks the role is not admin.
4. Reload the page: the session survives. Wait past the access-token lifetime with the tab open: renewal happens and a reconnect succeeds.
5. Sign out: storage is cleared, sockets close, going to `/app` sends the user to sign in.
6. `POST /api/login` returns 410 on the gateway and on the markets.
7. A hand-forged HS256 token signed with the old `JWT_SECRET`, an expired token and a token from another issuer or for another audience are all rejected with `connected: false`.
8. A local player (created earlier in local mode) cannot be entered by an IdP user of the same name.
9. The WebSocket upgrade goes through nginx with the subprotocol header intact, and no token appears in nginx or backend logs.
10. Through nginx, a WebSocket upgrade carrying a roughly 6 KB token (a test token padded to that size) is accepted, so the proxy header limits can carry a post-quantum token later; a token above `OIDC_MAX_TOKEN_BYTES` is refused.
11. `openssl s_client -connect <host>:443 -groups X25519MLKEM768` negotiates the hybrid group (OpenSSL 3.5 or newer on the client), and the nginx access log shows it in `$ssl_curve`.
12. Switch back to `AUTH_MODE=local` (default profile): login form, registration on first login, tokens and the load test behave as before.

## Steps

0. Prerequisite: the restructure, including the auth seam, has landed with check 2 of its manual list passing.
1. `deployment/rauthy/` (instructions, bootstrap script, compose service and profile). No application code. Verify by hand that an access token carries the right `iss`, `aud`, username claim and roles claim, and note its size and signing algorithm. In parallel, check that the nginx image in use is built against OpenSSL 3.5 or newer and negotiates `X25519MLKEM768` (this part does not depend on anything else here).
2. `OidcVerifier`, configuration parsing and `Verifier::Oidc`, with the verifier tests. Not yet wired to anything but the enum.
3. Players: `subject` field, `EnsurePlayer` RPC, `PlayerService::ensure_player`, provisioning rules, tests.
4. Backend wiring: `/api/auth/config`, the `410` on `/api/login` in OIDC mode, `ensure_player` in `handle_socket`, subprotocol token transport. Local mode proven unchanged by its existing tests and golden JSON.
5. Frontend: `oidc-client-ts`, login page branch, token handling per market, reconnect, logout. Remove password persistence in OIDC mode.
6. Gateway: serve `/api/auth/config`, disable credential proxying in OIDC mode; keep it for local mode.
7. Docs: README and `papers/architecture.md` (auth section), the environment variable table, and the deployment guide for registering redirect URIs.

Each step ends with `cargo +nightly check`, `test` and `build`, and the frontend build. The owner runs the manual checks once the stack with the `oidc` profile is up.

## Open questions

1. **Linking policy.** Default here is refuse-and-log for any username collision with a local account. Alternative: let an admin approve a link from the UI. Decide before step 3.
2. **Token transport.** The subprotocol form is proposed for OIDC mode. If an intermediary strips `Sec-WebSocket-Protocol`, fall back to the query string with log redaction.
3. **One audience for all markets** (assumed) versus one per market. One audience keeps a single token; per-market audiences need one token per market and bring back the cross-market flow.
4. **Mid-connection expiry.** Accepted as a known limit; revisit if revoking access quickly matters.
5. **IdP hosting and ownership.** Who runs the production IdP, and who owns its client and user configuration.
6. **Self-registration.** Whether strangers may create IdP accounts. Every IdP user who can log in is auto-provisioned with `INITIAL_TOKENS` on first connect.

## Decisions taken

- **Username source.** A custom attribute (`market_username`) mapped into the access token through a custom scope; no userinfo call. Rauthy keeps `preferred_username` out of the access token, which is why the mapping is needed. Reading userinfo once per connection stays a documented fallback only: it adds a network call and a second failure point.
- **Post-quantum timing.** ML-DSA token signing is "ready, not enabled", with the two-part trigger in "Post-quantum readiness" (verifier library support and an IdP release its maintainers recommend for production). No calendar date.

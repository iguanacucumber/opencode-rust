# R19-M10 — auth surface audit vs upstream v2.5.1

Round 19, subagent M10. Docs only: no `src/` edits, no `cargo`
build/test/format (memory: `no cargo`). Fake credentials only; no real
`auth.json` / `service.json` / `secrets.env` value was read, printed or
replayed.

**Bottom line:** the normal `/api/*` Basic gate is structurally close to
upstream, including `auth_token` precedence, the browser challenge rule,
the 401 body, and the cross-site matrix. It is **not** an equivalent auth
boundary yet:

1. the ticket exemption is substring-based, so two *ticket-minting*
   endpoints are reachable without a password (arbitrary workspace file
   read; client-MCP attach);
2. remote-access policy is enforced only on `/api/pair` and
   `/auth/connect`, not on remote peers or paired sessions elsewhere;
3. the main gate still keys only on `OPENCODE_RUST_PASSWORD`, while other
   handlers accept other env names, so a password set under those names
   leaves the API open;
4. pairing codes are 20-bit and the browser cookie/session flow is absent
   or much shorter-lived than upstream.

## Snapshot and method

- Audit date **2026-12-13**. Our HEAD
  `7ae1ce60b39888c775b935b58f6d4b0171b0aa58`, dirty working tree from
  parallel r19 agents. Line refs below are working-tree at read time;
  function names are the stable anchor.
- Upstream clone `/tmp/opencode/upstream` at
  `d98c6c183c72d0f9aa66108721b2a27c04936df2`, tag **v2.5.1**
  (2026-12-09).
- Probe binary: reused `target/release/opencode-rust`, sha256
  `7f5584e2f1b9b8d4c02fe7a1b05b2aa3a038ae849bc0c3793e4adae296145e70`,
  mtime 09:52. `src/main.rs` / `src/routes_misc.rs` are newer
  (10:10/10:12), so this is a black-box probe of that binary plus a
  source read; the auth blocks cited below match the observed binary
  behavior. **No rebuild was done.**
- Probe servers, sequential (never parallel), loopback or
  `0.0.0.0` **only on this host**, temp dirs under
  `/tmp/opencode/r19-auth*`, ports 48219-48221, fake password
  `r19-fake-pw` (not a real secret), throwaway DB/XDG dirs. Servers
  stopped after probing.
- Route inventory source: every `.route(...)` template in
  `src/main.rs` + `src/routes_misc.rs` (177 unique `/api` templates plus
  `/auth/connect/{code}`), path params replaced with `x`.

## 1. Upstream model (source of truth)

| Upstream file | Behavior |
|---|---|
| `packages/server/src/auth.ts:14-15` | Session cookie max age 400 days; file-ticket TTL 1 h. |
| `packages/server/src/auth.ts:42-52` | Auth required iff password is Some/non-empty; credentials must use username `opencode`; password equals server password **or** a valid signed session. |
| `packages/server/src/auth.ts:58-68` | `issueSession` / `verifySession`: stateless `<seconds>.<HMAC>` token, key derived from the server password; password rotation revokes all sessions. |
| `packages/server/src/auth.ts:74-91` | File tickets are HMAC-signed over expiry **and exact machine path**, not random store ids. |
| `packages/server/src/auth.ts:98-105` | Cookie name `opencode_session_<port>`; browser cookies are scoped by host+port. |
| `packages/server/src/middleware/authorization.ts:20` | `AUTH_TOKEN_QUERY = "auth_token"`. |
| `packages/server/src/middleware/authorization.ts:56-62` | Query `auth_token` (itself the base64 credential) wins over `Authorization`; both decode as `Basic` credentials. |
| `packages/server/src/middleware/authorization.ts:68-79` | Challenge only when `Sec-Fetch-Mode` is absent or `navigate`; challenge string `Basic realm="Secure Area"`; 401 body `{_tag:"UnauthorizedError","message":"Authentication required"}`. |
| `packages/server/src/middleware/authorization.ts:81-105` | Password/session accepted via Basic or the port-scoped session cookie; cookie is refused when `Origin` host differs from `Host`. |
| `packages/server/src/middleware/authorization.ts:107-157` | Route-scoped exemptions only: GET ordinary/persistent PTY connect with `ticket`; GET client-MCP with `ticket`; pairing connect; machine-file **read** GET/HEAD with a ticket verified against the parsed path; browser-tunnel upgrade with `x-opencode-browser-ticket`; machine-link WS upgrade. |
| `packages/server/src/remote-access.ts:19-53` | Global `RemoteAccess.layer`, after config load: if `experimental.server.pair` matches `deny`, a request from a non-loopback peer **or** a paired session/cookie gets `403 {"_tag":"ForbiddenError","message":"Blocked by configuration policy: remote access is turned off"}`. Local password requests still pass; password wins over a stale pairing cookie. |
| `packages/server/src/process.ts:151-176` | Real server process refuses to start without a password; the API/openapi dispatch is authed before routing (static frontend paths remain public through the frontend transform). |
| `packages/server/src/process.ts:302-340` | Pre-router auth: `/api/info` before ready is authed; pairing connect, PTY/MCP tickets, machine-file ticket, browser tunnel, and machine link are the only bypasses. |
| `packages/server/src/handlers/server.ts:37-62` | `POST /api/pair` checks the policy; `GET /auth/connect` consumes the code, returns JSON token to API clients, or sets the cookie and redirects `/` for browsers. |
| `packages/server/src/pairing.ts:7,24-31` | 16 random bytes base64url, **5 min** TTL, single-use, capacity-bounded cache. |

Upstream tests pin the important cases:
`packages/server/test/remote-access.test.ts:54-79`,
`packages/server/test/process.test.ts:129-138,172-234`.

## 2. Ours today

- Main gate: `src/main.rs:1738-1846` (`cors_and_site_middleware`).
  Applies only when `AppState.password` is `Some`
  (`src/main.rs:1986`), only to raw paths `== /api` or `/api/*`
  (`:1757`), preflight exempt, and a non-empty `ticket` query on a path
  containing `/pty/`, `client-mcp`, or `/machine/file/` exempt
  (`:1750-1756`). The `!path_now.starts_with("/auth/")` clause in the
  same condition is dead: the guard already requires `/api`.
- Credential sources (`:1758-1777`): `auth_token` query first, then
  `Authorization: Basic`. Main comparison is
  `pairing::tokens_match` (`src/main.rs:1621-1623`),
  username fixed to `opencode`.
- 401 body/challenge: `src/main.rs:1778-1793`; matches upstream for the
  global gate.
- Pairing: `src/pairing.rs`; `POST /api/pair` / `GET /auth/connect` at
  `src/main.rs:2007-2008`, handlers `:72-114`.
- Policy: `pair_allowed_by_policy` (`src/pairing.rs:737-747`) is called
  only inside `pair_create` (`src/main.rs:73`) and `pair_connect`
  (`src/main.rs:80`).
- Stack: axum routes, raw-path middleware, `axum::serve`
  (`src/main.rs:2057-2060`) with no `ConnectInfo` peer address.
- No cookie parsing anywhere; no session/cookie issue in `pair_connect`;
  no `remoteAccessDenied` surface.

## 3. Probe inventory — what answers without auth

### 3.1 Baseline (fake password set)

| Request | Observed | Upstream |
|---|---|---|
| `GET /api/info` no credentials | 401, `WWW-Authenticate: Basic realm="Secure Area"`, exact UnauthorizedError body | same |
| wrong password / wrong username / malformed Basic | 401 | same |
| `GET /api/info?auth_token=<valid base64>` | 200 | same |
| invalid `auth_token` + valid Basic header | 401 (query wins, fail-closed) | same |
| `GET /api/info` with `Sec-Fetch-Mode: cors` | 401, **no** challenge | same |
| `GET /api/info` with `Sec-Fetch-Mode: navigate` | 401 **with** challenge | same |
| preflight `OPTIONS /api/info` | 204, no auth | same |
| `GET /api/missing` no credentials | 401 | same |
| `GET /api/info/` no credentials | 401 | same |
| `GET /auth/connect/unknown` | 401 plain pairing error, no auth | same |
| `GET /openapi.json` no credentials | **200 HTML fallback** (not the spec) | 401 |
| `GET /` | 200 placeholder HTML | public static fallback |

The `auth_token` query is accepted on the same routes as Basic and
overrides the header. That is upstream parity, with the same URL-leak
downside (it is a credential in logs/history/`Referer`).

### 3.2 Full route sweep

All **177 unique `/api` route templates** returned 401 to an
unauthenticated GET, including POST-only paths (the gate runs before
routing, so it wins over 405). That includes sessions, prompt/shell, fs
read/write, credentials, integration, PTY/connect-token, machine
management and debug routes. The 178th template is the intentionally
public `/auth/connect/{code}` (401 here only because the code was
unknown).

Adding `?ticket=fake` to every template produced:

| Route + `?ticket=fake` | Status | Meaning |
|---|---|---|
| `/api/pty/x/connect` (GET) | 403 | gate skipped; handler rejects invalid ticket |
| `/api/experimental/client-mcp` (GET) | 403 | gate skipped; handler rejects invalid ticket |
| `/api/experimental/client-mcp/token` (GET) | 405 | gate skipped; wrong method |
| `/api/experimental/machine/file/ticket` (GET) | 405 | gate skipped; wrong method |
| `/api/experimental/machine/file/read` (GET, no path) | 400 | gate skipped; handler rejects missing path |
| all other templates | 401 | gate still applied |

The **POST** variants expose the two real bypasses:

- `POST /api/experimental/machine/file/ticket?ticket=fake`
  with body `{"path":"wrk_probe:/probe.txt"}` -> **200** and a
  store-backed read URL.
- `POST /api/experimental/client-mcp/token?ticket=fake&name=authprobe`
  with `x-opencode-ticket: 1` -> **200** and a 5-minute attach ticket.
  Without that header the handler returns 403, but the global gate is
  already bypassed; no password was sent.

The minted tickets were then used **without credentials**:

| Follow-up | Observed |
|---|---|
| `GET <unauth-minted machine file URL>` | **200**, exact file content |
| `GET /api/experimental/client-mcp?name=authprobe&ticket=<unauth-minted>` + WS upgrade | **101** (ticket accepted); reuse -> 403 |
| machine-file read with bogus ticket | 401 |
| machine-file list with `ticket` only | 401 (handler re-auths) |
| `GET /api/info?ticket=fake` | 401 (not an exempt path) |

This is a complete auth bypass for the machine-file path when at least
one workspace/machine directory is configured (the probe used a
`machine.workspaces` entry with `wrk_probe`; the source path is confined
to that workspace, so the blast radius is the workspace tree, not the
whole host unless the admin configured a broad root).

**Test gap:** the existing official tests drive these routes without a
server password (`client_mcp_token_returns_located_ticket_shape` and
`machine_local_subset_lifecycle` in `tests/official_mcp.rs`), so neither
bypass is exercised. Add password-set variants before closing G1/G2.

### 3.3 Persistent PTY / browser tunnel / machine link with password set

| Request | Observed | Upstream expectation |
|---|---|---|
| `GET /api/experimental/persistent-pty/{id}/connect?ticket=...` | **401**; the path does not match `contains("/pty/")`, so the gate runs before the handler can consume a ticket (the probe sent a bogus ticket; source shows no exemption for any ticket) | exempt exact route, handler validates ticket |
| `GET /api/experimental/browser/tunnel` + WS upgrade + `x-opencode-browser-ticket` | **401** | bypass, handler validates attachment ticket |
| `GET /api/experimental/machine/link` + WS upgrade | **401** | bypass when machines enabled; link handshake validates pairing |

These are parity/functional gaps, not auth loosening. Note that our
browser-tunnel and machine-link handlers (`src/tunnel_ws.rs:154-186`)
currently accept any upgraded socket and have no real ticket/join
handshake wired; any future exemption must add that validation too.

### 3.4 Pairing probes

| Probe | Observed | Upstream |
|---|---|---|
| `POST /api/pair` + Basic | 200 `{code,expires_in}` | 200 |
| code shape | 6 decimal digits | 16 random bytes, base64url |
| `expires_in` | **600** | **300** |
| browser (`Accept: text/html`) redeem | **200 JSON token, no Set-Cookie/Location** | **302 `/` + HttpOnly SameSite=Lax cookie, 400-day Max-Age** |
| second redeem of same code | 401 | 401 |
| token via `Basic opencode:<token>` | 200 | 200 |
| token via `Cookie: opencode_session_<port>=<token>` | **401** | 200 |
| token via query `auth_token` | accepted (source path) | accepted |
| paired token can mint another code | 200 | 200 (unless remote-access policy denies paired requests) |
| unknown code error | 401 `Pairing link expired or already used` | same |

Token length was 32 hex chars (128-bit). Upstream tokens are stateless
HMACs; ours are an in-memory map with a 10-minute TTL.

### 3.5 Remote-access policy probe

Server bound to `0.0.0.0`; a project config with
`experimental.server.pair` deny, and a token minted **before** the deny
was written (config is re-read per pair request):

| Request | Observed | Upstream |
|---|---|---|
| `POST /api/pair` + correct Basic (loopback) | 403 policy body | 403 |
| `GET /auth/connect/...` | 403 policy body | 403 |
| `GET /api/info` + Basic (loopback) | 200 | 200 |
| `GET /api/info` + paired token (loopback) | **200** | **403** |
| `GET /api/info` + Basic from `192.168.1.35` | **200** | **403** |
| `GET /api/info` + paired token from `192.168.1.35` | **200** | **403** |
| `GET /api/info` no credentials from remote | 401 | 401 or 403; upstream test does not pin unauthenticated precedence |
| `GET /api/session` + Basic from remote | **200** | 403 |
| deny policy only in global XDG config | **pair 200** | 403 |

So `experimental.server.pair` currently turns off only pair creation and
redemption; it does not turn off remote or paired access to the rest of
the API, and global managed policy is not read by `config::load`.

### 3.6 Cross-site checks

With valid Basic credentials, the landed matrix matches upstream:
cross-site+`navigate` -> 403, cross-site+bad `Origin` -> 403,
cross-site+same-host `Origin` -> 200, same-site without `Origin` -> 200,
artifact view exempt. Without credentials, a cross-site API request gets
**401 + challenge** because auth runs before the site check; upstream
`RequestSite` runs outside the auth dispatch and gives **403**. No data
exposure, just ordering/status parity.

Malformed raw paths also differ only at the status/fallback layer:
`//api/info` and `/%2fapi/info` fall back to 200 HTML here; upstream
rejects the raw request before auth (401); a semicolon path returns 404
here vs 401 upstream. Axum does not route those to an API handler, so
this is not an auth bypass.

## 4. Ranked gaps

| ID | Severity | Finding | Fix pointer |
|---|---|---|---|
| G1 | **Critical** | Ticket exemption is substring-based and includes the machine-file **ticket mint** endpoint. Unauthenticated callers can mint a path-bound ticket and read workspace/machine files. | `src/main.rs:1750-1756`; `src/routes_misc.rs:11340-11379` (route `:13185-13186`); upstream `middleware/authorization.ts:120-148`, `handlers/machine.ts:540-590` |
| G2 | **High** | Same exemption includes `client-mcp/token`, so an unauthenticated caller with `x-opencode-ticket: 1` mints an attach ticket; the attach then succeeds (101). Current client-MCP is a stub, so impact is limited to the socket today. | `src/main.rs:1751`; `src/routes_misc.rs:12838-12866` (route `:13071-13072`); upstream `middleware/authorization.ts:120-127`, `handlers/mcp.ts:160-195` |
| G3 | **High** | `experimental.server.pair` deny is only enforced on pair create/connect. Remote peers and paired sessions can still use the whole API; global managed policy is ignored because policy reads `config::load` (project chain only). | `src/main.rs:72-82`; `src/config.rs:63-99` vs `:330-332`; add global middleware akin to upstream `remote-access.ts:33-53`; peer data requires `ConnectInfo` at `src/main.rs:2057-2060` |
| G4 | **High** (Critical if non-loopback) | Main gate reads only `OPENCODE_RUST_PASSWORD`; machine/heap gates also accept `OPENCODE_SERVER_PASSWORD` / `OPENCODE_PASSWORD`. Setting only an alternate name leaves `/api/*` open while machine routes look protected. No password at all leaves the API open (the heap shim keeps its hardcoded `secret` path); default bind is loopback (`src/options.rs:24-25`). | `src/main.rs:1986`, `src/routes_misc.rs:10893-10945`, `:4001-4038`; upstream `auth.ts:42-44`, `process.ts:151-176` |
| G5 | **High** | Pairing codes are 6 decimal digits (~20 bits), live 10 min, with unlimited unauthenticated redeem attempts on `GET /auth/connect/{code}`. Upstream is 16 random bytes (~128 bits), 5 min. | `src/pairing.rs:41-47,89-94`; upstream `pairing.ts:7,24-31`, `auth.ts:14-15` |
| G6 | **Medium** | Pairing browser/session parity: no `Set-Cookie`, no redirect, no cookie auth; issued token expires in 10 min, while upstream's signed session is accepted until the password changes (400-day cookie); code `expires_in` 600 vs 300. A paired browser cannot use the cookie flow, and a paired device loses access after 10 min. | `src/main.rs:79-114` (pair connect), `:1747-1796` (cookie auth absent); `src/pairing.rs:47`; upstream `handlers/server.ts:37-62`, `middleware/authorization.ts:98-105`, `auth.ts:58-68` |
| G7 | **Medium** | Missing route-scoped exemptions for persistent PTY connect, browser tunnel, and machine link when a password is set. Persistent PTY with a valid ticket is 401; the other two are 401 before their handlers. Conversely, the tunnel/link handlers have no real ticket validation yet, so the exemption cannot be added alone. | `src/main.rs:1750-1752`; routes `src/routes_misc.rs:13176,13188,13238-13241`; handlers `src/tunnel_ws.rs:154-186`, `src/routes_misc.rs:6427-6475`; upstream `authorization.ts:120-148` |
| G8 | **Low** | `/openapi.json` is not an API path here and falls through to the 200 HTML fallback; upstream treats it as an authed API route (401 without credentials). Malformed raw paths (`//api/...`, `%2e%2e` segments, semicolons) also get fallback/404 instead of the upstream pre-router 401. No handler/data is reached. | `src/main.rs:1499-1525`, `:1757`; upstream `process.ts:343-352`, `test/process.test.ts:129-138` |
| G9 | **Low** | Custom 401 paths disagree with the global challenge: machine gate returns 401 without `WWW-Authenticate`; heap uses realm `"opencode"` and body `"Unauthorized"`, not `Secure Area` / `Authentication required`. Normally hidden by the global gate, visible when only an alternate env password is set. | `src/routes_misc.rs:10907-10945`, `:4001-4038`, `:4168-4198`; upstream `authorization.ts:68-79,150-154` |
| G10 | **Low** | Cross-site check runs after auth, so unauthenticated cross-site API requests get 401+challenge instead of upstream's 403 `ForbiddenError`. Matrix with valid credentials matches. | `src/main.rs:1798`; upstream `process.ts:179-184`, `request-site.ts:36-46` |
| G11 | **Info** | `auth_token` is a URL credential (upstream parity). No Basic/redeem rate limiting. Legacy `basic_auth_matches` still compares strings directly (`==`), unlike the main gate's constant-time `tokens_match`. Pairing tokens are plaintext in memory with no revoke route (10-min TTL limits exposure). | `src/main.rs:1758-1770`, `src/routes_misc.rs:4017-4037`, `src/pairing.rs:121-127,243-266` |

## 5. Fix order

1. **Close G1/G2 by removing the substring exemption.** The smallest safe
   patch is to delete `client-mcp` and `/machine/file/` from
   `src/main.rs:1750-1756` and replace `contains("/pty/")` with exact
   route matches. Then add route-scoped middleware to the exempt routes:
   - `GET /api/pty/{id}/connect`
   - `GET /api/experimental/persistent-pty/{id}/connect`
   - `GET /api/experimental/client-mcp`
   - `GET|HEAD /api/experimental/machine/file/read`

   Do **not** exempt `/api/experimental/client-mcp/token` or
   `/api/experimental/machine/file/ticket`; they must pass the normal
   password gate. For machine-file read, verify the ticket **and** path
   before skipping auth (upstream `verifyFileTicket`), or keep the
   current handler check and accept that the gate is still entered. Add
   regression tests with `OPENCODE_RUST_PASSWORD` set:
   - no-auth POST to both mint endpoints -> 401;
   - no-auth read with a forged ticket -> 401;
   - authenticated mint + read -> 200;
   - authenticated client-MCP mint + WS attach -> 101.

2. **Add the remote-access middleware (G3).** Apply to every API route
   after auth (and before handlers): if policy deny and
   - peer is non-loopback, or
   - credentials/session are a pairing session (Basic token or cookie),
   return the exact upstream 403 body. Read the policy from
   `config::config_documents` so global + project documents participate,
   not `config::load`. Keep the handler-level policy checks for
   pair/connect. Wire `ConnectInfo<SocketAddr>` in
   `axum::serve(...into_make_service_with_connect_info...)`; loopback
   regex should include `127.*`, `::1`, `::ffff:127.*`.

3. **Unify the password source (G4).** Have one helper feed
   `AppState.password` and the machine/heap gates; accept the same env
   names everywhere or reject the alternates with a startup warning.
   For non-loopback binds, either require a password or refuse to start
   (upstream real server requires one). Add a test that setting only
   `OPENCODE_SERVER_PASSWORD` still gives 401 on `/api/info`.

4. **Pairing parity (G5/G6).** Generate 16 random bytes base64url
   (or equivalent ≥128-bit), set code TTL/`expires_in` to 300, add a
   bounded redeem-attempt budget, and implement the browser branch:
   `Accept: text/html` -> 302 `/` with
   `Set-Cookie: opencode_session_<port>=<token>; Path=/; HttpOnly;
   SameSite=Lax; Max-Age=34560000`. Accept that cookie only when its
   `Origin` host matches `Host`. Prefer upstream's stateless HMAC token
   so password rotation revokes sessions; if keeping the store, make the
   TTL at least the cookie lifetime and expose revoke.

5. **Restore the remaining exemptions correctly (G7).** Add exact
   persistent-PTY/browser-tunnel/machine-link bypasses only after their
   handlers validate the ticket/join secret; the current tunnel/link
   handlers are echo stubs and would become unauthenticated echo sockets.

6. **Low-priority cleanup (G8-G10).** Serve `/openapi.json` behind the
   gate or return 401 for it; reject raw traversal/semicolon/`//` forms
   before auth; move the cross-site check before auth if status parity
   matters; make machine/heap 401s use the same challenge helper.

## 6. Positive checks

- Basic parser matches upstream: case-insensitive scheme, whitespace
  run, padding-optional/url-safe base64, split at first `:`; missing
  colon / bad base64 / wrong user all fail closed.
- `auth_token` wins over the header and an invalid query token shadows a
  valid header, matching upstream.
- Global 401 body and challenge rule match exactly; preflight bypass
  matches.
- Pairing redeem is single-use under one lock; all unknown/expired/used
  failures are uniform 401; issued tokens are 128-bit random.
- Cross-site predicate matches the upstream normalization/allowlist for
  valid-credential requests; artifact views are exempt as intended.
- Remote-access denial body/message and project-config wiring match
  upstream exactly (`Blocked by configuration policy: remote access is
  turned off`).
- Machine-file read validates a path-bound, 1-hour ticket after the
  gate; client-MCP/PTY attach consume their tickets once.
- No code in `src/` reads `auth.json` or `service.json`; no real secret
  was involved in this audit.

## 7. Verification not run

Per the `no cargo` memory, `cargo fmt --check`, `cargo clippy`, and
`cargo test` were **not** run. The findings above are from source
comparison plus the existing release binary. The probe binary predates
the current `src/main.rs`/`src/routes_misc.rs` mtimes; re-run the ticket
and policy probes after the next build before closing G1-G3.

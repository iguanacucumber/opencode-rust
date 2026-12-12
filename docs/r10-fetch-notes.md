# R10 fetch.test.ts — 10 failures: first assertion, owner, ranked fixes

Subagent 12/12, docs only. No `src/` edits; all patches below are sketches
for the owning rounds.

Source log: `/tmp/tmp.8jyh7l1OiP/logs/fetch.log` (mtime 2026-12-12
21:15:45 +0400, 23698 B, 420 lines, 579 expects, 7.25s, 14 tests).
**The file itself ends `4 pass / 10 fail`** — not the 7/7 in the brief.
Test file: `/tmp/opencode/upstream/packages/server/test/fetch.test.ts`
(697 lines). Baseline reused: `docs/r9-fetch-notes.md` (5 pass / 9 fail in
its log: different pass set — see §0).

Owners: **Rust** = fix in repo `src/` · **Shim** = upstream
`/tmp/opencode/upstream/packages/server/src/fetch.ts` (dedicated-spawn /
fallback logic) · **OAuth-C** = Rust integration registry + loopback
callback (`src/routes_misc.rs` + `src/oauth_callback.rs`).

Passing (regression guard): activates credentials (:233), removes
credentials (:243), unauthenticated+CORS-preflight-no-password (:253),
stays serviceable when the first request aborts (:679).

## 0. Meta-finding: this log did not exercise current source (rule out first)

First-assertion symptoms regressed vs r9 in five places, each of which the
*current* source now gates/routes correctly:

| Test | r9 first failure | r10 (this log) first failure | Current source |
|---|---|---|---|
| LocationNotFound (:23) | permission endpoint 200 (:56, 3rd of 4) | `/api/model` 200 (:56, 1st of 4) | `list_models` loc_gate `src/main.rs:222` |
| deleted-dir session (:75) | missing-interrupt 200 (:123) | title-gen `PATCH{title:""}` 204 (:115) | title-gen gate `src/main.rs:476-484`; interrupt exists→404 `:948-951` |
| session view (:489) | bodyless 204 (:521) | valid `{idle:0}` 405 (:516) | `post(session_view)` registered `src/main.rs:1310` (body validation still wrong, §2) |
| fs read (:418) | **passing** | readable 404 (:430) | `fs_read` uses `request_dir` (query location) `src/routes_misc.rs:949` |
| pending requests (:536) | missing-permission 200 (:577) | `loaded()` envelope ≠ `[]` (:566) | bare-array `debug_locations` `src/routes_misc.rs:83-85` |
| auth/CORS (:209/:275) | 10040 ms each (10s probe deadline → shared fallback) | ~54 ms each, same first asserts | authenticated probe `fetch.ts:173-183` (shim v5) |

All r10 durations collapsed to ~55 ms (OAuth polls aside). That pattern —
tests finishing instantly against endpoints whose gates exist in source —
is consistent with *silent fallback to the shared `RUST_TEST_URL` server*
(`fetch.ts:29,290`, default `:14301`, started from an older binary) after
`spawnDedicatedRust` failed or was not retained, i.e. the binary at
`rustBinPath()` (`fetch.ts:68`) predates the post-r9 source. It is **not**
proof any single gate is absent. Rank 0 below is therefore mandatory
before patching gates that may already pass on a fresh binary; §2 then
lists only the gaps that remain in *current source* regardless.

### Post-r9 fix audit (current source vs r9 ranks 1–6)

| r9 rank | Item | Status in current source | Residual |
|---|---|---|---|
| 1 | Authenticated readiness probe | **Done (shim v5)** `fetch.ts:173-183`: Basic probe + bare-401-ready | Fallback-to-shared still silent if spawn fails (`fetch.ts:189-195,290`) |
| 5 | `OPENCODE_RUST_VERSION` | **Done both sides**: Rust `src/main.rs:92` (env → Cargo fallback); shim sets env `fetch.ts:150`, passes `options.app?.version` `:281` | Shared-fallback path never gets the env |
| 6a | CORS merge `options.cors` | **Done (shim v5)** for the no-`config.directory` branch: `mergeCorsIntoContent`/`materializeConfigContent` `fetch.ts:210-277` (fetch.test CORS case takes this branch) | `config.directory` branch writes nothing (`fetch.ts:271-274`) |
| 6b | Preflight 204 + echo headers | **Half-done (Rust)**: allowed → 204 `src/main.rs:1158-1169`, but fixed allow-headers list; disallowed → falls through to router 405 (`:1170-1171`) | §2.1 |
| 2 | Permission gates | **Half-done**: `permission_list_for_session` now does header `loc_gate` → exists 404 (`routes_misc.rs:1299-1304`); `integration_list` loc_gate `:5590-5594` | Wrong precedence/registration (§2.3); `session_forms` global gate + missing-dir `[]` remain (`:6510-6527`) |
| 3 | Interrupt exists→404 | **Done** `src/main.rs:948-951` (`SessionNotFoundError` via `types::not_found`) | Verify on rerun only |
| 4 | View body validation | **Wrong shape**: `Option<Json<Value>>`, `idle` must be *boolean* if present (`src/main.rs:887-894`) — test sends `{idle:0}` (number) and expects bodyless → 400 | §2.2 |

Also landed post-r9 (not r9-ranked as such): `openai` in
`known_integration` + `integration_list` (`routes_misc.rs:5504-5507,5595`),
`fs_read` query-location (`:949`), bare-array `debug_locations` (`:83`),
title-gen gate in `patch_session` (`main.rs:476-484`).

## 1. Per-fail table (first failing assertion only)

| # | Test (fetch.test.ts) | First assertion | Got | Owner |
|---|---|---|---|---|
| 1 | returns LocationNotFoundError for a missing folder… (:23) | :56 loop, 1st endpoint `/api/model` with `x-opencode-directory=<missing>` → 404 (body `:57-61`) | 200 | **Rust** (forms gate, §2.3); log symptom: Shim/stale (§0) |
| 2 | manages a session whose directory was deleted (:75) | :115 title-gen `PATCH {title:""}` → 404 `LocationNotFoundError`. Earlier `:104` `[204,204,200,200]` + rename/archive asserts pass | 204 | **Rust** verify (gate present, §2.4) |
| 3 | serves the HttpApi and enforces Basic auth (:209) | :214 no-auth `GET /api/info` under `password:"secret"` → 401 | 200 | **Shim** (spawn/fallback; probe+version done) |
| 4 | applies custom CORS origins… (:275) | :299 preflight `OPTIONS /api/info` (1st origin `http://192.168.1.10:3001`) → 204 | 405 | **Shim** (log), then **Rust** preflight (§2.1) |
| 5 | returns 404 when a previously readable file is deleted (:418) | :430 `GET /api/fs/read/deleted.txt?location[directory]=<tmp>` exists → 200 | 404 | **Rust** verify (done in source) |
| 6 | cancels a stale OpenAI OAuth callback server… (:446) | implicit: `connectOpenAI` poll :193-196 (`GET /api/integration` has `openai`+`chatgpt-browser` oauth) within 2s | `TimeoutError` 2s | **OAuth-C** |
| 7 | falls back to port 1457 when 1455 remains busy (:459) | same poll :193-196 | `TimeoutError` 2s | **OAuth-C** |
| 8 | explains how to recover when both ports busy (:472) | same poll :193-196 | `TimeoutError` 2s | **OAuth-C** |
| 9 | serves the session view operation… (:489) | :516 valid `POST /api/session/{id}/view {idle:0}` → 204 | 405 | **Rust** (§2.2); 405 symptom: Shim/stale |
| 10 | routes pending requests through the Session's instance (:536) | :566 `loaded()` (`GET /api/debug/location`) → `[]` before any session-scoped request | `{data:[],location:{directory:"…/opencode-pending-read-…"}}` | **Rust** (tracker semantics §2.3; shape done) |

Stage-gated asserts behind these (unreached, re-measure after fixing):
#1 recovery 200 after `mkdir` (:71) + endpoints 3–4; #2 missing-interrupt
404 `SessionNotFoundError` (:123-124); #3 version/paths/capabilities
(:227-229); #4 ACAO/allow-headers (:300-301), PTY-ticket matrix
(:310-361), ticket replay (:409-414); #5 deleted-file 404 body
(`FileNotFoundError`, :436-440); #6 200 + `/cancel` observed +
`redirect_uri=http://localhost:1455/auth/callback` (:452-455); #7 same
with `:1457` (:465-468); #8 exact 400 body (:479-485, §3); #9 bodyless
400 (:521) + missing-session 404 (:532); #10 real/missing
permission+form (:571-577), global-form load semantics (:586-588),
form/permission creation + agent-policy poll (:590-672).

## 2. Concrete remaining fixes (current source)

### 2.1 #4 — CORS preflight: always 204, echo requested headers (Rust)

`src/main.rs:1153-1171` (`cors_and_site_middleware`): allowed origins get
204 but a fixed `access-control-allow-headers` list; disallowed origins
fall through to `next.run` → router 405. Upstream Effect CORS answers
**204 for every preflight**, ACAO only when allowed, and the test asserts
`access-control-allow-headers == "authorization"` (echo of
`access-control-request-headers`, :294-301 — including for the untrusted
origin). Auth bypass for preflight already exists (`:1124-1125`).

```rust
// src/main.rs, replace the is_preflight block (~:1156-1171);
// capture echo = req.headers().get("access-control-request-headers").cloned() before next.run
let mut b = axum::response::Response::builder()
    .status(StatusCode::NO_CONTENT)
    .header("access-control-max-age", "86400")
    .header("vary", "Origin");
if is_allowed_cors_origin(&o, &extra) {
    b = b.header("access-control-allow-origin", acao)
        .header("access-control-allow-methods", "GET,POST,PUT,PATCH,DELETE,OPTIONS")
        .header("access-control-allow-headers",
                echo.unwrap_or_else(|| HeaderValue::from_static("Content-Type,Authorization,x-opencode-password,x-opencode-directory")));
}
return b.body(Body::empty())...   // both branches
```

Shim side for #4 is already done for this test's branch (§0 audit); if a
fresh-binary rerun still 405s on the *first* (allowed) origin, the
materialized-home config is not reaching the dedicated process — check
`OPENCODE_RUST_DIRECTORY` spawn env (`fetch.ts:142`) vs
`config::cors_origins(&s.directory)` (`main.rs:1118`) before touching Rust.

### 2.2 #9 — `session_view`: `idle` is a required finite number (Rust)

Current `src/main.rs:887-894` is wrong twice against
`packages/protocol/src/groups/session.ts:949-954`
(`payload: { idle: DateTimeUtcFromMillis }` = finite number ms; test
sends `0`): it *rejects* numbers (`!is_boolean` → 400 for the valid
request) and *accepts* a missing body (`Option<Json>` → `None` → 204).
Fix with a `Bytes` body + manual parse (avoids axum `Json` 422; pattern:
`permission_reply`, `routes_misc.rs:1329`):

```rust
async fn session_view(State(s): State<AppState>, Path(id): Path<String>,
                      body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request("idle is required and must be a finite number"))).into_response(),
    };
    let Some(idle) = parsed.get("idle").and_then(|v| v.as_number()).filter(|n| n.is_finite()) else {
        return (StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request("idle is required and must be a finite number"))).into_response();
    };
    let _ = idle; // viewed timestamp: keep existing now_ms() behaviour (unasserted)
    if !s.engine.exists(&id) { return 404 SessionNotFoundError }  // existing :895-897
    ...existing viewed update + 204...
}
```

Order parse→exists satisfies all three asserts (:516 valid+exists 204,
:521 bodyless+exists 400, :532 valid+missing 404).

### 2.3 #1/#10 — session routes: session-dir governs, caller header registers only for `global` (Rust)

Two halves:

**(a) `permission_list_for_session` (`routes_misc.rs:1293-1312`)** now
gates on the *caller header* dir (`request_dir` `:1300`, which also
**registers** it in the location tracker, `src/main.rs:138`). That passes
#1's permission assert (header dir = missing dir) and #10's missing
assert, but violates test intent at :564 ("Session routing must ignore
the caller's unrelated Location") and pollutes `loaded()`: real-session
calls in #10 would register `config.path`, breaking `:588`
`[{directory:process.cwd()}]` (exactly one entry). Switch to the
session's own directory, no registration:

```rust
async fn permission_list_for_session(State(s), Path(id)) -> impl IntoResponse {
    if !s.engine.exists(&id) { return 404 SessionNotFoundError }     // #10 :577; also session_exists helper :136 uses db fallback
    if let Some(dir) = session_info(&s, &id).and_then(|i| session_directory(&i)) {  // :132-145 fixtures exist
        if let Some(g) = crate::loc_gate(&dir) { return g; }          // #1 :56 (session loc = missing dir from creation body)
    }
    ...existing filter + {data}...
}
```

**(b) `session_forms` (`routes_misc.rs:6510-6527`)** is the remaining
#1 gap: `global` skips every gate (test 1's 4th endpoint
`/api/session/global/form` would 200), and a non-global session with a
deleted dir returns `{data:[]}` (`:6517`) instead of
`LocationNotFoundError`:

```rust
async fn session_forms(State(s), Path(sid), RawQuery(raw), headers: HeaderMap) -> impl IntoResponse {
    if sid == "global" {
        let dir = crate::request_dir(&s, &crate::parse_raw_query(raw.as_deref().unwrap_or("")), &headers);
        if let Some(g) = crate::loc_gate(&dir) { return g.into_response(); }  // #1 ep.4; request_dir registers cwd → #10 :588
    } else {
        if let Some(resp) = form_session_missing(&s, &sid) { return resp.into_response(); }  // :6289, #10 :577 form half
        if let Some(dir) = session_info(&s, &sid).and_then(|i| session_directory(&i)) {
            if let Some(g) = crate::loc_gate(&dir) { return g.into_response(); }  // replaces :6517 {data:[]}
        }
    }
    ...existing pending-forms filter...
}
```

Tracker check for #10 on this scheme: `create_session` (`main.rs:417`)
never calls `request_dir` → `loaded()==[]` at :566 ✓ (shape already bare
array); non-global permission/form register nothing; global form with
`x-opencode-directory=<cwd>` registers exactly cwd → :588 ✓, :608/:672
length-1 ✓. Nit (not test-blocking): `request_dir` registers *before*
`loc_gate` (`main.rs:138`), so a missing global dir is tracked; split
resolve/register only if a future test asserts otherwise.

### 2.4 Verify-only on fresh binary (gates already in source)

- **#2 title-gen**: `patch_session` `main.rs:476-484` gates only when
  `engine.get(id)` yields a location via `/location/directory` or
  `directory`, else falls back to `s.directory` (exists → 204 — the log
  symptom). If a fresh binary still 204s, print the stored session info
  shape from `create_session_with` and fix the pointer, not the gate.
  Missing-interrupt (:123) is already gated (`:948-951`).
- **#5 fs_read**: `routes_misc.rs:949` + `config::resolve_location_dir`
  (`config.rs:3273`, nonempty query first) should serve the tmp file.
  If still 404 on a fresh binary, probe confinement (`confine`) with
  `location[directory]` pointing outside `s.directory`.
- **#1 `/api/model`**: `list_models` gate `main.rs:222`; body shape from
  `config::location_error` (`config.rs:3289`) matches :57-61 exactly.

## 3. #6–#8 OAuth-C — upstream bind/cancel/retry/fallback → Rust wiring

### 3.1 Upstream algorithm (`packages/core/src/plugin/provider/openai.ts`)

Constants `:20-29`: `clientID=app_EMoamEEZ73f0CkXaXp7hrann`, issuer
`https://auth.openai.com`, ports **1455** (primary) / **1457** (fallback),
`callbackBindAttempts=10`, retry delay **200 ms** (overridable via
`CallbackBindRetryDelay` context). Browser method `:58-120` (label
`"Codex browser (legacy)"` `:64` — current Rust label differs, §3.4):

1. `authorize()`: `pkce = OauthLoopback.pkce()`, `state = random()` —
   32 random bytes, base64url; challenge = base64url(SHA-256(verifier))
   (`packages/core/src/oauth/loopback.ts:15-25`).
2. HTTP handler (`openai.ts:73-104`): only `GET /auth/callback` is a
   callback (else **404, keep listening**); `error` param → fail;
   missing code / state mismatch → 400 + fail; valid → succeed + 200
   success page. Server finalizer closes it.
3. `listen()` (`:122-148`): bind 1455 on `"localhost"` (`:159-168`,
   both families via Node). On `EADDRINUSE` (`:180-182`):
   `cancel(1455)` = `GET http://localhost:1455/cancel`, 2 s timeout,
   **all errors ignored** (`:170-178`) → sleep(retryDelay) →
   `bindWithRetry(1455, attempts-1=9)` (`:150-157`: retry while
   attempts>1, sleeping retryDelay between tries — 10 binds total
   incl. the first). Still in use → `bindWithRetry(1457, 10)`. Still in
   use → fail with the exact message asserted at fetch.test.ts:482-485.
4. Return `{mode:"auto", url: authorizeURL(redirect,…), instructions,
   callback, submit}` (`:105-117`); redirect =
   `http://localhost:{port}/auth/callback` — **hostname `localhost`,
   not 127.0.0.1**.
5. `authorizeURL` (`:413-426`): `…/oauth/authorize?response_type=code
   &client_id=…&redirect_uri=…&scope=openid profile email
   offline_access&code_challenge=…&code_challenge_method=S256
   &id_token_add_organizations=true&codex_cli_simplified_flow=true
   &state=…&originator=opencode` (URLSearchParams encoding).

Test harness (`fetch.test.ts:130-177`): `occupy(port, cancel)` binds
**both** `127.0.0.1` and `::1`; with `cancel=true` it answers then closes
both listeners (so the retry bind succeeds on 1455); otherwise it stays
up ("still running"). `isolated` injects `CallbackBindRetryDelay=0`
(`:175`) — the shim discards Effect context, so Rust cannot see it; use
the upstream default 200 ms (worst case ≈ 9×200 + 9×200 ms ≈ 3.6 s +
cancel RTT, outside the 2 s poll which runs before the POST).

### 3.2 Mapping to `oauth_callback.rs` APIs (and its traps)

| Upstream step | Rust wiring | API / caveat |
|---|---|---|
| bind localhost:1455/1457 | `crate::oauth_callback::start_callback_server(port).await` (`oauth_callback.rs:80-83`) — binds `127.0.0.1` only | Occupier binds both families, so the v4 conflict still yields `AddrInUse`. Use `e.kind() == io::ErrorKind::AddrInUse` as the `EADDRINUSE` test |
| cancel stale | `reqwest::Client` GET `http://localhost:{port}/cancel`, `.timeout(2s)`, ignore result (`Cargo.toml:18` reqwest already present) | `localhost` may hit `::1` first — test occupier answers on both; a real stale *upstream* server 404s `/cancel` and keeps the port (best-effort, mirrors upstream) |
| retry/fallback loop | hand loop mirroring §3.1 step 3 (sketch §3.3) | Sleep *between* tries only; cancel once, before the 1455 retries — not before 1457 |
| redirect URI | `format!("http://localhost:{port}/auth/callback")` | **Do not use** `oauth_callback::callback_url` (`:64-73`) — it emits `127.0.0.1`, but tests assert the exact string `http://localhost:1455/1457/auth/callback` (:455/:468) |
| callback completion | stored `oneshot::Receiver<CallbackQuery>` (`:80`); task watches `Sender::closed()` and frees the port when rx is dropped (`:91-107`) | `CallbackQuery{path,code,state,error}` (`:48-58`); validate `path=="/auth/callback" && state==stored && code.is_some() && error.is_none()` before marking the attempt complete |
| keep-listening on junk requests | ⚠ `serve_once` (`:114-128`) accepts **one** connection, any path, answers 200 — unlike upstream's 404-and-continue | Phase-2 hardening: loop accept inside `oauth_callback` until path matches. For these tests the occupier is the Bun server and no callback is ever delivered, so phase-1 (hold rx, validate on resolve) suffices; note a stray `GET /cancel` to *our own* stale listener resolves rx with `path="/cancel"` → validator discards it and the port frees — acceptable, arguably desired |

Random/PKCE without new deps: `random_bytes` + `base64url` already exist
in `routes_misc.rs:6842-6866` (32 bytes each, mirroring `loopback.ts`).
SHA-256: no `sha2` dep; `storage::sha256_hex` (`src/storage.rs:1609`)
wraps a private compressor (`:1568`) — expose `pub fn sha256(bytes) ->
[u8;32]` and implement hex on top (one-line refactor), then
`challenge = base64url(&crate::storage::sha256(verifier.as_bytes()))`.

### 3.3 Exact patch sketch — `integration_oauth_begin` (`routes_misc.rs:5679-5704`)

Today: registry entry exists (`known_integration` openai +
`chatgpt-browser`, `:5504-5507`; `integration_list` includes it `:5595`,
so on a fresh binary the :193 poll passes), but begin returns `"url":""`
(`:5698`) with no bind. Add a pending-callback registry beside
`INTEGRATION_ATTEMPTS` (`:5490`, `new_attempt` `:5561`), bind *before*
creating the attempt (both-busy must not leave a phantom attempt), and
special-case `openai`+`chatgpt-browser`:

```rust
// routes_misc.rs — new statics/helpers near INTEGRATION_ATTEMPTS (:5488)
const OPENAI_PORT: u16 = 1455;
const OPENAI_FALLBACK_PORT: u16 = 1457;
fn oauth_bind_retry_delay() -> Duration {  // upstream default 200ms (openai.ts:25);
    std::env::var("OPENCODE_RUST_OAUTH_BIND_RETRY_MS").ok()        // test injects 0 via Effect ctx — shim discards it
        .and_then(|v| v.parse().ok()).map(Duration::from_millis).unwrap_or(Duration::from_millis(200)) }
struct OAuthPending { state: String, verifier: String, port: u16,
    rx: Option<tokio::sync::oneshot::Receiver<crate::oauth_callback::CallbackQuery>>,
    handle: tokio::task::JoinHandle<()> }
static OAUTH_PENDING: Mutex<std::collections::HashMap<String, OAuthPending>> = Mutex::new(HashMap::new());
fn addr_in_use(e: &std::io::Error) -> bool { e.kind() == std::io::ErrorKind::AddrInUse }

async fn bind_with_retry(port: u16, attempts: usize, delay: Duration)
    -> std::io::Result<(tokio::sync::oneshot::Receiver<crate::oauth_callback::CallbackQuery>, tokio::task::JoinHandle<()>)> {
    let mut n = 0; loop { n += 1;
        match crate::oauth_callback::start_callback_server(port).await {
            Ok(v) => return Ok(v),
            Err(e) if addr_in_use(&e) && n < attempts => tokio::time::sleep(delay).await,
            Err(e) => return Err(e), } }
}
async fn cancel_stale(port: u16) {  // openai.ts:170-178 — best-effort, errors ignored
    let _ = reqwest::Client::new().get(format!("http://localhost:{port}/cancel"))
        .timeout(Duration::from_secs(2)).send().await; }
async fn openai_callback_bind() -> std::io::Result<(u16, tokio::sync::oneshot::Receiver<crate::oauth_callback::CallbackQuery>, tokio::task::JoinHandle<()>)> {
    match crate::oauth_callback::start_callback_server(OPENAI_PORT).await {
        Ok((rx, h)) => Ok((OPENAI_PORT, rx, h)),
        Err(e) if addr_in_use(&e) => {
            cancel_stale(OPENAI_PORT).await;
            tokio::time::sleep(oauth_bind_retry_delay()).await;               // upstream: sleep before bindWithRetry
            match bind_with_retry(OPENAI_PORT, 9, oauth_bind_retry_delay()).await {  // attempts-1 (openai.ts:130)
                Ok((rx, h)) => Ok((OPENAI_PORT, rx, h)),
                Err(e2) if addr_in_use(&e2) => bind_with_retry(OPENAI_FALLBACK_PORT, 10, oauth_bind_retry_delay())
                    .await.map(|(rx, h)| (OPENAI_FALLBACK_PORT, rx, h)),
                Err(e2) => Err(e2), } }
        Err(e) => Err(e), } }
```

```rust
// integration_oauth_begin (:5679) — insert after method_id parse (:5691-5693), before new_attempt (:5695)
if integration_id == "openai" && method_id == "chatgpt-browser" {
    let (port, rx, handle) = match openai_callback_bind().await {
        Ok(v) => v,
        Err(e) if addr_in_use(&e) => return err_status(StatusCode::BAD_REQUEST,
            crate::types::err_body("InvalidRequestError",
                "OpenAI browser login needs local port 1455 or 1457, but both are already in use. Stop the processes using those ports or choose Codex device code (legacy), then try again.",
                vec![("kind", json!("integration_authorization"))])).into_response(),  // exact body :480-485; err_body types.rs:172
        Err(e) => return bad_request(&format!("OpenAI OAuth callback bind failed: {e}")).into_response(), };
    let verifier = base64url(&random_bytes(32));
    let challenge = base64url(&crate::storage::sha256(verifier.as_bytes()));
    let state = base64url(&random_bytes(32));
    let redirect_uri = format!("http://localhost:{port}/auth/callback");       // NOT callback_url() — see §3.2
    let url = format!("https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri={}&scope=openid%20profile%20email%20offline_access&code_challenge={challenge}&code_challenge_method=S256&id_token_add_organizations=true&codex_cli_simplified_flow=true&state={state}&originator=opencode",
                        pct(&redirect_uri));  // tiny %XX escaper for ':' '/'; test parses via URLSearchParams either way
    let entry = new_attempt(&integration_id, "oauth", method_id, &label);
    let attempt_id = entry.get("attemptID").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    OAUTH_PENDING.lock().insert(attempt_id.clone(),
        OAuthPending { state, verifier, port, rx: Some(rx), handle });
    // optional phase-1 validator: spawn task awaiting rx; on
    // path=="/auth/callback" && state match && code → set attempt status
    // "complete" in INTEGRATION_ATTEMPTS (integration_oauth_status :5706 reads it).
    // Token exchange (openai.ts:359-371) stays stubbed for these tests.
    let data = json!({ "attemptID": attempt_id, "url": url,
        "instructions": "Complete authorization in your browser. This window will close automatically.",
        "mode": "auto", "time": attempt_times(&entry) });
    return Json(located(&s.directory, data)).into_response();
}
// ...existing generic path (:5695-5703) unchanged for other integrations...
```

Cleanup hooks (so ports never leak): at the top of
`integration_oauth_complete` (`:5728`) and `integration_oauth_cancel`
(`:5770`), remove the pending entry and drop it —
`if let Some(mut p) = OAUTH_PENDING.lock().remove(&attempt_id) { drop(p.rx.take()); p.handle.abort(); }`
(dropping rx alone ends the listener task via `tx.closed()`,
`oauth_callback.rs:94-98`; `abort()` is belt-and-braces).

Expected test outcomes: #6 occupier answers `/cancel` then closes →
first retry binds 1455 → 200, `requests` contains `/cancel`,
`redirect_uri=…:1455/…` ✓. #7 occupier stays → 1455 retries exhaust →
1457 binds → `redirect_uri=…:1457/…` ✓. #8 both occupied → after
1455×10 + 1457×10 binds, exact 400 body ✓ (no attempt created).

### 3.4 Non-blocking parity extras (not needed for #6–#8)

- `known_integration` openai label is `"Sign in with ChatGPT"`
  (`routes_misc.rs:5506`); upstream is `"Codex browser (legacy)"`
  (`openai.ts:64`). Schema decode at :185-192 needs only id/methods.
  Add `chatgpt-headless` (`"Codex device code (legacy)"`, `openai.ts:187-191`)
  for registry parity; its device-code flow (`:192-241`) stays stubbed.

## 4. Ranked fix list

| Rank | Fix | Owner/file | Unblocks |
|---|---|---|---|
| 0 | Rebuild binary, kill stale `:14301` shared server, rerun fetch.test with `RUST_SHIM_DEBUG=1`; confirm dedicated spawn (14601+ base, correct pid) for directory/password/CORS cases | Shim ops (`fetch.ts:68,189,283`) | Attribution reset; predicted to clear first asserts of #1 (model), #2, #3, #5, #6–#8 poll, #9 (405), #10 (shape) without code changes |
| 1 | CORS preflight: always 204, ACAO iff allowed, echo `access-control-request-headers` (§2.1) | Rust `main.rs:1153-1171` | #4 (:299-301; PTY section re-measure) |
| 2 | `session_view`: `Bytes` body, require finite-number `idle`, else 400 (§2.2) | Rust `main.rs:887` | #9 completes (:516/:521/:532) |
| 3 | Session-dir gates + tracker discipline: `permission_list_for_session` session-dir/no-register; `session_forms` global loc_gate + non-global `loc_gate` replacing `{data:[]}` (§2.3) | Rust `routes_misc.rs:1293,6510` (+`main.rs:138` register) | #1 completes (ep. 4), #10 completes (:566/:577/:588) |
| 4 | OAuth-C: bind/cancel/retry(9)/fallback(10) on 1455/1457, `localhost` redirect_uri, PKCE+state, pending registry with drop/abort cleanup, exact both-busy 400 (§3.3) | Rust `routes_misc.rs:5679` (+`oauth_callback.rs`, `storage.rs:1609` sha256 expose) | #6, #7, #8 |
| 5 | Verify-only (already in source): interrupt 404, title-gen gate, `fs_read`/`list_models`/`integration_list` loc_gates, probe+`OPENCODE_RUST_VERSION` | Rust/Shim (audit §0) | #2, #3, #5 first asserts on fresh binary; probe session-info shape (§2.4) only if still failing |
| 6 | Parity extras: openai label/headless method, `serve_once` loop-until-callback hardening | Rust `routes_misc.rs:5506`, `oauth_callback.rs:114` | None of the 10 (future OAuth tests) |

Expected after ranks 0–4: fetch.test 10 fail → 0 fail, *assuming* the
stage-gated sections (CORS PTY tickets :310-414, pending-requests
creation/policy poll :590-672, auth version :227) pass once their first
asserts clear — unverified, they sit behind :299/:516/:566 today.

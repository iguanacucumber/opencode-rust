# R9 fetch.test.ts — 9 failures: first assertion, owner, ranked fixes

Subagent 16/24, docs only. No repo `src/` edits; shim patches below are
upstream-only design (`/tmp/opencode/upstream/**`), not applied here.

Source log (newest): `/tmp/tmp.ecMKT2aOP3/logs/fetch.log`
(mtime 2026-12-12 21:47:39 +0400, 21787 B, 368 lines):
**5 pass / 9 fail, 580 expects, 27.19s, 14 tests.**
Test file: `/tmp/opencode/upstream/packages/server/test/fetch.test.ts` (697 lines).
Caveat: repo `src/*.rs` were being edited concurrently in round 9 during
inspection (mtimes after the log) — cite function names, line numbers approx.

Owners: **Rust route** = fix in repo `src/` · **shim password** =
`spawnDedicatedRust`/`ServerFetch.make` in upstream `src/fetch.ts` (the
`ServerProcess.start` variant is designed in §3) · **OAuth C** = Rust
integration registry + loopback callback in `src/routes_misc.rs`.

## 1. Per-fail table (first failing assertion only)

Passing (for regression guard): activates credentials (:233), removes
credentials (:243), unauthenticated+CORS-no-password (:253), deleted-file
404 (:418), stays serviceable after abort (:679).

| # | Test | First assertion (fetch.test.ts) | Got | Owner |
|---|---|---|---|---|
| 1 | returns LocationNotFoundError for a missing folder… (:23) | :56 loop `/api/session/{id}/permission` with `x-opencode-directory=<missing>` → 404 (model+integration already 404; permission is 3rd of 4) | 200 | **Rust route** |
| 2 | manages a session whose directory was deleted (:75) | :123 `POST /api/session/ses_missing/interrupt` → 404 `SessionNotFoundError`. (Title-gen `LocationNotFoundError` at :115 now passes.) | 200 | **Rust route** |
| 3 | serves the HttpApi and enforces Basic auth (:209) | :214 no-auth `GET /api/info` under `password:"secret"` → 401 | 200 (10043 ms) | **shim password** |
| 4 | applies custom CORS origins… (:275) | :299 preflight `OPTIONS /api/info` (custom origin first) → 204 | 405 (10040 ms) | **shim password**, then Rust CORS |
| 5 | cancels a stale OpenAI OAuth callback server… (:446) | :193-196 poll `GET /api/integration` for `openai`+`chatgpt-browser` oauth, 2s timeout | `TimeoutError` (2s) | **OAuth C** |
| 6 | falls back to port 1457 when 1455 remains busy (:459) | same poll :193-196 | `TimeoutError` (2s) | **OAuth C** |
| 7 | explains recovery when both ports busy (:472) | same poll :193-196 | `TimeoutError` (2s) | **OAuth C** |
| 8 | serves the session view operation… (:489) | :521 bodyless `POST /api/session/{id}/view` → 400 (valid `{idle:0}` 204 at :516 passes) | 204 | **Rust route** |
| 9 | routes pending requests through the Session's instance (:536) | :577 `GET /api/session/ses_missing_pending/permission` → 404 (real-session 200+`{data:[]}` at :571-572 passes) | 200 | **Rust route** |

## 2. Root causes + concrete fixes

### #1 + #9 — `permission_list_for_session` has no gates (Rust route)

`src/routes_misc.rs::permission_list_for_session` takes only `Path` —
no `State`, no session-exists check, no location check; unconditionally
`200 {data:[]}`. That single handler explains both first assertions:
test 1 needs `LocationNotFoundError` (session exists, its directory
missing) and test 9 needs `SessionNotFoundError` (session absent).
Spec `GET /api/session/{sessionID}/permission` allows both 404s.
The form sibling already has the pattern:
`form_session_missing` (`routes_misc.rs`, ~:6101) + `session_forms`
checks it — but `session_forms` then returns `{data:[]}` when the
session dir is missing (~:6328) and skips the dir check entirely for
`global`, so test 1's 4th endpoint `/api/session/global/form` is also
exposed (masked today by the earlier permission failure).

Fix (mirror `patch_session` title-gen gate in `src/main.rs` + `loc_gate`):

```rust
async fn permission_list_for_session(State(s), Path(id)) -> impl IntoResponse {
    if id != "global" && !session_exists(&s, &id) { return 404 SessionNotFoundError }
    if id != "global" {
        let dir = session_directory(...);
        if let Some(g) = loc_gate(&dir) { return g; }          // test 1
    } // precedence: session location governs, ignore caller header (test :564)
    ...existing list...
}
// session_forms, sid == "global": loc_gate(&request_dir(&s,&pairs,&headers)) first;
// non-global missing dir: loc_gate(session dir) instead of returning {data:[]}
```

Node: `loc_gate`/`request_dir` already exist (`src/main.rs:128-143`);
`config::location_error` produces the exact
`{_tag,location:{directory},message}` body asserted at :57-61.

### #2 — `session_interrupt` unconditional (Rust route)

`src/main.rs::session_interrupt` (~:939): inserts into `cancelled`,
returns `200 {cancelled:true}` for any id. Spec interrupt 404 =
`SessionNotFoundError`. Fix: `if !s.engine.exists(&id) → 404` using the
existing `types::not_found("SessionNotFoundError","sessionID",&id)`
pattern used by `session_view` directly below it. Real-session
interrupt with deleted dir must stay 200 (:104 asserts) — gate on
existence only, not location.

### #3 + #4 (stage 1) — readiness probe never authenticates (shim password)

The password *is* wired: `makeWithContext` passes `options.password`
(`fetch.ts:203`) → `spawnDedicatedRust` sets
`OPENCODE_RUST_PASSWORD` (`fetch.ts:136`) → Rust enforces Basic auth
(`src/main.rs` middleware ~:1111). But the readiness loop
(`fetch.ts:159-169`) polls `GET /api/info` **without** an
`Authorization` header: dedicated server replies 401, `response.ok`
never true, 10s deadline expires, child stopped, silent fallback to
shared unauthenticated `RUST_TEST_URL` (`fetch.ts:209-212`). Evidence:
both tests take 10040+ ms (≈10s deadline) then fail at the first
no-auth assertion against the shared server. Probe verified locally:
dedicated with `OPENCODE_RUST_PASSWORD=secret` → no-auth `/api/info`
401, `Basic opencode:secret` 200.

Fix (upstream `src/fetch.ts` only, ~3 lines; fixes all three callers —
`make`, `serveRoutes`, `fixture/server.ts:startServer` which passes
hardcoded `"secret"` and currently also falls back):

```ts
const headers = password ? { authorization: `Basic ${btoa(`opencode:${password}`)}` } : undefined
const response = await fetch(`${base}/api/info`, { headers, signal: AbortSignal.timeout(500) })
```

Expected effect: #3 moves to :227; #4 moves to :299 (200≠204, below);
both drop ~10s. Side effect to regression-check: `startServer` files
(fs/config/mcp-route/…) start enforcing `secret` on their dedicated
server — returned `headers` already carry it (`fixture/server.ts:74`).

### #3 (stage 2) — `/api/info` version is Cargo version (Rust+shim)

After the probe fix, :214/:223 pass, then :227
`body.version == "test-version"` fails: Rust `info()` returns
`env!("CARGO_PKG_VERSION")` = `0.1.0` (`src/main.rs:89-97`);
`paths.tmp` (`/tmp/opencode`) and `capabilities.persistentPty` pass.
Fix ranked: (a) Rust reads `OPENCODE_RUST_VERSION` env (default Cargo
version) in `info()`, shim `spawnDedicatedRust` sets it from
`options.app?.version` (needs spawn-opts extension, §3) — also serves
direct-socket `ServerProcess` clients; (b) shim-only: rewrite
`version` in the forwarding handler for `/api/info`. Prefer (a).

### #4 (stage 2) — preflight contract + `cors` option never forwarded

Three stacked gaps after stage 1:
1. **Status**: Rust preflight returns `200` when allowed and falls
   through to the router (`405`) when not (`src/main.rs` ~:1144-1163;
   probe-verified 405 for unlisted origin). Effect CORS returns **204
   always**, `access-control-allow-origin` only when allowed
   (test asserts 204 for the untrusted origin too, :299-301).
   Fix in Rust middleware: always 204 empty; ACAO iff allowed.
2. **Allow-headers**: test expects exactly `"authorization"` (the
   requested header, :294-301); Rust sends a fixed list (:1152).
   Fix: echo `access-control-request-headers` when present.
3. **`options.cors` dropped**: `makeWithContext` forwards only
   password (`fetch.ts:203`); Rust reads extra origins only from
   `cors` in the startup dir's config file (`src/main.rs` ~:1105;
   `config.rs` already recovers a shim-materialized `cors` key).
   Fix: extend spawn opts (§3) → env `OPENCODE_RUST_CORS` (comma-joined,
   parsed in the middleware `extra`) **or** materialize
   `{"cors":[...]}` into the shim temp config dir. Env preferred: no
   file pollution when `config.directory` is a real user tmpdir.
   Remaining :310-414 assertions (PTY ticket guards, deleted-PTY
   replay 403) are stage-gated behind this — re-measure after.

### #8 — `session_view` ignores body (Rust route)

`src/main.rs::session_view` (~:885) has no body extractor: exists→204
always. Spec: body required `{idle:number}`, 400 `InvalidRequestError`
on missing/invalid. Fix following the `permission_reply` pattern
(`routes_misc.rs`, `Bytes` + manual parse — axum `Json` extractor
would 422, not 400): empty/non-JSON/`idle` missing or non-number →
400 `invalid_request(...)`; keep exists-check order (missing session
with valid body → 404 at :532, unreached today).

### #5–#7 — OpenAI OAuth not implemented (OAuth C, Rust integration)

First assertion is implicit: `connectOpenAI` (`fetch.test.ts:179-197`)
polls `GET /api/integration` until an `openai` integration offers
method `{type:"oauth", id:"chatgpt-browser"}`, 2s timeout. Rust
`known_integration`/`integration_list` (`routes_misc.rs` ~:5472/:5559)
only know `openrouter`/`opencode`; `integration_oauth_begin` returns
`"url": ""` with no loopback bind. `src/oauth_callback.rs`
(`start_callback_server`, one-shot) exists but has **no caller**.
Upstream algorithm to mirror (`packages/core/src/plugin/provider/openai.ts:122-178,413-426`):
bind `localhost:1455`; on EADDRINUSE `GET http://localhost:1455/cancel`
(2s timeout, errors ignored), sleep retry-delay, retry bind
(9 more attempts); then fallback port 1457 (10 attempts); then fail
with the exact message asserted at :482-485. Success returns authorize
URL `https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri=http://localhost:{port}/auth/callback&scope=openid profile email offline_access&code_challenge=…&code_challenge_method=S256&…&state=…&originator=opencode`.

Concrete Rust fix:
- Add `openai` to `known_integration` with methods
  `chatgpt-browser` (oauth, "Codex browser (legacy)") +
  `chatgpt-headless` (oauth device-code label) — schema decode at
  :185-192 only needs id+methods.
- In `integration_oauth_begin`, special-case
  `openai`+`chatgpt-browser`: implement bind/cancel/retry/fallback
  above via `oauth_callback::start_callback_server` (127.0.0.1;
  occupier in test binds both families, cancel via reqwest `GET /cancel`
  — reqwest is already a dependency) or raw `TcpListener`. Keep the
  bound listener/receiver in the attempt entry so `complete`/`cancel`
  can drop it (dropping receiver frees the port, per helper doc).
  Random `state` + PKCE S256 verifier stored in attempt; authorize
  URL built per upstream. Tests only assert status 200, `/cancel`
  observed, `redirect_uri` param — full token exchange stays stubbed.
- Both-busy → `400 {_tag:"InvalidRequestError", kind:"integration_authorization", message:<exact upstream string>}`.
- Test injects `CallbackBindRetryDelay=0` via Effect context
  (`fetch.test.ts:175`) which the shim discards — Rust cannot receive
  it. Use upstream default 200 ms (worst case ≈3.6 s of sleeps, inside
  the 30 s runner timeout); optional env override later.

## 3. `ServerProcess.start` shim patch design (upstream only, NOT applied)

**Correction to the brief's premise:** `fetch.test.ts` never calls
`ServerProcess.start` — it imports only `ServerFetch` (:13) and uses
`ServerFetch.make` ×14. Patching `process.ts` alone fixes **zero** of
the 9 fails above; the fetch-path fix is §2 stage-1 in `fetch.ts`.
A `process.ts` patch is still worthwhile (§4 rank 7) for the files
that *do* call it — `process`, `push-routes`, `pty-transport`,
`persistent-pty`, `remote-access`, `request-tracing`, `client-mcp:323`,
`browser-tunnel`, `machine-*`, `automation:286` — which today run the
real TS server (`process.ts` is unmodified upstream; shim diff is only
`fetch.ts` + `fixture/routes.ts` + `fixture/server.ts`), masking Rust.

### Upstream signature + handle (`packages/server/src/process.ts:33-180`)

```ts
start<E,R>(options: ServerOptions, lifecycle?: Lifecycle<E,R>,
           transform?: Transform, remoteURLs?: () => ReadonlyArray<string>)
Lifecycle<E,R> = { onListen(address: SocketAddress,
                   shutdown: Effect<void>) => Effect<Effect<void>, E, R> }
=> { address: NetAddress.SocketAddress        // tests: HttpServer.formatAddress(server.address)
     shutdown: Effect<void>                   // cli service mode yields it (cli/src/server-process.ts:230)
     remoteAccessDenied: Effect<string|undefined>
     updateAvailable(version: string): Effect<void>
     updated(version: string): Effect<void> } // process.test:109-112 via SSE bus
```

Semantics callers rely on: password required (fail if absent, :62);
`port:0` = ephemeral, actual port from bound address; no port scans
4096+; `onListen` fires at bind (pre-ready), its returned cleanup runs
at Scope close together with server close (:103-109); with lifecycle,
start races boot vs shutdown-latch (:179); **there is no `.stop()`** —
cleanup is Scope finalizer. Tests are `it.live` (scoped), except
`persistent-pty` handoff which forks/closes child scopes explicitly.

### Proposed patch (upstream `src/process.ts`, env-gated)

Gate `RUST_SHIM_PROCESS=1` and fall back to the renamed upstream impl
(`startUpstream`) when: env off, `transform !== undefined`
(`process.test:22` fallback-page transform cannot be honored by an
external Rust process), or `remoteURLs !== undefined`
(`process.test:262` mutates `remote.urls` post-start; Rust `/api/info`
urls are static). Reuse/extend `spawnDedicatedRust` in `fetch.ts`:

```ts
// fetch.ts: spawn opts (back-compat 5th arg), env additions:
interface RustSpawnOptions { cors?: readonly string[]; version?: string;
  hostname?: string; port?: number }
env += { OPENCODE_RUST_HOST: opts.hostname ?? "127.0.0.1",
         ...(opts.port ? {OPENCODE_RUST_PORT: String(opts.port)} : {}), // 0/undefined => probed 14601+
         ...(opts.cors?.length ? {OPENCODE_RUST_CORS: opts.cors.join(",")} : {}),
         ...(opts.version ? {OPENCODE_RUST_VERSION: opts.version} : {}) }
// readiness probe: authenticated when password set (§2 stage-1 fix)
```

```ts
// process.ts shim start:
const password = options.password ?? Effect.fail(new Error("Missing server password"))
const directory = options.config?.directory
  ?? (yield* Effect.promise(() => materializeConfigContent(options.config?.content, options.cors)))
const dbPath = options.database?.path && options.database.path !== ":memory:" ? options.database.path : undefined
const dedicated = yield* Effect.promise(() => spawnDedicatedRust(
  directory, dbPath, options.app?.channel, password,
  { cors: options.cors, version: options.app?.version,
    hostname: options.hostname, port: options.port }))
if (!dedicated) return yield* startUpstream(options, lifecycle, transform, remoteURLs)
const port = Number(new URL(dedicated.base).port)
const address = NetAddress.inetAddressFromStringUnsafe(`${options.hostname ?? "127.0.0.1"}:${port}`) // bracket IPv6 hosts
const latch = yield* Latch.make()
const stopOnce = (() => { let p; return () => p ??= dedicated.stop() })()
const shutdownTrigger = latch.open.pipe(Effect.asVoid, Effect.tap(() => Effect.promise(stopOnce)))
if (lifecycle) {
  const cleanup = yield* lifecycle.onListen(address, shutdownTrigger)
  yield* Effect.addFinalizer(() => Effect.promise(stopOnce).pipe(Effect.andThen(cleanup)))
} else if (Option.isSome(yield* Effect.serviceOption(Scope.Scope))) {
  yield* Effect.addFinalizer(() => Effect.promise(stopOnce))
} // else: register pid for sync SIGTERM on process exit (fixture/server.ts pattern)
return { address,
  shutdown: latch.await.pipe(Effect.asVoid),
  remoteAccessDenied: Effect.succeed(undefined),   // stub — see caveats
  updateAvailable: () => Effect.void,               // stub — see caveats
  updated: () => Effect.void,
  // shim extras (not upstream shape): stop: dedicated.stop, base: dedicated.base
}
```

`inetAddressFromStringUnsafe` verified in effect@4.1.0
`NetAddress.d.ts` (`SocketAddress` = `InetAddressV4 {address,port}` /
V6); `HttpServer.formatAddress(server.address)` is the only address
use in tests (also `Number(new URL(formatAddress(...)).port)`,
`rawHttpStatus` socket connect) — numeric `127.0.0.1` avoids DNS.

### Caveats (why env-gated + fallback, not blanket replace)

- `updateAvailable`/`updated` stubs: `process.test:109-112` expects
  `installation.*` SSE events on `/api/event`; Rust has no trigger
  endpoint — that test needs upstream path or a Rust endpoint.
- `remoteAccessDenied` stub: `remote-access.test.ts:94` expects the
  managed-policy deny string from config — needs real policy parse.
- `persistent-pty` handoff (:490-569): closing the original scope
  must leave the handoff daemon pid alive (:547) — a SIGTERM of the
  dedicated Rust process on scope-close contradicts it if Rust hosts
  the daemon in-process. Shared `database.path` file *is* forwarded
  correctly; keep that file on the upstream path initially.
- Nonzero `options.port`: upstream bind failure (EADDRINUSE) drives
  cli incumbent-retry (`cli/src/server-process.ts:177-203`); honoring
  exact port in spawn opts preserves it, probed-port mode must not be
  used there.
- Lifecycle timing: shim `onListen` fires post-ready (spawn returns
  after `/api/info` 200) vs upstream post-bind/pre-boot — stricter,
  safe for tests/cli registration.

## 4. Ranked fix list

| Rank | Fix | Owner/file | Unblocks |
|---|---|---|---|
| 1 | Authenticated readiness probe in `spawnDedicatedRust` | shim `fetch.ts` | #3→:227, #4→:299; −10s×2; also un-silences `startServer`/`serveRoutes` password paths |
| 2 | `permission_list_for_session` + `session_forms` session/location gates | Rust `routes_misc.rs` | #1, #9 (likely completes both) |
| 3 | `session_interrupt` exists→404 | Rust `main.rs` | #2 (completes test) |
| 4 | `session_view` body validation (`idle` required) | Rust `main.rs` | #8 (completes test) |
| 5 | `OPENCODE_RUST_VERSION` in `/api/info` + shim passes `app.version` | Rust `main.rs` + shim | #3 completes |
| 6 | CORS: preflight 204+echo headers (Rust), `OPENCODE_RUST_CORS` (shim→Rust) | Rust `main.rs` + shim | #4 first block; PTY-ticket section re-measure |
| 7 | `ServerProcess.start` shim (§3, env-gated, upstream fallback) | upstream `process.ts`/`fetch.ts` | `process`/`push-routes`/`pty-transport`/`request-tracing` coverage — **not** fetch.test |
| 8 | OpenAI OAuth C: registry entry + bind/cancel/retry/fallback + authorize URL + exact 400 | Rust `routes_misc.rs` (+`oauth_callback.rs`) | #5, #6, #7 |

Expected after ranks 1-6: fetch.test 9 fail → 3 fail (OAuth only),
assuming #4's stage-gated PTY assertions pass once preflight/auth are
correct — unverified, they sit behind :299 today.

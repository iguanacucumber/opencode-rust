# R23-3 persistent-pty.test.ts shim attempt

Scope: `/tmp/opencode/upstream/packages/server/src/process.ts` only (+ this doc).
No runner edits. No cargo run (binary deemed fresh, see below). `bun` always `nice -n 10`.

## Counts

| Run | Pass | Fail | Errors | expect() | Wall |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline, no gate (`RUST_SHIM_PROCESS` unset) | 7 | 0 | 0 | 103 | 1.84s |
| Gated `RUST_SHIM_PROCESS=1`, before process.ts fix | 1 | 6 | 3 | 19 | 100.89s |
| Gated `RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14396`, after fix | 2 | 5 | 3 | 21 | 100.89s |

Errors in gated runs = unhandled `ECONNREFUSED` pollers between tests (timeout fallout, not extra tests).

Commands (cwd `/tmp/opencode/upstream/packages/server`):

```bash
env -u RUST_SHIM_PROCESS -u RUST_TEST_URL nice -n 10 bun run ../core/script/test.ts test/persistent-pty.test.ts
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14396 RUST_BIN=$PWD/../../target/debug/opencode-rust \
  nice -n 10 bun run ../core/script/test.ts test/persistent-pty.test.ts
# single-test probe:
... bun run ../core/script/test.ts test/persistent-pty.test.ts -t 'reads the latest'   # RUST_SHIM_DEBUG=1
```

Logs: `/tmp/opencode/r23-pty/{gated,gated2,t1}.log`.

## What the test drives (wire vs in-process)

Boot: every test calls `ServerProcess.start({hostname:"127.0.0.1", port:0, password:"secret",
database:{path:<abs fixture DB>}, pty:{root:<fixture runtime>}, fs:{filewatcher:false}})`
(test:29-37 and repeats). That shape is gate-eligible in `process.ts` (loopback, port 0,
absolute DB, no transform/remoteURLs, Scope present) → shim spawns a dedicated Rust per
`start` on ports 14601+ (`fetch.ts:265 spawnDedicatedRust`, DB = fixture DB).

Only test 3 is in-process: `pty: daemon.options` (test:225) injects `fakeDaemon()`
(`packages/core/test/fixture/persistent-pty-daemon.ts:131`): an in-process unix-socket
daemon (framed JSON ops `ping/list/get/create_pty/create_pipe/rename/terminate/
prepare_handoff/...`), `options = {root, handoff:{directory, instanceID:"test",
ticket:"ticket", expiresAt}}` (fixture:283-286), registration written to
`<directory>/service.json` (fixture:264-267).

Everything else is over the wire: SDK client (`packages/client/src/promise`) + raw
`fetch` HTTP + WebSocket (`connect-token` → `/connect?ticket=...&input_protocol=1`,
binary input frames, `attached/resized/controller_changed/replay_complete` JSON frames)
+ SSE `GET /api/event`. Real shell output comes from the native PTY binary
(`OPENCODE_PTY_BIN ?? binaryPath` from `@opencode/pty`, test:21-22; `smoke` tests skip
when the binary is absent — it is present here, so all 7 ran). Rust has the full surface
(`src/routes_misc.rs:13595` persistent-pty routes, `src/pty_ws.rs` hub,
`capabilities.persistentPty:true` on `GET /api/info`).

Shared server: started fresh on 14396, temp DB `/tmp/opencode/r23-pty/shared.db`
(pid at start 933750, `/api/info` 200). Note the process shim does **not** use
`RUST_TEST_URL`: dedicated-spawn failure falls back to real TS boot (`process.ts:95`),
shared URL is only the routes-shim fallback. Shared server used here for direct probes.
Binary freshness: at start `target/debug/opencode-rust` (12:15) trailed
`src/routes_misc.rs`/`src/main.rs` (12:18); a parallel build landed mid-session and was
newer than all `src/*.rs` by the gated runs — no cargo invocation by this round.

## Per-test gated verdicts (after fix)

| # | Test | Gated | First failure / note |
| --- | --- | --- | --- |
| 1 | reads latest controlled terminal via SDK (test:24) | FAIL timeout 20s | `waitForText` (test:74) never sees `20` — Rust snapshot `text:""`, `output.tail:0` (probe below) |
| 2 | renames/resizes via SDK (test:140) | FAIL timeout 20s | same: `waitForText(..., "ready")` (test:169) |
| 3 | renames without feature check, fakeDaemon (test:215) | PASS | via upstream fallback (handoff exclusion, below) — **not Rust evidence**; pre-fix FAIL at test:240 `daemon.ops` = `[]` |
| 4 | rejects missing/not-a-directory cwd (test:269) | PASS | Rust: exact 400 `InvalidRequestError` body, empty list, valid create + shutdown all match |
| 5 | creates two terminals via client API (test:318) | FAIL 108ms | test:335 exact `toEqual({handoff:null})` — Rust returns `{data:{handoff:null,handoffDiscards:0,handoffInFlight:true,handoffRuns:1,in_flight:true,savedScripts:[]}, handoff:null, ...}` |
| 6 | isolates servers, restart handoff (test:490) | FAIL timeout 30s | `waitForText(..., "before-restart")` (test:520) |
| 7 | boots fresh when registration gone (test:571) | FAIL timeout 30s | `waitForText(..., "before-restart")` (test:601) |

Dedicated Rust processes are healthy at boot (`[rust-shim] spawning ... on
http://127.0.0.1:14602 (db <abs fixture DB>)`, readiness probe passes; no leaks after
runs — scope finalizers reap them). The `ECONNREFUSED` traces appear only after test
timeout closes the scope.

## Root causes (all Rust-side except fakeDaemon injection)

1. **Pre-attach PTY output not captured (blocks 1, 2, 6, 7).** Direct probe on shared
   14396: `POST /api/experimental/session/ses_terminal_read/terminal` with test 1's exact
   body returns 200 in 4ms (`pty_persistent_1`, pid alive as `cat`), but
   `GET .../pty_persistent_1/snapshot` minutes later: `text:""`, `output:{head:0,tail:0}`,
   `checkpoint:""`. `seq 1 20` output is lost before any WS attach; `waitForText` polls
   snapshot forever. Owner: Rust PTY hub (`src/pty_ws.rs` / `src/routes_misc.rs`
   persistent handlers) — buffer output from spawn, not only from attach.
2. **Handoff/Info response shapes carry extras (blocks 5 at test:335; would block 1 at
   test:86 exact `toEqual` read).** Rust wraps handoff in `data` and adds
   `handoffDiscards/handoffInFlight/handoffRuns/in_flight/savedScripts` to handoff and
   Info payloads. Upstream exact-match asserts reject. Owner: `src/routes_misc.rs`
   persistent-pty handlers.
3. **Daemon filesystem layout (would block 5 at test:383-387, 6 at test:543-548).**
   Test expects `<pty.root>/<uuid>/service.json` with `{pid}` under the configured root,
   pid survival across server death + explicit handoff. Rust hub creates no daemon dir /
   registration under `options.pty.root` (the shim drops `pty.root` entirely — see below).
4. **fakeDaemon injection bypass (test 3, pre-fix).** Exact injection point:
   test:218 `const daemon = yield* fakeDaemon()`, test:225 `pty: daemon.options` →
   `ServerProcess.start` → upstream `startUpstream` → `createRoutes(options)` →
   `PersistentPty` layer (`packages/core/src/persistent-pty/index.ts:185 makeLayer`,
   `:193 makeDaemonTransport(...)` adopting the handoff unix socket,
   `packages/core/src/persistent-pty/daemon.ts` protocol-9 framing).
   The process shim cannot intercept this via `process.ts` alone: `spawnDedicatedRust`
   (`fetch.ts:265`) has no pty/handoff parameter and the TS service graph is never built,
   so no `DaemonTransport` exists to capture. Pre-fix proof: wire rename passed
   (test:239 `title:"build"` matched Rust response) while `daemon.ops` stayed `[]`
   (test:240) and `list` was never called — Rust served it from its own hub.

## Change made (process.ts only)

`shimEligible` now also requires `!options.pty?.handoff` (with comment). A handoff-configured
start boots the real TS graph, same category as the existing transform/remoteURLs/port
exclusions: the shim provably cannot honor it today. Effect: test 3 passes honestly as
upstream-TS (labelled above, not counted as Rust evidence); tests 6/7 replacement/fresh
starts also boot TS (mixed-server starts), but both already fail earlier at Rust
`waitForText`, so no other count changes. When the capture recipe below lands, drop this
exclusion.

## Recipe for fetch.ts/routes.ts owner (record only, not implemented)

Capture the Daemon transport descriptor like the existing in-process intercepts
(`pendingSdkPlugins` registry, `fetch.ts:449-478`; artifact providers, `fetch.ts:783`;
routes standard replacements, `routes.ts:505`):

1. `spawnDedicatedRust` (`fetch.ts:265`, parallel-owned) gains a pty parameter (or
   `process.ts` sets env before calling it — env is inherited verbatim, `fetch.ts:319`):
   forward `options.pty.root` and, when present,
   `options.pty.handoff {directory, instanceID, ticket, expiresAt}` as e.g.
   `OPENCODE_RUST_PTY_ROOT` / `OPENCODE_RUST_PTY_HANDOFF_*` env on the dedicated spawn.
2. Rust (routes_misc/pty_ws owner) implements the daemon-socket client for
   handoff-configured servers: read `<directory>/service.json`, speak protocol-9 framed
   JSON (`daemon.ts` WireResponse/ProcessInfo schemas) to the fake (or real) daemon for
   `ping/list/get/create_pty/rename/terminate/prepare_handoff` and WS attach bridging —
   only then do `daemon.ops` assertions (test:240-241) see traffic, and only then can the
   `!options.pty?.handoff` exclusion in `process.ts` be removed.
3. Independently, Rust must create `<root>/<uuid>/service.json` daemon layout (test 5:383)
   if `pty.root` is forwarded, and fix root causes 1-2 above before tests 1/2/5/6/7 can pass.

## Verification

- Baseline 7/0/103 (`/tmp/opencode/r23-pty/` run above; log not retained, counts from stdout).
- Gated after fix: 2 pass / 5 fail / 3 errors, 21 expect(), 100.89s (`gated2.log`).
- Direct shared-server probe: create 200/4ms, snapshot `text:""` with child `cat` alive
  (`ps` shows `937967 S< cat`) — hub output bug independent of shim.
- No dedicated Rust leaks after gated runs (`ss` shows only shared 14396).

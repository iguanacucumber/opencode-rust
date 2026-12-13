# R41-2 machine-link shape-A unblock: Machines fake + link bridge in routes shim

Scope: `/tmp/opencode/upstream/packages/server/src/routes.ts` shim region only
(`rustShimIsMachineLinkUpgrade`/`rustShimRouter` bridge slot + `rustShimRoutes` body).
No Rust edits, no runner edits. `bun` always `nice -n 10`; no cargo (binary 20:27
already newer than `src/*.rs` 20:24). Pre-run poll: no `script/test.ts` /
upstream-matrix processes (clean on first poll).

## Counts (single file, ungated shim path = `NODE_ENV=test` routes shim)

Command (cwd `/tmp/opencode/upstream/packages/server`, logs
`/tmp/opencode/r41-machine-link/ungated{2,3,4}.log`):

```bash
timeout 600 env -u RUST_SHIM_PROCESS RUST_TEST_URL=http://127.0.0.1:14374 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-link.test.ts
```

Shared Rust on 14374 (temp DB `/tmp/opencode/r41-machine-link/shared.db`, killed
after; as before, dedicated per-`home()` spawns served every leg). Build check:
`bun build src/routes.ts --target=bun --outdir=…` OK.

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| r38 ungated baseline | 7 | 18 | 52 | 3.04s |
| r41 final (`ungated4.log`) | **10** | **15** (+3 errors) | **103** | 355.50s |

New shape-A passes (vs baseline passes T4/T6 shape-B + T21–T25 shape-C units):
**T3** stranger's handshake, **T7** WS-server-made-on-first-link, **T12** removed
machine's socket closed. T14 passed in one intermediate full run and failed fast
in the final run (timing-flaky, not counted). Wall is dominated by nine 30s bun
timeouts (TestClock legs, below) plus dedicated-spawn SIGTERM grace per test.

## What was implemented (routes.ts shim only, ~165 lines)

1. `Machines.Service` fake in the `rustShimRoutes` context (was missing → every
   shape-A test died at test:145 `Service not found: @opencode/Machines`;
   0 occurrences now). `add`/`invite`/`list`/`remove` proxy via the existing
   authorized forwarder (`shimSessionRequest`) to Rust
   `POST|GET|DELETE /api/experimental/machine[/{name}]`. Rust's POST both
   registers and mints the invite join, so `add` caches the row and `invite`
   re-mints via the same POST (returns `data.join`). `get(id)` checks existence
   via list (else `Machines.NotFound`) and returns an environment whose
   `files`/`spawner` die. Remaining Interface methods die; `caseInsensitive`
   → `undefined`, `transferPolicy` → unthrottled direct policy.
   List overlay (documented deviation): Rust's store never binds a link (always
   `unpaired`), so an invited machine reads `online` (linux/x64, the fake
   worker's hello) while a bridged link socket is open — the bridge cannot
   decrypt which machine a socket belongs to (this file uses one machine).
2. Machine-link WS bridge (`bridgeMachineLinkWs`, third `rustShimRouter` slot):
   dials dedicated Rust first with a raw `ws` client, so Rust pre-upgrade
   refusals (503 places-full, 404 machines-off) return as sanitized HTTP
   *before* any downstream upgrade; only on 101 does it upgrade the `home()`
   socket, create the endpoint's Watch server, and pump frames both ways
   (close codes propagated; 1005/1006 mapped to 1008 + 5ms flush — Rust drops
   TCP after its close frame, and scope disposal otherwise sends 1000).
   Gate: GET + websocket upgrade tokens + `sec-websocket-key` + exact raw path
   (borrowed normalized paths answered 401/404 in-router instead of being
   fetch-normalized into Rust's auth-exempt 101 → 500).
3. `Watch` fake: the test's own `Watch` reference is captured at layer-build
   (`yield* Watch` from `./handlers/machine`) and handed a fake `ws` server
   (`clients` Set, `headers` emitted before each client joins, client stubs
   with `readyState`/`OPEN`/`ping`/`pong` re-emitted from the upstream socket).
   Created lazily on first successful downstream upgrade only (T7 `made()`).
   `Clock` needs no fake: `home()` provides its counting wrapper itself.

Key bug found by probe: `NodeWS.WebSocket` in Bun has no `Symbol.asyncIterator`
(it threw pre-pump → downstream 500 on silent dials); bridge uses a buffered
Deferred pull instead. Also `Effect.catchAll` does not exist in effect v4
(`Effect.catch`) — caught via T12.

## First failure now, per remaining test

| Test | First failure (final run) |
| --- | --- |
| T1 runs command/files | timeout 30s; substantive blocker at test:388 — `get().spawner.spawn` dies (`machine worker protocol is not available in the Rust shim`). Worker *does* connect over the bridge (Noise+hello to Rust) and `get()` succeeds. Next: Rust must speak worker spawn/files over its link (Rust-side, out of scope here). |
| T2 reconnect/no-secret | test:420 `files.write` dies (same `get()` blocker); `:418 online` passed transiently via overlay. Spent-secret leg unreached. |
| T5 served alone | test:547 — embedded (`password:false`) OTHER path: 401 received vs 404 expected. Dedicated spawn always gets `options.password` (`secret`), so Rust auth precedes the embedded no-auth dispatch. Pre-existing shim divergence, now exposed; fixing needs spawn-password distinguishability for embedded routes (outside owned context). Legs :523–:543 pass (101/401/400/404/plain-404/open-101), incl. borrowed :533 → 401. |
| T8 machines off | test:611 — same embedded divergence (link leg is now byte-equal 404 at :607 ✓; OTHER leg fetch-forwards to passworded Rust → 401+JSON vs expected 404). |
| T9 garbage peer | isolation probe: first 4 batches close 1008 ✓ (4 expects), then hangs at the empty-frame batch (30s timeout); full run also records one :634 code mismatch (race). |
| T10/T15/T16/T19/T20 (+T13/T17 legs) | 30s timeouts — `TestClock.adjust` legs; Rust timers are wall-clock (r38 structural set, unchanged). |
| T11 strangers cap | test:724 — asking dials opened 0 (want >0): bridge→Rust dial latency means asking peers all hit the 503 cap before refused holders release places. Pre-upgrade 503 exact-bytes leg :698 passes. |
| T13 second connection | timeout — Rust does not replace a live connection with a same-key reconnect (paired store empty). |
| T17 stop | timeout in shape-A half (graceful-close/Watch CLOSING semantics vs fake clients). |
| T18 stops in a second | clients.size mismatch class (fake Watch clients deregister on upstream close; upstream holds CLOSING through its grace window), timing-flaky between runs. |

## Blockers, in order

1. **Rust worker protocol over link** (spawn/files): blocks T1/T2 substantively.
2. **Embedded-password spawn divergence** in the routes shim (401 vs 404):
   blocks T5/T8 tails. Fix belongs to the spawn/auth side of the shim, not the
   machine bridge.
3. **TestClock legs** (T10/T15/T16/T19/T20, parts of T13/T17/T18): structural,
   as r38 §1 item 4.
4. Bridge timing/close-code races: T11 asking-dial race, T9 empty-frame hang,
   T14/T18 flake between full runs.

## Verification

- Build: `bun build src/routes.ts --target=bun` OK (final).
- Full single-file ungated final: 10 pass / 15 fail / 103 expects / 355.50s
  (`ungated4.log`); intermediate runs 9/16/93 and 10/15/97 (T14 flake).
  `Service not found: @opencode/Machines`: 0 occurrences (was 36/mode in r38).
- Targeted probes: T7 pass, T12 pass (5 expects), T9 isolation 4 expects then
  empty-frame hang, T5/T8 isolated fail only at the embedded legs above.
- No leaks: shared 14374 killed (curl fails after), no 14374/146xx listeners,
  no test processes remain. Probe Rust on 14399 killed by pid.
- Own changes: only the routes.ts shim region in `/tmp/opencode/upstream`
  (pre-existing shim diff vs upstream HEAD is prior rounds' work) and this doc.
  Parallel sessions' `opencode-rust` tree edits (`src/config.rs`,
  `src/routes_misc.rs`, `README.md`, `docs/PERF.md`) untouched.

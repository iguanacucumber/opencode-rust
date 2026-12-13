# R38-2 machine-link.test.ts gated probe

Scope: docs only. New file this doc; no edits anywhere else. `bun` always
`nice -n 10`; cargo only under flock because binary stale vs HEAD `b1e3d27`
(`target/debug/opencode-rust` 18:52 < HEAD 18:59 touching
`src/main.rs`/`src/routes_misc.rs`/`src/tunnel_ws.rs`;
`flock -w 1800 /tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2 nice -n 10 cargo build`,
11.53s, binary 19:03). Parallel sessions dirtied `src/routes_misc.rs`/
`src/tunnel_ws.rs`/`src/storage.rs`/`tests/official_pty.rs` + added
`docs/r38-ci.md` during the probe window; runs used the 19:03 flock binary
built from clean `b1e3d27`. Rust citations below are by function name
(lines at HEAD).

## Counts

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| Ungated baseline (`RUST_SHIM_PROCESS` unset) | 7 | 18 | 52 | 3.04s |
| Gated `RUST_SHIM_PROCESS=1`, shared `RUST_TEST_URL=http://127.0.0.1:14376` | 5 | 20 | 35 | 42.69s |

Commands (cwd `/tmp/opencode/upstream/packages/server`, logs
`/tmp/opencode/r38-machine-link/{ungated,gated}.log`, per-test logs +
`summary.txt` under `/tmp/opencode/r38-machine-link/per-test/`):

```bash
env -u RUST_SHIM_PROCESS -u RUST_TEST_URL -u RUST_SHIM_CHANNEL \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-link.test.ts
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14376 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/machine-link.test.ts
# per-test: same env + `-t '<name substring>'` for all 25 tests, both modes
```

Shared server: fresh pid 1677356 on 14376, temp DB
`/tmp/opencode/r38-machine-link/shared.db`, `/api/info` 200. As in
r32-process, neither shim uses the shared URL when a dedicated spawn
succeeds (process shim: `spawnDedicatedRust`; routes shim:
`routes.ts` `rustShimRoutes` dedicated-or-shared fallback). Every spawn
in both full runs succeeded, so the shared server served no leg of this
file; it is recorded because the gated pattern presumes it.

Upstream file read fully: `/tmp/opencode/upstream/packages/server/test/machine-link.test.ts`,
1307 lines, 25 tests. (The 706-line snapshot under
`/tmp/opencode/r31-noise-upstream/` is an older revision; not used.)

## Premise correction (task brief vs current upstream)

Two brief premises do not hold for this file at HEAD-of-upstream:

1. **No `Iroh.Testing` here.** Zero matches for `Iroh` in
   `machine-link.test.ts`. The `Effect.provideService(Iroh.Testing, …)`
   pattern lives in `machine-routes.test.ts:45` (r36 probe). This file's
   `home()` provides only two test services: a counting wrapper around
   the real `Clock.Clock` (test:115-123,132) and the `Watch` socket
   observer (test:133-138).
2. **`makeWorker` dials Link over WS — true, but it is the test-side
   fake worker**, not a home-side binding: `worker()` (test:221-246)
   wraps core's `makeWorker` fixture (`packages/core/test/fixture/machine-worker.ts`)
   with a `connect` that does `dial(url)` (Bun `new WebSocket(url)`,
   test:169-196) + `Link.connect(socket, dialing)` (Noise XX) + hello.
   The `url` is supplied by the caller per test — which server that URL
   names is the whole question (§1).

## 1. Boot anatomy: three shapes, and where the WS dial actually lands

| Shape | Tests | Boot mechanism |
| --- | --- | --- |
| A `home()` | 18 tests (T17 second half included) | `home()` (test:88-157): `NodeHttpServer.make` on an ephemeral port serving `Context.get(context, HttpRouter).asHttpEffect()` from `Layer.build(createRoutes/createEmbeddedRoutes(…))`, with `Global` overrides, counting `Clock`, and `Watch`. Returns `{base, url: link(base), machines: Context.get(context, Machines.Service), …}` (test:140-156). `makeWorker` dials `server.url`. |
| B `ServerProcess.start` | T4 (:476), T6 (:558), T17a (:936) | `ServerProcess.start({...options(directory,true), hostname, port:0})`; raw `dial(link(base))` / `exchange(base,…)` legs. No `makeWorker`, no in-process `Machines` handle. |
| C direct handler units | T21–T25 (`pair()` test:355, `controlled()` test:1170) | Import `upgrade`/`carrier`/`keepalive` from `../src/handlers/machine` directly; no server boot at all. |

### Shape A: the intercepting shim is the *routes* shim, and it kills `home()` before any dial

`RUST_SHIM_PROCESS` gates only shape B (`process.ts:71-79`). Shape A is
intercepted by a different shim that is already active in **both** runs:

- `bun test` sets `NODE_ENV=test` (verified with an env-probe test in
  the probe dir: `NODE_ENV_IN_TEST= test`).
- `rustShimRoutesEnabled()` (`routes.ts:152-155`) is therefore true
  unless `RUST_SHIM_ROUTES=0` or `globalThis.__rustShimRealServerBoot`
  is set. Only `ServerProcess.start`'s real-boot wrapper sets that flag
  (`process.ts:132-145`, used at `:79,:97`) — `home()` never calls
  `ServerProcess.start`, so the flag is unset in both runs.
- `createRoutes` (`routes.ts:1019`) then returns `rustShimRoutes(options)`,
  ignoring `overrides`/`serviceURLs`. `createEmbeddedRoutes`
  (`routes.ts:1048-1053`) also returns the shim for
  `home({password:false})`: its sole override
  (`Global.node.replace(…)`, test:101-114) is in the
  session-admit allowlist (`rustShimSessionAdmitOverrides`,
  `routes.ts:181-209`).
- `rustShimRoutes` spawns a dedicated Rust (retrying once,
  `routes.ts:331-345`), materializes `config.content` into the
  directory (`:304-307` — contrast the process shim, §3 T4), and returns
  a context containing only `HttpRouter` plus fakes (`CodeModeApi`,
  `LocationServiceMap`, `SdkPlugins`, `Session`, `Mcp`, `Tool`,
  `McpTool`, `LocationLifecycle`, `routes.ts:1001-1010`).
  **There is no `Machines.Service` (and no `Identity.Service`) in it.**

First death for every shape-A test, both runs, **0 expects reached**:

```
error: Service not found: @opencode/Machines
```
at `home()`'s return, `machines: Context.get(context, Machines.Service)`
(test:145). The dedicated Rust spawn is logged (`[rust-shim] spawning …`,
one per dying test) but no WebSocket is ever dialed: the test dies
constructing `home()`'s return value. Note the ungated run is therefore
**not** an all-TS baseline for shape A (unlike r36-machine-routes,
where ungated ServerProcess tests boot TS with 0 spawns) — routes-shim
spawns occur with `RUST_SHIM_PROCESS` unset, because that gate does not
control the routes shim.

Even if a `Machines` fake were added to the shim context, shape A's WS
dial still could not reach Rust today: `worker()` dials the
*in-process* `NodeHttpServer` port from `home()`, whose requests enter
the shim router's `asHttpEffect` (`routes.ts:269-288`). That router
bridges WebSocket upgrades only for the exact client-MCP path
(`rustShimIsClientMcpUpgrade`, `routes.ts:250-258`, branch at `:273`;
comment at `:272`: "toWeb/fetch drops the socket"). A machine-link
upgrade would fall through to `HttpServerRequest.toWeb` + fetch-forward
and lose the socket. So the exact injection points a fix would need are
all in the routes shim, unreachable from the `ServerProcess.start` path:

1. a `Machines.Service` fake in the `rustShimRoutes` context
   (`routes.ts:1001-1010`) proxying add/invite/list/get/remove/update
   **and** `get(id).spawner`/`get(id).files` — the latter are not HTTP
   calls; they are home→worker Link messages (process spawn, file
   read/write), which would additionally require Rust to serve worker
   messages over its Noise link (today: handshake + hello + frames
   echo only, §5);
2. a machine-link WS bridge in `rustShimRouter.asHttpEffect`
   (client-MCP precedent, `routes.ts:250-273`) carrying raw sockets
   from the `home()` NodeHttpServer to the dedicated Rust port —
   preserving pre-upgrade refusals (503 when handshake places are
   full, upstream `handlers/machine.ts` `makeMachineLink`), close
   codes 1008/1009, binary framing, and ping/pong keepalive;
3. `Watch` fidelity: tests assert on the endpoint's `ws` server
   (`server.made()`, `server.sockets.clients.size`,
   `server.most()`, per-socket `readyState`/CLOSING, `linked.on("pong")`,
   test:146-152 and throughout T7/T10/T11/T15/T16/T19) — a bridge-local
   fake sockets object could approximate counts but has no upstream
   counterpart to be faithful to;
4. clock fidelity: `it.effect` tests drive the home with
   `TestClock.adjust` (test:679…) and count sleeps begun in the
   `Link.serve` span via `home().waits()` (test:115-123,153-155). Those
   waits are TS Effect fibers; the Rust counterparts (10s handshake
   deadline, 30s keepalive ping, 5s graceful-close wait in
   `tunnel_ws`) are wall-clock tokio timers that `TestClock.adjust` in
   the bun process cannot advance. Structurally excluded (T10, T11,
   T15, T16, T18, T19, T20, and the TestClock legs of T21).

### Shape B: gated dial *does* land on Rust `machine_link_upgrade`

Gated, `ServerProcess.start` spawns dedicated Rust
(`process.ts:82-96` `spawnDedicatedRust`) and returns its address
(`process.ts:99`), so `dial(link(base))` (test:481,575,941) connects
directly to Rust's `GET /api/experimental/machine/link` →
`machine_link_upgrade` (`routes_misc.rs`, snapshots invite secrets into
`MachineLinkConfig`, upgrades to `tunnel_ws::machine_link_ws_with_config`).
Auth exemption is path+upgrade exact (`main.rs` ticket-exempt clause:
`path_now == "/api/experimental/machine/link" && is_websocket_upgrade`).
Ungated, shape B boots real TS (`startRealServerBoot` sets
`__rustShimRealServerBoot`, which also disables the routes shim inside
that boot) — T4/T6 pass genuinely upstream there.

**One-line answer to the key question:** the majority `makeWorker` dial
goes to `home()`'s in-process `createRoutes` graph — neither
`ServerProcess.start`-addressed (not called) nor an `Iroh.Testing`
binding (not present in this file) — and is currently preempted by the
routes shim's missing `Machines.Service` before any dial occurs; only
the minority ServerProcess legs (T4/T6/T17a) dial Rust directly when
gated, and those legs do exercise the real Rust Noise+Frames responder.

## 2. Per-test verdicts

Spawns = `[rust-shim] spawning` lines in the isolated per-test run.
Shape-A rows are identical in both modes (routes shim, §1).

| # | Test (short) | Shape | Ungated | Gated (spawn) | First failure (gated) |
| --- | --- | --- | --- | --- | --- |
| 1 | runs a command and reads a file… | A | FAIL 1 spawn, 0 exp | FAIL 1 | `Service not found: @opencode/Machines` (test:145) |
| 2 | serves a key that reconnects… | A | FAIL 1, 0 | FAIL 1 | same |
| 3 | closes a stranger's handshake… | A | FAIL 1, 0 | FAIL 1 | same |
| 4 | takes no server password for a GET WS upgrade… | B | **PASS** 0, 22 exp | FAIL 1, 5 exp, 30s timeout | hang at test:498 `exchange` (see §3) |
| 5 | makes the same exception… served alone | A | FAIL 1, 0 | FAIL 1 | same (embedded-routes shim, §1) |
| 6 | logs no response for a request that became a WebSocket… | B | **PASS** 0, 4 exp | FAIL 1, 3 exp, 10.13s | test:582 expected 503, got 101 (§3) |
| 7 | makes its WebSocket server for the first link… | A | FAIL 1, 0 | FAIL 1 | Machines (test:145) |
| 8 | answers as an unknown route… machines off | A | FAIL 1, 0 | FAIL 1 | same |
| 9 | closes a peer that sends what no link sends… | A | FAIL 1, 0 | FAIL 1 | same |
| 10 | closes a peer that says nothing ten seconds… | A+TestClock | FAIL 1, 0 | FAIL 1 | same |
| 11 | makes no more strangers WebSockets… | A+TestClock | FAIL 1, 0 | FAIL 1 | same |
| 12 | closes the socket of a machine removed… | A | FAIL 1, 0 | FAIL 1 | same |
| 13 | serves a machine's second connection… | A | FAIL 1, 0 | FAIL 1 | same |
| 14 | leaves no socket and no handshake behind… | A | FAIL 1, 0 | FAIL 1 | same |
| 15 | gives a machine five seconds… | A+TestClock | FAIL 1, 0 | FAIL 1 | same |
| 16 | closes gracefully after hello-refused… | A+TestClock | FAIL 1, 0 | FAIL 1 | same |
| 17 | closes every link as the server begins to stop… | B+A | FAIL 1 (home), 2 exp | FAIL 1 (process), 2 exp | test:944 code 1006 ≠ 1008 (§3) |
| 18 | stops a second after it begins to… | A+TestClock | FAIL 1, 0 | FAIL 1 | Machines (test:145) |
| 19 | keeps a quiet link while its pings are answered… | A+TestClock | FAIL 1, 0 | FAIL 1 | same |
| 20 | keeps a link whose peer keeps sending… | A+TestClock | FAIL 1, 0 | FAIL 1 | same |
| 21 | on a real socket, returns from a send… | C+TestClock | PASS 0, 5 exp | PASS 0, 5 exp | — TS unit, vacuous both runs |
| 22 | on a real socket, drops a peer on the first frame… | C | PASS 0, 2 exp | PASS 0, 2 exp | — vacuous |
| 23 | hands over binary messages in order… | C | PASS 0, 6 exp | PASS 0, 6 exp | — vacuous |
| 24 | holds a send until the socket has taken it… | C+TestClock | PASS 0, 3 exp | PASS 0, 3 exp | — vacuous |
| 25 | pings every interval… | C+TestClock | PASS 0, 8 exp | PASS 0, 8 exp | — vacuous |

Full-run spawn totals corroborate: ungated 18 dedicated spawns
(14601–14618, one per shape-A first `home()`); gated 20
(14601–14620 = 17 shape-A `home()` spawns — T17 dies in its shape-B
half before reaching `home()` — plus T4/T6/T17a process spawns).
Ungated isolated expects sum exactly to the full-run 52
(22+4+2+24); gated isolated sum is 34 vs full-run 35 (one-leg race in
T4's hang region; not attributable from the `--only-failures` log).

## 3. Shape-B first failures (the only Rust-served legs)

**T4 (timeout at test:498; probe-confirmed).** Gated legs 1–5 pass
against Rust: garbage 64-byte first message → close 1008 (:487);
link upgrade 101 (:491); `Connection: keep-alive, UPGRADE` token 101
(:493); query-string 101 (:496). The 6th leg — `status("/api/experimental/job", websocket)`
expected 401 (:498) — never returns: bun's 30s timeout kills the test
with 5 expects recorded. Direct probe (`/tmp/opencode/r38-machine-link/t4probe.py`,
password Rust, channel `unknown`, raw sockets mimicking `exchange()`):

| Probe leg | Rust response | Socket behavior |
| --- | --- | --- |
| link upgrade, no auth | 101 | closes on client destroy (as `exchange` expects) |
| `/api/experimental/job`, upgrade headers, no auth | 401 `UnauthorizedError` + `www-authenticate` | **stays open >3s** (keep-alive; request asked `Connection: Upgrade`) |
| `/api/experimental/machine/other`, same headers (control) | 401 | stays open >3s |
| link path, auth only, no upgrade | **400** `Connection header did not include 'upgrade'` + `connection: close` | closes |

`exchange()` (test:292-315) destroys the socket only when the response
starts `HTTP/1.1 101`, otherwise awaits `once(socket, "close")` — a
keep-alive 401 therefore hangs it indefinitely. Upstream closes such
sockets (Node upgrade handling); Rust/hyper keeps them alive. Masked
next failure behind the hang: auth-only link GET expects 404 (:502,
and impostor equality :505-513), Rust answers 400 — already pinned
as-is by `machine_link_upgrade_101_leg` (§5), so this is a deliberate-
divergence decision, not yet a parity claim. Note also the coincidental
element in legs 1–5: the process shim drops `config.content`
(`experimental.machines:true`, test:74) — only `media_blob` is mined
from it (`process.ts:91,121-128`) — so gated Rust runs with machines
off (`unknown` channel, `machines_enabled` in `routes_misc.rs`), yet
the upgrade legs pass because Rust's `machine_link_upgrade` route is
not behind `machines_gate` at all. Two wrongs make a 101; do not read
legs 1–5 as machines-flag parity.

**T6 (test:582, handshake-place cap).** First two expects pass against
Rust: 64-byte garbage → closed 1008 (:577, `CLOSED`); 32 dial-only
peers all `opened` (:581). Third expect fails: with all 32 places
held, a further upgrade must be answered pre-upgrade as
`503 Service Unavailable` (:582-584; upstream semaphore
`withPermitsIfAvailable` at `handlers/machine.ts` `makeMachineLink`,
503 at its `Option.isNone` branch) — Rust has no such cap in
`machine_link_upgrade` and answers **101**. Test duration 10.13s
despite the immediate mismatch (scope teardown over the 33 held
sockets/Rust 10s handshake deadline). Masked behind it: the logging
leg (:563-571,585-586) asserts on an Effect `Logger.layer` annotation
stream (`http.status` per link-path request) that a Rust child cannot
produce.

**T17 (test:944, shutdown close code).** Gated: `peer.opened` ✓ (:942);
`Scope.close(process)` (:943) runs the process-shim finalizer
(`process.ts:102-103` → `dedicated.stop()` SIGTERM, 3s grace in
`fetch.ts`); the WS peer observes code **1006** (TCP drop on process
exit), expected graceful **1008** (`CLOSED`, :944). Upstream achieves
1008 by closing the routes scope, whose `ws` server release closes
every client with `CLOSE` before terminating stragglers
(`handlers/machine.ts` server release). Rust link sockets are
socket-scoped in `machine_link_ws_with_config` with no server-wide
registry to close on shutdown. Ungated, T17a passes both expects on TS
and the test then dies at shape-A `home()` (Machines, test:145;
2 expects, 1 home spawn) — the two modes die in opposite halves.

## 4. What is Rust-served under gate, in one line

Shape-B legs only: T4 legs 1–5 pass then hang; T6 legs 1–2 pass then
cap-fail; T17a leg 1 passes then close-code-fails. All 18 shape-A
tests die pre-dial at the routes shim's missing `Machines.Service` in
**both** modes; all 5 passes gated are shape-C TS handler units,
identical ungated. Gated 5/25 therefore overstates Rust evidence
(0 full passes are Rust-served) while understating Rust execution
(3 tests boot Rust and walk real legs).

## 5. Leg-level coverage already active in ported tests

Black-box interop is already proven (r35) and is precisely the
shape-B topology minus the harness: the in-crate test harvests the
invite secret from Rust's own `machine_add` join string, then drives a
real `snow` Noise-XX initiator against the Rust port directly.

| Upstream leg (this file) | Active in-crate evidence |
| --- | --- |
| T4 upgrade 101 / token / query legs; unauth non-upgrade 401; auth-only leg | `machine_link_upgrade_101_leg` (`official_experimental.rs`, asserts 101 / authed-non-upgrade **400** / unauth 401) |
| T3/T9 stranger & garbage first frames → bare 1008, no app frame | `machine_link_garbage_frames_close_1008` (carrier-garbage + text-frame legs) |
| `worker()` Noise XX + hello admission; T3 wrong-secret/no-proof refusal shape | `machine_link_black_box_interop` (snow initiator → welcome=name, Frames hello protocol 3 accepted, echo round-trip, wrong-secret silent 1008) |
| T16 hello-refused `protocol-mismatch` hint fields | `tunnel_ws` unit `link_hello_protocol_mismatch_gets_hello_refused_hint` |
| T2 reconnect-without-secret admission (unit level) | `tunnel_ws` unit `link_paired_key_reconnect_without_secret_admits` — **caveat:** unit config injects `paired`; production `machine_link_upgrade` passes `paired: Vec::new()` ("not persisted by this store yet"), so prod no-secret reconnect (T2) would refuse today |
| T9/T22 oversized & short-frame refusal; frame reassembly/rekey | `tunnel_ws` units `link_refusals_bad_proof_flag_and_unknown_key`, `link_frames_resume_mid_message_restores_reassembly`, `link_rekey_at_small_interval_echoes_across_thresholds`, `link_handshake_hello_and_frames_echo_duplex`, `ping_frames_get_pong` |
| T21–T25 carrier order/text/flood, send-stall, keepalive intervals | **partial:** wire semantics in the `tunnel_ws` `link_*` units above; the TestClock-scheduled assertions (60s stall, 30s ping cadence) have no Rust analogue — Rust timers are wall-clock |
| 32-place cap + pre-upgrade 503 (T6:582, T11); `Watch`/`made()`/clients counts (T7, T10, T11, T15, T16, T18); 10s silent-peer deadline (T10); 5s CLOSING grace (T15, T16); 1s stop bound (T18); logging suppression (T6); machines-off unknown-route equivalence (T8); online/offline/replace/remove transitions + spent-secret refusal (T1, T2, T12, T13); worker spawn/files over link (T1, T13, T20) | **none** — all need either the shape-A `Machines`/`Watch`/`Clock` graph or Rust link-server behaviors listed in §6 |

## 6. Recommendation: stay NOT-RUN (do not add to A runner)

1. **Now:** gated is 5/20 with zero Rust-served passes (§4), and T4
   gated burns a **30s bun timeout** (the :498 hang) — a wall-time
   hazard for any runner including this file, exactly as flagged for
   machine-routes in r36. The 5 passes are shape-C TS units that would
   pass with no Rust present.
2. **Shim fix is not a tweak:** shape A would need a `Machines.Service`
   fake + machine-link WS bridge + `Watch` fake in `rustShimRoutes`
   (§1, items 1–4), and its `it.effect` TestClock legs are structurally
   unreachable against a wall-clock Rust child regardless. Do not
   instead set `RUST_SHIM_ROUTES=0` for this file: that converts the
   gated run to vacuous TS passes (honest only if annotated as such,
   cf. r32 T1/T3 doctrine) and buys no Rust evidence.
3. **Rust fixes before any re-probe (shape B only, record only):**
   (a) close the socket on auth rejection of upgrade-shaped requests
   to non-link routes (or `connection: close`), un-hanging T4:498 —
   S–M, middleware in `src/main.rs`; (b) 32-handshake-place semaphore
   in `machine_link_upgrade` answering the exact empty 503 body
   (T6:582-584 asserts the status line; T11:698-700 the exact bytes
   for the shape-A twin) — S; (c) link-socket registry + graceful
   1008 close on SIGTERM/shutdown (T17:944) — M; (d) decide auth-only
   link GET 404-vs-400 parity (T4:502; changing it breaks the pinned
   400 in `machine_link_upgrade_101_leg`) — decision + S; (e) gate
   `machine_link_upgrade` by `machines_enabled` to match upstream
   dispatch (machines-off ⇒ unknown route), replacing today's
   coincidental pass with faithful flag behavior — S, but re-check
   T4 legs 1–5 expectations after (a)–(d).
4. **Only then** re-probe the three shape-B tests in isolation; shape
   A/C remain NOT-RUN structural (in-process `createRoutes` graph +
   `TestClock`), with their wire legs covered only via §5 mirrors.

## Verification

- Ungated 7/18/52/3.04s (`ungated.log`): shape-B T4/T6 pass on TS boot
  (22/4 expects, 0 spawns); 18 shape-A fails `Service not found:
  @opencode/Machines` (36 log occurrences incl. cause printing), each
  with exactly 1 routes-shim dedicated spawn (14601–14618); shape-C
  T21–T25 pass (24 expects).
- Gated 5/20/35/42.69s (`gated.log`): 20 spawns 14601–14620; T4 fails
  by 30s timeout (5 expects), T6 fails test:582 503-vs-101 (3 expects,
  10.13s), T17 fails test:944 1006-vs-1008 (2 expects); shape-A fails
  identical to ungated; shape-C passes identical. Isolated per-test
  runs (`per-test/summary.txt`, 25 tests × 2 modes) reproduced every
  attribution above (spawn counts, expect counts, first-failure lines).
- Direct probe (`t4probe.py`, password Rust on 14476): link upgrade
  101 closes on destroy; upgrade-shaped 401s to `/api/experimental/job`
  and `/api/experimental/machine/other` keep the socket open >3s
  (the T4:498 hang); auth-only link GET → 400 + `connection: close`.
- No leaks: shared 14376 killed after runs; no listeners on
  14376/146xx afterward. Own changes: only this new doc (parallel
  sessions edited `src/`/`tests/` and added `docs/r38-ci.md`
  concurrently; probes used the 19:03 flock-built `b1e3d27` binary).

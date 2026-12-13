# R41-4 — `browser-tunnel.test.ts` gated probe post-RPC-surface: 0/2 gated (attach event dies on TS decode: missing envelope `location`); ungated 2/2 vacuous TS

Round 41, subagent 4. **Docs only: this file is the only file added.**
No Rust, shim, runner, or test edits. Runs: ungated baseline + gated
(`RUST_SHIM_PROCESS=1`, shared Rust on port 14373) + direct wire probes
against dedicated-mimic Rust servers + one scratch TS-client probe and one
schema-decode probe (all scratch under `/tmp/opencode/r41-bt/`).

Sources:

- `/tmp/opencode/upstream/packages/server/test/browser-tunnel.test.ts`
  (250 lines, 2 `it.live` bodies).
- Upstream harness: `packages/server/src/process.ts` (shim branch
  `:71-96`, `mediaBlobFlag` `:121-128`, real-door gateway reserve
  `:233-238`), `src/fetch.ts` (`spawnDedicatedRust` `:266-356`,
  `findFreePort` range 14601–15600 `:47-48`, `materializeContentIntoDirectory`
  `:142`), `src/routes.ts` (`rustShimRoutes` `:306`, real-boot gate `:152`).
- Client: `packages/client/src/effect/client.ts:53-58`
  (`RpcClientRuntime.make(raw.rpc.call, subscribe)`),
  `packages/client/src/promise/generated/client.ts:2887-2900`
  (`POST /api/rpc/{rpcID}/{method}`, body `{input}`).
- Event schema: `packages/protocol/src/groups/event.ts:13-20`
  (`V2Event.rpc` requires `location: Location.PublicRef`),
  `packages/schema/src/location.ts:14` (`PublicRef = {directory}`),
  `packages/core/src/rpc.ts:286` (upstream emit carries `location: ref`).
- Rust: `src/routes_misc.rs` (`list_plugins` `:69`, `rpc_call` `:10607`,
  `browser_stream_tunnel_enabled` `:10556`, `publish_browser_command_control`
  `:10511`, `publish_browser_attached_control` `:12862`),
  `src/events.rs` (`envelope` `:835`), `src/tunnel_ws.rs`
  (`add_reserved_local_port` `:1335`, `open_legacy_tunnel` `:762`,
  `park_attachment` `:1090`, protected-port denial `:1563`).
- Prior: `docs/r23-browser-tunnel.md` (pre-RPC-surface assessment, NOT-RUN),
  `docs/r36-final-assessment.md:40`.

## 0. One-screen answer

- **Gated (`RUST_SHIM_PROCESS=1`): 0 pass / 2 fail.** Both tests die with the
  same 10s `TimeoutError` at ~10.2s. Spawn attribution is clean: one
  dedicated Rust per test (ports 14601, 14602). **Plugin poll now passes**
  (Rust `list_plugins` unconditionally returns `opencode.browser`; TS-client
  probe: first poll at +63ms). Session create and `server.connected` pass.
  The attach RPC **does** reach Rust over HTTP, parks, and Rust publishes
  `rpc.experimental.browser.control {type:"attached",…}` — but the envelope
  lacks the `location` field the TS client's `V2Event.rpc` schema requires,
  so the client's SSE decode rejects the frame
  (`SchemaError: Missing key at ["location"]`, decode-probe proven), the
  forked subscription fiber dies unobserved, and
  `Deferred.await(attached)` (`browser-tunnel.test.ts:125`) times out.
  Zero `expect()` assertions are reached in either test.
- **Ungated baseline: 2 pass / 0 fail, 19 expect(), 2.93s** — vacuous:
  real TS `ServerProcess` boot (`startRealServerBoot` → upstream
  `createRoutes` graph), zero dedicated Rust spawns
  (`RUST_SHIM_DEBUG=1` produced no spawn lines). Proves TS only.
- **Transport question settled: HTTP RPC.** The test registers no plugin
  in-process (no `SdkPlugins`, no core-API ctx anywhere in the file).
  `Browser.Definition` is imported (`:19`) purely as the RPC schema for
  `client.rpc(...)`; attach is `POST /api/rpc/experimental.browser/attach`
  with `{input}` body. On the shim door there is no TS plugin host at all —
  Rust `rpc_call` is the registration substitute and demonstrably receives
  the attach (probe: parks, resolves `"replaced"` on supersede, `"closed"`
  on WS-mux end).
- **Every other leg is wire-verified against Rust** (dedicated-mimic
  probes, §4): ticket mint, grant, legacy relay (both modes), WS refusal
  matrix 6×403, `/api/info` 401, single-use 101→403, `StreamWire`
  OPEN→OPENED + DATA echo, replacement GOAWAY + close 4002 + ticket
  revocation. Two further remainders wait behind the first (§5):
  process-shim config drop (test 1 capabilities) and unregistered own
  listen port (test 1 legacy-block leg).
- **Verdict: NOT a runner candidate yet.** Remainder list R1–R3 (§5).
  R1 (envelope `location`) is a small Rust fix and unblocks test 2
  outright (all its legs probe-verified); R2 is harness-side config
  materialization in the `process.ts` shim branch; R3 is one boot-time
  `add_reserved_local_port(listen_port)` call. After all three, place in
  `scripts/upstream-a.sh` only (only runner with `RUST_SHIM_PROCESS=1`;
  b/c unset the gate and would pass vacuously against TS).

## 1. Boot sequence, precisely (no in-process plugin registration in the test)

`browser-tunnel.test.ts` imports (§top): `Browser.Definition` from
`plugin-browser/src/rpc` (`:19`, schema only), `BrowserTunnelHost` /
`StreamWire` constants+codec (`:20`), `ServerProcess` (`:21`). No
`SdkPlugins` reference exists in the file.

`bootServer` (`:69-103`), both tests:

1. `tmpdirScoped` directory (`:71`).
2. `ServerProcess.start<never,never>({hostname:"127.0.0.1", port:0,
   password:"secret", app:{version:"test-version"},
   database:{path:":memory:"}, models:{fetch:false},
   fs:{filewatcher:false}, config:{directory, project:false,
   content: JSON.stringify({experimental:{browser_stream_tunnel:enabled}})}})`
   (`:72-85`).
3. Effect `OpenCode.make({baseUrl})` client with Basic auth injected
   (`:88-93`).
4. `client.plugin.list({location})` repeated every 50ms until some entry
   `id === "opencode.browser"`, schedule `upTo(10s)` (`:95-100`).
5. `client.session.create({location})` (`:101`); returns
   `rpc: client.rpc(Browser.Definition)` (`:102`).

`attachBrowser` (`:105-127`): forked `client.event.subscribe()` stream;
await `server.connected` (5s, `:121`); fork
`env.rpc.attach({sessionID, connectionID, version:4}, {location})`
(`:122-124`); await `attached` Deferred (10s, `:125`), matching events of
type `rpc.experimental.browser.control` with `data.type==="attached"` and
the connectionID (`:113-116`).

Where plugin registration actually happens, per door
(`packages/server/src/process.ts:59-115`):

| Door | Gate | What serves `/api/plugin`, RPC, SSE |
|---|---|---|
| Process shim | `RUST_SHIM_PROCESS=1`, loopback, port 0, `:memory:`/absent/absolute DB, no transform/remoteURLs, Scope present (`:71-78`) | Dedicated Rust process only (`spawnDedicatedRust` `:82-96`). No TS router, no `createRoutes`, no plugin host, no `SdkPlugins` ctx is ever built. |
| Real boot | otherwise (`:79`, `:97` fallback) | In-process TS: `createRoutes` under `startRealServerBoot` (sets `__rustShimRealServerBoot`, `routes.ts:152` → upstream graph). Builtin `opencode.browser` registers `Browser.Definition` inside the plugin host via `ctx.rpc.register` (`plugin-browser/src/connection.ts:266`) against a live plugin ctx. Gateway port reserve at `process.ts:233-238`. |

So the "in-process `SdkPlugins`" hypothesis is wrong for this test on both
doors: the test never registers anything; on the real door registration is
inside the booted TS server (which is why ungated passes), and on the shim
door Rust's `rpc_call` (`routes_misc.rs:10607`, special-cased
`experimental.browser` methods `attach/state/command/result/tunnel.*`)
receives the identical HTTP wire. The fake `SdkPlugins.Service` in
`rustShimRoutes` (`routes.ts:306` area) is unreachable here — this test
never builds `createRoutes` on the shim path.

Attach transport, end to end: `client.rpc(...)` =
`RpcClientRuntime.make((input) => raw.rpc.call(input), subscribe)`
(`client/src/effect/client.ts:53-58`); raw call =
`POST /api/rpc/{encodeURIComponent(rpcID)}/{encodeURIComponent(method)}`
with `query {location}`, body `{input}` (promise generated client
`:2887-2900`). Success `{output}`, declared errors 400
`{_tag:"RpcError", type, message, data?}`, `attach` parks server-side and
resolves `"closed"|"replaced"` (`rpc.ts:753-755`). Control events return
on the SSE stream (`GET /api/event`, decoded as `OpenCodeEvent` union).

## 2. Runs

Matrix hygiene first: at 2026-12-13T20:26:46+04:00 no upstream matrix
processes existed (no `upstream-[abc].sh`, no `core/script/test.ts`, no bun
test processes; only the unrelated harness `opencode serve --service`).
Bounded wait released immediately. Binary was stale (mtime 20:16:44 vs
`src/{routes_misc,tunnel_ws}.rs` 20:24:53 at HEAD `de6121d`), so:
`flock /tmp/opencode/cargo.lock bash -c 'CARGO_BUILD_JOBS=2 nice -n 10
cargo build'` — finished in 0.11s against the concurrently refreshed
binary (mtime 20:27:20), no compilation needed from this round. HEAD moved
mid-session to `c714f5d` (parallel parent commit; verified its diff does
not touch `routes_misc.rs`/`tunnel_ws.rs` envelope or tunnel surface —
`events.rs` +7 lines is SSE id ordering only). All runs below used the
shared Rust on **14373** (`RUST_TEST_URL=http://127.0.0.1:14373`,
`RUST_BIN=…/target/debug/opencode-rust`, `RUST_SHIM_DEBUG=1` for
spawn attribution; dedicated shim spawns take ports from the 14601–15600
`findFreePort` range per `fetch.ts:47-48,315-323`, so 14373 is the shared
fallback, not the per-test SUT).

```sh
cd /tmp/opencode/upstream/packages/server
# ungated baseline
env -u RUST_SHIM_PROCESS RUST_SHIM_DEBUG=1 RUST_TEST_URL=http://127.0.0.1:14373 \
  RUST_BIN=…/target/debug/opencode-rust nice -n 10 bun run ../core/script/test.ts test/browser-tunnel.test.ts
# gated
env RUST_SHIM_PROCESS=1 RUST_SHIM_DEBUG=1 RUST_TEST_URL=http://127.0.0.1:14373 \
  RUST_BIN=…/target/debug/opencode-rust nice -n 10 bun run ../core/script/test.ts test/browser-tunnel.test.ts
```

| Run | Result | Spawn attribution | First failure |
|---|---|---|---|
| Ungated | **2 pass / 0 fail**, 19 expect(), 2.93s, rc=0 | None. No `spawning …` debug lines. Real TS boot (`process.ts:79` → `startUpstream`, upstream `createRoutes` via `__rustShimRealServerBoot`). Shared Rust 14373 not contacted by the test client (base = TS listener). | — (vacuous pass, TS-only evidence) |
| Gated test 1 (`:129-220`, tunnel enabled) | fail, 10164ms | Dedicated Rust `127.0.0.1:14601`, dir `/tmp/oc-…/opencode-browser-tunnel-eO3lTm`, own temp DB (log line verbatim) | 10s `TimeoutError` awaiting `attached` (`:125`) |
| Gated test 2 (`:222-250`, tunnel off) | fail, 10200ms | Dedicated Rust `127.0.0.1:14602`, dir `/tmp/oc-…/opencode-browser-tunnel-J1wHON` | 10s `TimeoutError` awaiting `attached` (`:125`) |

Gated totals: **0 pass / 2 fail**, total 21.58s, rc=1, no expect() count
printed (no assertion reached). Per-test duration ≈ one 10s wait, which
rules out the plugin poll burning its window: had the poll consumed 10s,
the attach wait would have run into bun's 20s test timeout instead
(r23 signature). The TS-client probe (§3) confirms the poll succeeds on
the first response.

## 3. First-failure anatomy (both gated tests identical)

1. Dedicated Rust spawns (14601/14602), boot + Basic auth OK.
2. Plugin poll: **passes immediately** — Rust `list_plugins`
   (`routes_misc.rs:69-79`) returns
   `[{id:"opencode.browser", source:{type:"builtin"}, features:{server:true}, state:{status:"active"}}]`
   (schema-valid per `schema/src/plugin.ts:27-56`; test reads only `id`).
   TS-client probe against dedicated-mimic Rust: poll done at +63ms.
   (Direct curl on shared 14373 agrees.)
3. `session.create` passes (TS probe +83ms).
4. SSE `server.connected` passes (`:121` 5s await satisfied; +84ms in
   probe). Its schema tolerates the Rust envelope (`location` optional in
   the `server.connected` union member).
5. `attach` HTTP RPC fires and parks Rust-side (python wire probe:
   `ATTACHED` control emitted, attach promise unresolved until
   closed/replaced; TS probe: `attach forked` at +225ms, no error).
6. **Break point:** Rust publishes the control via
   `publish_browser_attached_control` (`routes_misc.rs:12862-12874`) →
   `bus.envelope(type, None, data)` (`events.rs:835`), which emits only
   `{id, created, type, data}`. Upstream `V2Event.rpc`
   (`protocol/groups/event.ts:13-20`) requires `location: Location.PublicRef`
   (`{directory}`, `schema/location.ts:14`); upstream core emit supplies
   it (`core/src/rpc.ts:286`, `location: ref`). The TS effect client's
   SSE decode therefore fails on this frame; the forked `runForEach`
   fiber dies (forkScoped, unobserved by the test), the `attached`
   Deferred never succeeds, and `Deferred.await(attached)` times out at
   10s (`:125`). Bun reports the leaked `TimeoutError: Operation timed
   out after '10s'` for both tests.

Proof (scratch decode probe, upstream `OpenCodeEvent` schema from
`@opencode/protocol` via effect 4.1.0, exact Rust frame captured raw over
SSE):

```
rust-frame    DECODE FAIL  SchemaError "Missing key\n  at [\"location\"]"
with-location DECODE OK    {…, "location":{"directory":"/tmp/opencode/r41-bt/probe1"}, …}
```

Raw-SSE consumers (python/curl) see a well-formed frame — Rust emits,
parks, and resolves correctly; only the schema-strict TS client drops it.
This defect also covers `publish_browser_command_control`
(`routes_misc.rs:10511-10517`, same envelope path) — command controls
would die identically (not exercised by this test file). These are the
only two `rpc.*` publish sites in Rust (grep-verified).

## 4. Wire-probe leg map (dedicated-mimic Rust, password `secret`)

Probes ran against throwaway Rust servers with dedicated-spawn env
(`OPENCODE_RUST_CHANNEL=unknown`, fresh dirs): probe1 (14374, no config
file — mirrors the gated door where `config.content` is dropped) and
probe2 (14375, `opencode.json` with `browser_stream_tunnel:true`).
Python stdlib only (urllib + raw sockets + manual WS framing), scratch
`/tmp/opencode/r41-bt/probe{1..5}.py`.

| Leg (test line) | Probe result |
|---|---|
| Plugin poll `:95-100` | ✅ 200, `opencode.browser` first response (curl + TS probe +63ms) |
| Session create `:101`, `server.connected` `:112` | ✅ both |
| `attach` parks + `attached` control `:122-125` | ✅ parks; frame emitted with correct data — ❌ envelope missing `location` (R1, §3) |
| Capabilities when enabled `:137` | ✅ `["tunnel.ws.v1"]` with config present (probe2) / ❌ absent in gated config-drop conditions (probe1; R2) |
| Capabilities absent when off `:230` | ✅ absent (probe1 disabled) |
| `tunnel.ticket` `:139-142,:234` | ✅ enabled: 200 `{ticket, expiresIn:30, protocol:1, path:"/api/experimental/browser/tunnel"}`; disabled: 400 `unavailable` |
| `tunnel.grant` `:237` | ✅ enabled 200 `{}`; disabled 400 `unavailable` |
| Refusal matrix 6×403 `:152-163` | ✅ wrong location / `?ticket=` / empty ticket+auth / wrong connection / wrong session / bad origin — all 403 (probe2, raw sockets) |
| `/api/info` + tunnel headers 401 `:164-166` | ✅ 401 |
| Good WS upgrade 101, ticket reuse 403 `:169-178` | ✅ 101, then 403 (probe2) |
| `StreamWire` OPEN→OPENED, DATA echo `:180-199` | ✅ OPENED{streamID:1, initialWindow:1572864}, DATA `x` echoed byte-identical |
| Legacy `tunnel.open` to own port blocked `:201-209` | ❌ **200 success** (probe3, WS held open) — expected 400 `unavailable`/`"blocked"` (R3). Egress denial string itself is correct (`tunnel_ws.rs:1563`) |
| Replacement: socket close 4002, unused ticket 403 `:211-216` | ✅ GOAWAY(ATTACHMENT_CLOSED/replaced-reason) frame + WS close **4002 "replaced"**, prior attach resolves `"replaced"`, unused ticket → 403, new attach parks (probe4) |
| Legacy relay off-mode `:241-246` | ✅ open→write `eA==`→read `"x"`→close, all 200 (probe1 disabled) |

Suite-visible count today: gated 0/2 (no expect reached); ungated vacuous
2/2. Wire-level, 13 of 14 leg groups pass; the 2 failures are R1 (envelope,
blocks all) and the R3 own-port leg, plus R2's gated-only config absence
(probe2 shows the Rust side is correct when config arrives).

## 5. Structural remainder list (in surfacing order)

**R1 — `rpc.*.control` envelope missing `location` (blocks both tests).**
`publish_browser_attached_control` (`routes_misc.rs:12862`) and
`publish_browser_command_control` (`:10511`) publish
`bus.envelope(type, None, data)`; `envelope` (`events.rs:835`) has no
location parameter and emits `{id,created,type,data}` only. Fix shape:
add `location: {directory: <binding location_directory ?? AppState.directory>}`
to these two publishes (extend `envelope` or insert at the publish sites;
upstream supplies the plugin ctx location, `core/src/rpc.ts:286`).
Post-R1 expectation: **test 2 passes outright** (every leg probe-verified
in disabled mode); test 1 advances to R2.

**R2 — Process-shim door drops `config.content` (test 1 `:137`).**
The shim branch (`process.ts:82-96`) calls `spawnDedicatedRust(directory,
…, mediaBlobFlag(content), …)` — the media-blob boolean is translated
(`process.ts:121-128`) but `experimental.browser_stream_tunnel` is neither
materialized into `<directory>/opencode.json` (contrast
`materializeContentIntoDirectory`, `fetch.ts:142`, used by the
`createRoutes` shim at `routes.ts:306`) nor passed as an env flag
(`spawnDedicatedRust` env `fetch.ts:327-356` has no tunnel key). Rust's
snapshot (`browser_stream_tunnel_enabled`, `routes_misc.rs:10556-10605`)
therefore resolves: no `OPENCODE_FLAGS` → no config documents in the
tmpdir → channel fallback `"unknown"` (forced by `fetch.ts:337`) → `false`.
Probe1 (exact gated conditions) reproduced: `attached` without
`capabilities`, ticket `unavailable` — test 1 would fail `:137`
`expect(caps).toContain(STREAM_CAPABILITY)`. Test 2 is coincidentally
correct (expects disabled). Fix shape (harness-side, upstream worktree):
materialize `config.content` in the process-shim branch before spawn
(template: `mediaBlobFlag` + `fetch.ts:materializeContentIntoDirectory`),
or add a dedicated env translation analog. Probe2 verifies Rust behaves
correctly once the config file exists.

**R3 — Own listen port never reserved (test 1 `:202-209`).**
`add_reserved_local_port` (`tunnel_ws.rs:1335`) is called only from a unit
test (`tunnel_ws.rs:4712`); no boot path registers the server's own port
(upstream real door: `process.ts:233-238`). `egress_evaluate`
(`tunnel_ws.rs:1561-1564`) already returns the exact
`"Target blocked by egress policy: protected local port."` once
`is_reserved_port` sees the port. Probe3 (WS held open, as in the test):
`tunnel.open 127.0.0.1:<own>` → 200 `{output:"<tunnelID>"}`; expected 400
`unavailable` with `"blocked"`. Fix shape: register the effective listen
port at Rust boot (`main.rs` bind site), analog `process.ts:235-236`.

No other remainders found. Explicitly not reached in the gated run (and
therefore not gated-verified, only wire-probed): refusal matrix,
StreamWire exchange, reserved-port leg, replacement leg — all pass at
wire level per §4 except R3's leg.

## 6. Verdict

**Not a runner candidate yet; do not add to any runner this round.**
Current ledger agrees (`scripts/official-full.sh:72` NOT-RUN;
`docs/r23-browser-tunnel.md` §7). The r23 blockers (plugin list empty, no
RPC registry, echo-stub tunnel) are gone — poll, attach parking, ticket
gateway, refusal matrix, StreamMux egress, replacement semantics, and
legacy relay all work over HTTP/WS against dedicated Rust. What remains
is R1+R2+R3 above, in that surfacing order. After they land, placement is
`scripts/upstream-a.sh` FILES only (process-shim substrate;
`upstream-b.sh`/`upstream-c.sh` unset `RUST_SHIM_PROCESS` and would boot
real TS — vacuous evidence). Expected then: 2/0 genuine-Rust (test 2
needs only R1; test 1 needs R1+R2+R3). Re-probe gated after R1 before
any runner edit — R2/R3 are predicted from code+probe, not yet observed
in-suite.

## 7. Verification record

- Waits/cleanliness: matrix-process check at start (§2) — none found,
  bounded wait released immediately. `bun` runs `nice -n 10` only; cargo
  only under `flock /tmp/opencode/cargo.lock` (binary stale at start;
  build was a no-op finish against concurrent refresh).
- Ungated: 2 pass / 0 fail / 19 expect, 2.93s, rc=0, zero Rust spawns.
- Gated: 0 pass / 2 fail, 21.58s, rc=1; dedicated spawns 14601 (test 1,
  10164ms) and 14602 (test 2, 10200ms), both `TimeoutError '10s'` at the
  `attached` await.
- Probes (logs + scripts in `/tmp/opencode/r41-bt/`): python wire probes
  1–5 per §4 (plugin/session/SSE/attach/ticket/grant/legacy/matrix/
  StreamWire/replacement/own-port), TS-client probe (poll +63ms, session,
  connected, attach forked +225ms, then silence), schema-decode probe
  (`Missing key ["location"]` → OK with location). Probe servers on
  14373/14374/14375 killed via `fuser -k`; ports 14373–14375 and
  14601–14602 verified free afterwards.
- No edits to `src/**`, `tests/**`, `scripts/**`, or the upstream worktree
  by this round (HEAD moved `de6121d`→`c714f5d` from a parallel parent
  commit mid-session; diff verified not to touch this surface). Only new
  file: this doc. Scratch confined to `/tmp/opencode/r41-bt/`.

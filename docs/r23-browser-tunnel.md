# R23-7 — `browser-tunnel.test.ts` assessment: NOT-RUN, structural (plugin RPC + StreamWire host absent in Rust)

Round 23, subagent 7. **Docs only: this file is the only file owned or changed.**
No shim edits, no Rust edits, no cargo builds. One baseline bun run against a
fresh pre-existing binary (§4), plus short curl probes on throwaway Rust
servers (§4.2). No runner scripts edited.

Sources:

- `/tmp/opencode/upstream/packages/server/test/browser-tunnel.test.ts`
  (250 lines, 2 test bodies, 19 `expect(` sites).
- Protocol group `packages/protocol/src/groups/experimental/browser-tunnel.ts`
  (41 lines).
- Upstream SUT pieces: `packages/server/src/{process.ts,routes.ts,fetch.ts}`,
  `packages/server/src/handlers/{experimental/browser-tunnel.ts,rpc.ts}`,
  `packages/core/src/experimental/browser-tunnel.ts` (gateway),
  `packages/core/src/plugin/internal.ts` (builtin registration),
  `packages/plugin-browser/src/{index,rpc,connection,stream-wire,stream-mux,tunnel,tunnel-host,egress-policy}.ts`.
- Rust: `src/tunnel_ws.rs`, `src/routes_misc.rs` (`browser_tunnel` `:11144`,
  route `:13575`, `list_plugins` `:58`, `rpc_call` `:9300-9312` — line numbers
  as of this assessment; parallel r23 work was landing concurrently),
  `src/main.rs:1933-1942` (r19 ticket exemption), `src/events.rs`,
  `tests/official_experimental.rs:1053-1072`.
- Prior rounds: `docs/r19-notrun.md:92`, `docs/r18-createroutes.md:93,270`,
  `docs/r21-provider.md` (fake `SdkPlugins` in `rustShimRoutes`).

## 0. One-screen answer

- **Baseline (process-shim substrate, §4): 0 pass / 2 fail.** Both tests burn
  the 10-second `opencode.browser` plugin-list poll, then die awaiting the
  `attached` control event (`browser-tunnel.test.ts:125`, 10s `TimeoutError`),
  truncated by the 20s test timeout. No tunnel assertion is ever reached.
- **Substrate is threefold, and only the first is shimmed today:**
  (1) `ServerProcess.start` process shim (`process.ts:71-96`, gated by
  `RUST_SHIM_PROCESS=1`, A-runner only) — spawns dedicated Rust and returns its
  address directly; there is **no TS router and no layer context** on this path;
  (2) plugin RPC registration for builtin `opencode.browser`
  (`Browser.Definition`, id `experimental.browser`) — Rust `rpc_call` is an
  empty-registry stub answering 400 for every id; (3) WS `StreamWire` mux +
  ticket gateway — Rust `tunnel_ws.rs` is an echo stub behind an unconditional
  101 upgrade.
- **Pure HTTP/WS wire legs Rust already gets right:** dedicated boot + Basic
  auth, `POST /api/session` create, SSE `server.connected` seed, the
  `x-opencode-browser-ticket` password exemption shape (r19,
  `src/main.rs:1935-1939`), and the `/api/info` 401 with tunnel headers
  (probe-confirmed). Everything tunnel-specific is wrong in the permissive
  direction: any/no/empty ticket upgrades 101 (probes, §4.2).
- **Shim recipe exists mechanically but is not evidence (§5):** a fake
  `BrowserTunnelGateway.Service` in the `createRoutes` ctx is dead plumbing
  unless the `process.ts` shim branch is reworked to serve a TS listener, and
  the required intercepts re-host the entire plugin (attach state machine,
  ticket gateway, genuine upstream `StreamMux`/`EgressPolicy`/`BrowserTunnel`)
  in the harness. Rust would serve only session/auth/SSE-seed legs. Per
  `docs/r18-createroutes.md:84-86` that is the vacuous case.
- **Recommendation: keep NOT-RUN** (r19 effort L, `docs/r19-notrun.md:92`).
  Do not add to `upstream-a.sh`/`upstream-b.sh`/`upstream-c.sh`. The honest
  path is the Rust implementation recipe in §6, after which placement is
  `upstream-a.sh` (the only runner with `RUST_SHIM_PROCESS=1`).

## 1. What the test actually does

Two `it.live` bodies sharing one boot helper (`:69-103`): real
`ServerProcess.start` on port 0, password `secret`, tmpdir, in-memory DB,
config content `{"experimental":{"browser_stream_tunnel":enabled}}`, then —
before any assertion — a poll of `client.plugin.list({location})` every 50ms
for up to 10s until some entry has `id === "opencode.browser"` (`:95-100`),
a session create (`:101`), and `client.rpc(Browser.Definition)` (`:102`;
Definition in `plugin-browser/src/rpc.ts:750-781`, id `experimental.browser`,
methods `attach/state/command/result/tunnel.ticket/tunnel.grant/tunnel.open/
tunnel.read/tunnel.write/tunnel.close`, event `control`).

`attachBrowser` (`:105-127`) subscribes to SSE events, awaits
`server.connected` (5s), forks the long-lived `attach` RPC, and awaits a
`rpc.experimental.browser.control` event `{type:"attached", connectionID}`
(10s) returning its `capabilities`. Test 1 (`:129-220`, tunnel enabled):

1. `capabilities` contains `BrowserTunnelHost.STREAM_CAPABILITY`
   (`"tunnel.ws.v1"`, `tunnel-host.ts:8`) — `:137`.
2. `tunnel.ticket` RPC returns `{ticket, expiresIn, protocol:1,
   path:"/api/experimental/browser/tunnel"}` (`rpc.ts:724-729`) — `:139-142`.
3. Raw `node:net` upgradeStatus matrix (`:26-52,150-166`), each expecting
   **403**: wrong `location[directory]`, ticket also in `?ticket=` query,
   empty ticket header (with valid Basic), wrong connection header, wrong
   session header, `Origin: https://untrusted.example`. Plus
   `GET /api/info` with tunnel headers and no auth → **401** (`:164-166`).
4. Real WS upgrade with the same ticket/headers succeeds (`:169-177`); a
   second upgrade with the now-consumed ticket → 403 (`:178`).
5. `StreamWire` exchange over the socket (`:180-199`): client sends
   `OPEN{streamID:1, host:"127.0.0.1", port:<echo>, initialWindow:4096}`,
   expects `OPENED{streamID:1}`; sends `DATA{streamID:1, data:[120]}`,
   expects the identical DATA frame back (test-side `Bun.listen` echo,
   `:54-67`). Frame codec: `plugin-browser/src/stream-wire.ts` (10-byte
   header, types OPEN=1…GOAWAY=9, `:37-47,115-277`).
6. Legacy `tunnel.open` RPC to the server's own port → flip error matching
   `{type:"unavailable", message: stringContaining("blocked")}` (`:201-209`).
7. Issue a second (unused) ticket, then `attachBrowser(env,"replacement")`:
   the first socket must close with code
   `BrowserTunnelHost.CLOSE_ATTACHMENT_REPLACED` (4002, `tunnel-host.ts:11`)
   (`:211-215`), and the unused ticket must now 403 (`:216`).

Test 2 (`:222-250`, `browser_stream_tunnel:false`): attachment capabilities
must **not** contain the stream capability (`:230`); `tunnel.ticket` and
`tunnel.grant` flip to `{type:"unavailable"}` (`:234-239`); legacy relay
works: `tunnel.open`→echo, `tunnel.write` base64 `"eA=="`, `tunnel.read`
yields `"x"`, `tunnel.close` (`:241-246`).

Upstream wiring that makes this pass: real boot builds `createRoutes`
(`process.ts:212-221`), retrieves `BrowserTunnelGateway.Service` from the
context and registers the bound port reserved (`process.ts:232-236`); the
builtin plugin list injects the gateway as `BrowserTunnelHost.Reference`
sized by `flags.enabled("browser_stream_tunnel")`
(`core/src/plugin/internal.ts:298-311`, `BrowserPlugin` in the post list
`:270`); the upgrade handler validates origin/ticket/bindings then hands the
socket to the attachment's `StreamMux` server mux
(`handlers/experimental/browser-tunnel.ts:152-217`,
`plugin-browser/src/connection.ts:373-401`).

## 2. Boot substrate — which door the test enters

`browser-tunnel.test.ts` never calls `createRoutes`. It calls
`ServerProcess.start` (`:21,72`), which has two doors
(`packages/server/src/process.ts:59-113`):

| Door | Gate | Behaviour |
|---|---|---|
| Process shim | `RUST_SHIM_PROCESS=1`, loopback, port 0/undefined, `:memory:`/absent/absolute DB, no transform/remoteURLs, a Scope present (`:71-78`) | `spawnDedicatedRust(...)` directly (`:82-94`); returns `{address, shutdown, …}` for the **Rust** port (`:97-112`). No listener, no router, no layer context is ever built. |
| Real boot | otherwise | `startUpstream` (`:145-269`): serves the `dispatch` auth wrapper (`:302-341`, incl. `hasBrowserTunnelUpgrade` bypass `:332`), builds `createRoutes` under `startRealServerBoot` (`:130-143,211-221`, which sets `globalThis.__rustShimRealServerBoot` so `createRoutes` returns the **upstream** graph, `routes.ts:147-150,461-463`), registers the reserved port on the real `BrowserTunnelGateway.Service` (`:232-236`). |

Runner consequence: `scripts/upstream-a.sh:56` defaults
`RUST_SHIM_PROCESS=1`; `upstream-b.sh:61` and `upstream-c.sh:74` **unset** it
("A-only"). So the only runner that can put Rust under this test as SUT is
upstream-a — and on that path every request (`/api/plugin`, RPC, `/api/event`
SSE, WS upgrade) goes straight to the dedicated Rust process over
`NodeHttpClient`/raw sockets. There is no TS hop at which a `createRoutes`
ctx service could intervene.

Two further substrate facts:

- **Config content is dropped on the process-shim door.** Unlike
  `rustShimRoutes` (which materializes `config.content` into
  `<directory>/opencode.json`, `routes.ts:220-223`), the process branch calls
  only `spawnDedicatedRust(directory, dbPath, channel, password, flags,
  version, registerCwd, mediaBlobFlag(content), false)` (`process.ts:82-94`;
  signature `fetch.ts:265-275` — no content parameter). Neither
  `experimental.browser_stream_tunnel:true` (test 1) nor `:false` (test 2)
  reaches the Rust directory today. The `mediaBlobFlag` helper
  (`process.ts:119-126`) is the existing template for translating one
  `experimental.*` boolean out of the content.
- **The fake `SdkPlugins.Service` in `rustShimRoutes`** (`routes.ts:426-452`,
  landed for `provider.test.ts`, r21) is unreachable here for the same reason:
  this test neither builds `createRoutes` nor registers an SDK plugin. The
  browser plugin is a **builtin** contributed by core's internal list, not an
  SDK registration; its RPC registration happens inside the plugin effect via
  `ctx.rpc.register(Browser.Definition, …)` (`connection.ts:266-446`) against
  a live plugin context (`agent/rpc/session/location/event/permission/
  storage`, `connection.ts:79-81`) plus the gateway-backed
  `BrowserTunnelHost.Reference` (`:82`).

## 3. Rust today, leg by leg

| Leg (test line) | Upstream behaviour | Rust today | Verdict |
|---|---|---|---|
| Boot + Basic auth (`:72-93`) | TS server, password `secret` | Dedicated spawn via `spawnDedicatedRust` (`fetch.ts:265-440`); client auth works (baseline reached `attach`) | ✅ works |
| `client.session.create` (`:101`) | Session in tmpdir location | Rust session routes | ✅ works (baseline passed it) |
| Plugin poll for `opencode.browser` (`:95-100`) | Internal list always includes `BrowserPlugin` (`internal.ts:270,305-319`) | `list_plugins` is `stub_get!(…, json!([]))` (`routes_misc.rs:58`), route `:13428`-area (now `:13459`) | ❌ always `[]` (probe §4.2). The `Effect.repeat`+`upTo(10s)` burns the full window then completes with the last value, so boot *appears* to succeed — timing evidence §4 |
| SSE `server.connected` (`:112,121`) | First frame of `/api/event` | Seeded per connection (`events.rs:822-836`, `main.rs:1487-1488`) | ✅ works (failure was the 10s timeout, not the 5s one) |
| `attach` RPC (`:122-124`) | Registers attachment, snapshots `streamEnabled`+policy, parks until closed/replaced, emits `attached` control with capabilities if enabled (`connection.ts:268-327,183-190`) | `rpc_call` (`routes_misc.rs:9300-9312`): 400 `{"_tag":"RpcError","type":"rpc.unavailable","message":"RPC is unavailable: experimental.browser"}` for **every** id/method (probe §4.2) | ❌ no RPC registry at all |
| Control event `attached` (`:109-117,125`) | `rpc.events.emit("control", …)` → SSE type `rpc.experimental.browser.control` (`core/src/rpc.ts:188-193`) | No publisher exists; bus supports `rpc.*` public types (`events.rs:317-330`) but nothing emits this | ❌ awaited Deferred never fires → 10s `TimeoutError` |
| `tunnel.ticket` (`:139`) | Gateway issues 32-byte base64url, 30s TTL, bound to location/session/connection/generation/protocol (`core/.../browser-tunnel.ts:80-100`); returns `rpc.ts:724-729` shape | Same 400 stub | ❌ |
| `tunnel.grant` / legacy `tunnel.open|read|write|close` (`:202,234-246`) | `BrowserTunnel.make(policy)`; disabled-stream → `unavailable` for ticket/grant; enabled → egress policy incl. reserved-port denial (`connection.ts:357-444`, `egress-policy.ts:157`) | Same 400 stub | ❌ |
| Ticket password exemption | Bypass only for WS upgrade with non-empty (trimmed) ticket header (`protocol/.../browser-tunnel.ts:17-27`, `process.ts:332`) | **Implemented (r19):** exact tunnel path + non-empty `x-opencode-browser-ticket` header skips Basic (`main.rs:1935-1939`); probe: fake ticket, no auth → reaches handler | ✅ shape, ⚠ two divergences: no `isWebSocketUpgrade` check, no trim (`!v.is_empty()` vs upstream `?.trim()` truthiness) |
| Refusal matrix 403×6 (`:152-163`) | Handler: origin (`browser-tunnel.ts:153`), `?ticket=` forbidden (`:163`), empty ticket (`:166-169`), session/connection/protocol binding via atomic gateway consume — mismatch does **not** consume (`core/...:102-122`), location mismatch (`:183`) | `browser_tunnel` (`routes_misc.rs:11144-11146`) is `ws.on_upgrade(browser_tunnel_ws)` with **zero** checks; `tunnel_ws.rs:154-156` accepts any socket | ❌ 101 for no ticket, fake ticket, empty ticket+auth (probes §4.2). Plain GET 400 coincidentally matches upstream's non-WS 400 (`:157-159`) but via axum's extractor, not airmail |
| `/api/info` with tunnel headers → 401 (`:164-166`) | Tunnel headers are not credentials off the tunnel path | `ticket_exempt` is tunnel-path-only (`main.rs:1935`); probe → 401 exact body | ✅ works |
| Single-use + replacement revocation (`:178,211-216`) | Consume-on-success only (`core/...:119-121`); replacement revokes attachment tickets and closes mux 4002 (`connection.ts:157-180`, `stream-mux.ts:687-703`) | No ticket store; echo loop closes with `Close(None)` (`tunnel_ws.rs:147`) | ❌ |
| `StreamWire` OPEN→OPENED, DATA relay (`:181-199`) | Server mux: TCP connect under egress policy, `OPENED{initialWindow}`, DATA both ways with windows/credits, text frame → GOAWAY+1002 (`stream-mux.ts:369-528,530-571,607-649`) | Binary frames echoed verbatim (`tunnel_ws.rs:105-107,136-142`); text frames get JSON stub replies (`:58-92`). An OPEN frame comes back byte-identical — decodes as OPEN, not OPENED | ❌ stub explicitly (module docs `tunnel_ws.rs:17-20`: "no `StreamWire` framing… a peer… will be talking to an echo stub") |

Stale-port note: `tests/official_experimental.rs:1053-1072`
(`browser_tunnel_ignored`) still describes a "`200 false` stub
(`routes_misc.rs:7266`)"; the route has since become the unconditional-101
echo stub, so that ported test's sole assertion (upgrade → 101) now passes
vacuously against the stub — it asserts the one thing Rust does by accident.

## 4. Baseline run — first failure

Binary freshness (no builds run): `target/debug/opencode-rust` mtime
2026-12-13 12:20:09+0400, newer than `src/main.rs`/`src/routes_misc.rs`
(12:18:58) and `src/tunnel_ws.rs` (09:56:18) — fresh enough per brief.

Shared Rust on the assigned port 14393 (temp DB/dir), then the single-file
bun run on the process-shim substrate (the only door where Rust is SUT):

```sh
# shared: OPENCODE_RUST_PORT=14393 OPENCODE_RUST_DB=/tmp/opencode/r23-bt/shared.db
#         OPENCODE_RUST_DIRECTORY=/tmp/opencode/r23-bt/dir target/debug/opencode-rust
cd /tmp/opencode/upstream/packages/server
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14393 \
RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
  nice -n 10 bun run ../core/script/test.ts test/browser-tunnel.test.ts
```

Result: **0 pass / 2 fail, 1 error** (`Ran 2 tests… [40.59s]`). Each test
reports `this test timed out after 20000ms` (20.005s / 20.001s); the leaked
underlying cause is `TimeoutError: Operation timed out after '10s'`.

First-failure anatomy (both tests identical):

1. `bootServer` spawns dedicated Rust; plugin poll (`:95-100`) never sees
   `opencode.browser` (Rust `GET /api/plugin` → `{"data":[],…}`, probe below)
   and burns the full 10s schedule. `Effect.repeat` with an expiring schedule
   completes with the last value instead of failing, so boot proceeds —
   inferred from the fact that neither test died at ~10s.
2. `session.create` succeeds against Rust.
3. `attachBrowser`: `server.connected` arrives (else the 5s timeout at
   `:121` would be the error), `attach` RPC is fired and forks against
   Rust's 400 `rpc.unavailable`; the `attached` control Deferred (`:125`,
   10s) never fires → `TimeoutError '10s'`.
4. Bun's 20s test timeout truncates at ~20s (10s poll + 10s attach wait).

No 403-matrix, ticket, StreamWire, reserved-port, or replacement assertion is
reached in either test.

### 4.2 Direct probes (throwaway Rust, dedicated with `OPENCODE_RUST_PASSWORD=secret` where noted)

| Probe | Observed | Upstream |
|---|---|---|
| `GET /api/plugin` | `200 {"data":[],"location":{…}}` | contains `{id:"opencode.browser",source:{type:"builtin"},features:{rpc:true},state:{status:"active"}}` (schema `schema/src/plugin.ts:51-56,11,27,45`) |
| `POST /api/rpc/experimental.browser/attach` `{"input":{sessionID,connectionID:"first",version:4}}` | `400 {"_tag":"RpcError","type":"rpc.unavailable","message":"RPC is unavailable: experimental.browser"}` | parks; later `{output:"closed"\|"replaced"}` (`handlers/rpc.ts:12-13`, `rpc.ts:755`) |
| WS upgrade, **no** ticket header | `101 Switching Protocols` | 403 (`browser-tunnel.ts:166-169`) |
| WS upgrade, fake ticket, no auth (password set) | `101` (exemption `main.rs:1935-1939` + unconditional handler) | 403 (gateway consume fails, `:191-193`) |
| WS upgrade, empty ticket header, valid Basic | `101` | 403 (`:163-169` plus test `:157-158`) |
| Plain `GET /api/experimental/browser/tunnel` | `400 Connection header did not include 'upgrade'` (axum extractor) | 400 empty (`:157-159`) — same status, wrong layer |
| `GET /api/info` + tunnel headers, no auth (password set) | `401 {"_tag":"UnauthorizedError","message":"Authentication required"}` | 401 (`:164-166`) ✅ |

Both probe servers terminated afterwards; ports 14393/14394 verified free.

## 5. Shim recipe — feasible mechanically, rejected as evidence

### 5.1 Why "fake tunnel gateway in `createRoutes` ctx" alone does nothing

Three independent reasons, mirroring the r21-provider capture audit:

1. **The test never builds `createRoutes`.** Its only boot is
   `ServerProcess.start<never,never>(…)` (`browser-tunnel.test.ts:72`). On the
   real door, `createRoutes` *is* built internally (`process.ts:212-221`) —
   but `startRealServerBoot` sets `__rustShimRealServerBoot`, which disables
   the shim router and returns the full upstream graph (`routes.ts:147-150,
   461-463`): the ctx then contains the **real** gateway
   (`BrowserTunnelGateway.node`, `routes.ts:111`), the real handler, and the
   real builtin plugin. A test would pass against TS, proving nothing about
   Rust (the vacuous pattern upstream-b/c already tolerate for some files —
   not acceptable as this file's evidence).
2. **On the shim door no ctx exists.** The eligible branch
   (`process.ts:71-112`) returns the Rust address; `Layer.build(createRoutes)`
   is never called, `rustShimRoutes`' context (`routes.ts:448-452`:
   `HttpRouter` + `CodeModeApi` + `LocationServiceMap` + fake `SdkPlugins`)
   is never constructed, and no `BrowserTunnelGateway.Service` is read by
   anyone (`process.ts:233` is on the real door only).
3. **Even with a ctx, the gateway service is plumbing, not an intercept.**
   Upstream, the gateway's consumers are the upgrade handler
   (`handlers/experimental/browser-tunnel.ts:126,184-193`) and the plugin via
   `hostForLocation` (`internal.ts:298-304`, `core/.../browser-tunnel.ts:
   135-155`). The shim router registers neither handler; adding
   `Context.add(BrowserTunnelGateway.Service, fake)` to `rustShimRoutes`
   changes nothing until forward-path code consults it.

### 5.2 Exact intercepts a TS-shim implementation would require

For completeness — this is the recipe a follow-up round would have to land
(all in the upstream worktree harness: `packages/server/src/process.ts`,
`src/routes.ts`, `src/fetch.ts`; **none applied this round**):

0. **`process.ts` process-shim branch (`:79-112`) — serve a listener.**
   Instead of returning the dedicated Rust address: materialize
   `config.content` (`fetch.ts:materializeContentIntoDirectory`, pattern
   `routes.ts:220-223`), spawn dedicated Rust, `Layer.buildWithScope(
   rustShimRoutes(options))` in a forked scope, take `HttpRouter` from the
   context, and serve it with Node HTTP services on an ephemeral loopback
   port (helpers `listen`/`bind` at `process.ts:271-294`; the real door's
   serve stack `:178-191` is the template). Return *that* address. Without
   this step there is no TS hop at all.
1. **`routes.ts` `rustShimRoutes` ctx (`:448-452`) — add gateway.**
   `Context.add(BrowserTunnelGateway.Service, fakeGateway)` where
   `fakeGateway = await BrowserTunnelGateway.make()` — the genuine core
   implementation (`core/src/experimental/browser-tunnel.ts:53-162`:
   issue/consume/revoke/reservedPorts/pinStore/`hostForLocation`). Then
   `addReservedLocalPort(dedicatedRustPort)` and, after listen,
   `addReservedLocalPort(tsListenerPort)` (analog `process.ts:232-236`).
   Intercept code below calls `gateway.issueTicket/consumeTicket/
   revokeAttachment/reservedLocalPorts` directly; the ctx entry is only the
   registry handle.
2. **`fetch.ts` `rustForwardTo` caller (`routes.ts:297-344` `forward`) —
   plugin list.** Intercept `GET /api/plugin`: forward, parse, append
   `{id:"opencode.browser", source:{type:"builtin"}, features:{rpc:true},
   state:{status:"active"}}` to `data[]`, preserve the located wrapper
   (pattern: provider pending filter `routes.ts:305-323`).
3. **`fetch.ts`/`routes.ts` — Browser RPC intercepts.**
   `POST /api/rpc/experimental.browser/{method}` with payload `{input}`
   (`handlers/rpc.ts:8-13`; success `{output}` or `{}`; errors 400
   `{_tag:"RpcError",type:"<tag>",message}` with `data` omitted when unset,
   `handlers/rpc.ts:14-22`, `protocol/src/errors.ts:21-29`). Implement a fake
   attachment registry mirroring `connection.ts` semantics the test observes:
   - `attach`: verify session via forwarded `GET /api/session/{id}` +
     location match (`connection.ts:270-274`); snapshot `streamEnabled` from
     the materialized config's `experimental.browser_stream_tunnel`
     (true test 1 / false test 2); supersede any live attachment for the
     session (revoke its tickets via gateway, close its mux with 4002
     `"replaced"` — `connection.ts:157-180`); emit the control event (§5.2.4);
     **park** the HTTP response until close/replacement/abort — on client
     abort, if a WS mux is attached keep the attachment alive, else detach
     (`connection.ts:313-325`). Respond `{output:"closed"|"replaced"}`.
   - `tunnel.ticket`: if `!streamEnabled` → `400 {type:"unavailable",
     message:"Browser stream tunnel is disabled."}` (`connection.ts:363-365`);
     else `gateway.issueTicket({location, sessionID, connectionID,
     generation:attempt, protocol:1, onUpgrade})` →
     `{ticket, expiresIn, protocol:1, path:"/api/experimental/browser/tunnel"}`
     (`rpc.ts:724-729`).
   - `tunnel.grant`: disabled → unavailable (`connection.ts:415-417`);
     enabled → genuine `EgressPolicy.makePolicy({reservedLocalPorts:
     gateway.reservedLocalPorts, pinStore}).grant(host,port,ports)`.
   - Legacy `tunnel.open/read/write/close`: genuine
     `BrowserTunnel.make(policy)` (`plugin-browser/src/tunnel.ts:15-197`) —
     policy `undefined` when disabled (plain `net.createConnection`, test 2
     relay), egress-checked when enabled (reserved-port denial message
     `"Target blocked by egress policy: protected local port."`,
     `egress-policy.ts:157`, contains `"blocked"` as test `:209` requires).
   - `state/command/result`: unused by this test; stub `unavailable`.
4. **`fetch.ts` — SSE tee for `/api/event`.** Intercept
   `GET /api/event` in `forward`: pass Rust's stream through untouched
   (genuine `server.connected` seed, `events.rs:830-836`) and enqueue
   synthesized frames per registered SSE subscriber:
   `data: {"id":…,"created":…,"type":"rpc.experimental.browser.control",
   "data":{"type":"attached","connectionID":<id>,"version":4,
   "capabilities":["tunnel.ws.v1"]}}` — capabilities present iff
   `streamEnabled` (`connection.ts:183-190`; envelope shape
   `events.rs:815-819`). No precedent for SSE-body rewriting exists in
   `fetch.ts` today (intercepts there are whole-response, e.g.
   `handleArtifactRequest` `:907`); this needs a `TransformStream` tee on
   `response.body`.
5. **`routes.ts` `rustShimRouter.asHttpEffect` (`:187-204`) — WS upgrade
   intercept, before `toWeb`/forward.** `fetch()` cannot upgrade, so the
   tunnel path must be handled natively: detect
   `GET /api/experimental/browser/tunnel` + upgrade headers, recover the raw
   `IncomingMessage` (`NodeHttpServerRequest.toIncomingMessage`, pattern
   `handlers/experimental/browser-tunnel.ts:156`), replicate the handler
   checks in order — origin (`:153`), non-WS → 400 (`:157-159`), `?ticket=`
   → 403 (`:163`), empty ticket → 403 (`:166-169`), header/query
   session+connection+protocol==1 (`:171-181`, `:179`), then
   `gateway.consumeTicket({ticket, location:canonical(location[directory]),
   sessionID, connectionID, protocol})` → none ⇒ bare 403 (`:184-193`;
   mismatch must not consume — genuine gateway semantics
   `core/...:111-121`). On success `WebSocketServer.handleUpgrade`
   (`:93-117`, `maxPayload: MAX_WS_FRAME_BYTES`, pause-until-listener) →
   `binding.onUpgrade(adaptWebSocket(ws))` (`:34-91,209`), where the fake
   attachment's `onUpgrade` creates the **genuine**
   `StreamMux.createServerMux(socket,{policy})`
   (`plugin-browser/src/stream-mux.ts:274-705`) — OPEN→OPENED+TCP connect to
   the test echo server, DATA relay, GOAWAY/close on replacement (4002).
6. **Auth-injection carve-out.** `forwardAuthorized` (`routes.ts:339-344`)
   injects Basic on every forwarded request. The OpenCode client already
   carries `authHeader` (`:88-92`), and test 1's `/api/info` leg (`:164`)
   must reach Rust **unauthenticated** to earn its 401. So this file needs
   no injection, or injection only when no `authorization` header is present
   *and* path ∉ {tunnel, `/api/info`}. (WS refusal legs are TS-handled in
   step 5 and never forward.)

### 5.3 Evidence quality — why this recipe is not recommended

With §5.2 landed, the green would prove Rust only for: process spawn/boot,
session create/get, SSE `server.connected` seed, and the `/api/info` 401.
Every asserted tunnel behaviour — plugin listing, attach lifecycle, ticket
issue/consume/revoke, refusal matrix, `StreamWire` OPEN/DATA relay, reserved
-port block, legacy relay, 4002 replacement — would be served by TS harness
code, mostly genuine upstream `plugin-browser`/core modules transplanted into
the shim. That is precisely the "shim implements the asserted behaviour
itself" case `docs/r18-createroutes.md:84-86` calls vacuous, and far larger
than the accepted C-partial precedents (`artifact` provider layering,
`session-shell` manufactured 503s, `voice` catalog intercept —
`scripts/official-full.sh:63,117,128`), which intercept a catalog/edge leg
while Rust serves the HTTP body. Here Rust's own
`browser_tunnel`/`tunnel_ws` handler would not even be reached on the success
path (step 5 terminates WS in TS), and the r19 ticket exemption would be
dead code for this file. Effort is also the largest of any NOT-RUN file
(r19: L). **Verdict: do not land as evidence.** If a future parent insists
on running it anyway, mark C-partial shim-manufactured, gate on
`RUST_SHIM_PROCESS=1`, and place it in upstream-a only.

## 6. Honest recipe — implement in Rust, then run via upstream-a

Ordered Rust work (no TS intercepts except step 0), mirroring
`connection.ts`/`stream-mux.ts`/`egress-policy.ts` semantics only where the
test observes them:

0. **`process.ts` shim branch (harness, 2 lines):** materialize
   `config.content` into the dedicated directory before
   `spawnDedicatedRust` (template `mediaBlobFlag` `process.ts:119-126` +
   `routes.ts:220-223`). Without this, `browser_stream_tunnel` true/false
   never reaches Rust (flag is already normalized in
   `src/config.rs:435,2039` but consumed nowhere).
1. **Plugin list:** `list_plugins` (`routes_misc.rs:58`) appends
   `{id:"opencode.browser",source:{type:"builtin"},features:{rpc:true},
   state:{status:"active"}}`. Risk: other official tests asserting an empty
   list — gate/record carefully; upstream lists it unconditionally as builtin
   (`internal.ts:270`). Accept-copy: test only reads `id` (`:97`).
2. **RPC registry:** special-case `rpc_call` (`routes_misc.rs:9300`) for
   `rpcID=="experimental.browser"`: payload `{input}`; success `{output}`;
   errors `400 {"_tag":"RpcError","type":"unavailable","message":…}` (note:
   method-error tag is `"unavailable"`, not the current `"rpc.unavailable"` —
   `handlers/rpc.ts:18`, `rpc.ts:732`). Attachment registry in `AppState`:
   `{sessionID, connectionID, generation, streamEnabled (snapshotted from
   config at attach, `connection.ts:277-292`), policy, tunnels map,
   mux handle}`. `attach` parks the axum future on a oneshot/watch;
   client disconnect (dropped future) detaches **unless** a WS mux is
   attached (`connection.ts:317-325`); replacement resolves the old attach
   `"replaced"`.
3. **Control events:** publish through the existing bus
   (`events.rs:815-819` envelope; `rpc.*` already public `:317-330`):
   `{type:"rpc.experimental.browser.control", data:{type:"attached",
   connectionID, version:4, capabilities:["tunnel.ws.v1"] iff enabled}}`
   (omit `capabilities` when disabled — test 2 asserts absence `:230`).
   Session-location validation at attach (`connection.ts:270-274`).
4. **Ticket gateway in `AppState`:** store
   `ticket → {location{directory}, sessionID, connectionID, generation,
   protocol, expiresAt(30s)}` + by-attachment index; issue 32-byte random
   base64url; consume = full-match-or-keep, delete-on-success
   (`core/.../browser-tunnel.ts:80-133`). `tunnel.ticket` returns
   `{ticket,expiresIn,protocol:1,path}` or `unavailable` when disabled.
   `revokeAttachment` on close/replace drops outstanding tickets.
5. **Upgrade handler (replace the stub):** `browser_tunnel`
   (`routes_misc.rs:11144`) must run checks **before** `on_upgrade` and
   return bare statuses (the raw-socket legs read only the status line,
   `:46`): non-WS → 400; `?ticket=` present → 403; ticket header
   trimmed-empty → 403; origin not allowed → 403; session/connection/
   protocol headers (query fallbacks `sessionID/connectionID/protocol`)
   invalid or ≠1 → 403; gateway consume (incl. `location[directory]`
   mismatch) → 403 without consuming. Only then upgrade 101. Tighten the
   r19 exemption to match `hasBrowserTunnelUpgrade` (GET + WS upgrade +
   trimmed non-empty, `protocol/...:22-26`) so the empty-ticket+auth leg
   still reaches the handler and 403s there.
6. **StreamMux in `tunnel_ws.rs`:** decode 10-byte-header frames
   (`stream-wire.ts:189-277`): OPEN → tokio TCP connect under egress policy
   (resolve-once, addr-class deny, reserved ports incl. **own listen port**
   registered at boot — analog `process.ts:232-236`); reply
   `OPENED{initialWindow:1536KiB}`; DATA→target write with credit
   `WINDOW_UPDATE` batching; target data→DATA frames (≤ send window,
   16KiB chunks); FIN half-close both ways; RESET cleanup; PING→PONG token;
   text frame → GOAWAY(PROTOCOL_ERROR)+close 1002 (`stream-mux.ts:610-620`);
   GOAWAY on mux close. Replacement: send GOAWAY best-effort then close
   **4002 `"replaced"`** (`stream-mux.ts:687-703`).
7. **Legacy tunnels:** per-attachment `TcpStream` map for
   `tunnel.open/read/write/close` (base64 data, ≤64KiB reads —
   `rpc.ts:70,721-723`, `tunnel.ts:114-153`); policy-checked when stream
   enabled (reserved own-port →
   `unavailable`/`"Target blocked by egress policy: protected local port."`
   `egress-policy.ts:157`), plain connect when disabled (`tunnel.ts:36-78`).
   `tunnel.grant`: disabled → unavailable; enabled → policy grant check.
8. **Runner:** add `browser-tunnel` to `scripts/upstream-a.sh` FILES
   (process-shim substrate; b/c unset the gate). Expected: 2/0 against
   genuine Rust. Also fix the stale comment in
   `tests/official_experimental.rs:1053-1063` and extend that ported test
   beyond the vacuous 101 (refusal matrix needs a ticketed attachment, so it
   belongs with the RPC work, not standalone).

Out of scope for this file (upstream `connection.ts` behaviours the test
never observes): permission sync/`grant:` storage reconcile (`:47-77,
222-248`), session-deleted/moved hooks (`:447-490`), tool `command/result`
round-trips, heartbeat/global-limits beyond defaults.

## 7. Recommendation

**Keep `browser-tunnel.test.ts` NOT-RUN; edit no runner this round.**
Current ledger already says so (`scripts/official-full.sh:66`,
`docs/r19-notrun.md:92` — "No", effort L; `docs/r18-createroutes.md:93`).
The substrate blocker is not `ServerProcess` boot (that shim door works and
is A-only) and not the WS transport (Rust upgrades fine); it is the absent
in-process plugin host: builtin `opencode.browser` registration,
`Browser.Definition` RPC, attachment/ticket gateway, and `StreamWire` mux —
none of which the `createRoutes`-ctx fake-gateway idea can reach without
re-hosting the SUT in TS (§5). Revisit only via §6.

## 8. Verification record

- Baseline (§4): **0 pass / 2 fail / 1 error**, both tests 20s timeouts over
  a 10s `TimeoutError`; durations 20.005s/20.001s, total 40.59s. First
  failure = `attached` control event never arrives after the plugin-list
  poll silently expires; session create and `server.connected` legs passed
  en route.
- Probes (§4.2): plugin `[]`; attach RPC 400 `rpc.unavailable`; upgrades
  101 without ticket / with fake ticket (no auth, password set) / with empty
  ticket +auth; plain GET 400; `/api/info`+tunnel-headers 401.
- Cleanup: both throwaway Rust servers killed (`fuser -k 14393/tcp
  14394/tcp`); ports 14393/14394 verified free. Scratch only under
  `/tmp/opencode/r23-bt/`.
- No cargo builds (binary pre-existing and fresh, §4). No edits to
  `src/**`, `tests/**`, `scripts/**`, or the upstream worktree by this
  round (its `fetch.ts`/`process.ts`/`routes.ts` modifications are the
  pre-existing r19 harness patch). Only new file: this doc. Parallel r23
  subagents' untracked/modified files in the tree were left untouched.

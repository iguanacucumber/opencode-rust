# R23-5 — `client-mcp.test.ts`: recording MCP-over-WS host, inverted Rust stub, no WS leg through `createRoutes`

Round 23, subagent 5. **Docs only: this file is the only file owned or
changed.** No shim edits (a parallel agent owns upstream `routes.ts` /
`fetch.ts`), no Rust edits, no cargo build. Line numbers are as read this
round from the upstream checkout at `/tmp/opencode/upstream` (dirty: shim
`routes.ts`/`fetch.ts`/`process.ts` are modified by the parallel owner —
re-grep anchors before implementing) and from this repo's `src/` (also
dirty mid-round by parallel agents; `routes_misc.rs` shifted underfoot —
function names are the stable anchors).

## 0. Verdict

**Keep `client-mcp` NOT-RUN. XL, and not unlockable by the current
`createRoutes` shim shape.** (`docs/r18-createroutes.md:204` already ranked
it #6/XL: "Needs a 101/WS upgrade proxy, not an `asHttpEffect` bridge;
plus `LocationServiceMap`/`LocationLifecycle` fakes." This round confirms
that from the live shim and adds a Rust-side blocker r18 did not price.)

Three independent blockers, in the order the test hits them:

1. **Missing context services (first failure, measured).** The shim
   `createRoutes` Layer provides only `HttpRouter`, `CodeModeApi`,
   `LocationServiceMap`, `SdkPlugins` (`routes.ts:448-452`). The test
   reads `Mcp.Service`, `Tool.Service`, `McpTool.Service` out of the
   built context (`client-mcp.test.ts:116-119,128,139,252`) and
   `LocationLifecycle` out of `LocationServiceMap`
   (`:186-205`). None exists in the shim context → `Service not found:
   @opencode/MCP` at `:130` after 89ms (§5).
2. **No WS leg through the shim router.** `rustShimRouter.asHttpEffect`
   converts the request to a web `Request` and `fetch()`-forwards it to
   Rust (`routes.ts:187-204` → `rustForwardTo`, `fetch.ts:481-500`).
   `fetch` cannot perform/return a WebSocket upgrade, and
   `HttpServerResponse.fromWeb` has no socket to hand back. Every test
   WS dial dies abnormally (close `1006`, never opens) before any Rust
   client-MCP code runs (§4.2, §5).
3. **Rust WS handler is direction-inverted.** Upstream the server is the
   MCP *client* and initiates `initialize`/`tools/list`/`tools/call`
   over the socket to the fake host. Rust `client_mcp_ws_handler`
   (`src/pty_ws.rs`, `client_mcp_ws_handler` / `mcp_rpc_reply_state`)
   acts as the MCP *server*: it answers a client-sent `initialize` as
   `opencode-rust`, `tools/list` → `{"tools":[]}`, `tools/call` →
   `-32601`. Even with a perfect WS bridge, no tools would ever
   register. The bridge is necessary but not sufficient (§3.2).

What *does* already work in Rust: ticket mint (preflight header → 403,
with header → 200 `data.ticket`), ticket single-use/binding, name
validation → 400, reload → 204 + close-all `1012`. All verified by direct
probe (§5.2). What is missing in Rust besides the MCP-client direction:
Basic-credential attach fallback (ticket-only today, §3.1).

## 1. How the test hosts the fake MCP server

Upstream `packages/server/test/client-mcp.test.ts` (349 lines, 6
`it.live` cases). It never dials a real MCP server process; the fake
host is JS in the test process, on the other end of a WebSocket the
*server under test* initiates JSON-RPC over.

### 1.1 `serve()` — in-process server from the built Layer (:28-64)

- `Layer.build(createRoutes({password:"secret", database:{path:":memory:"},
  models:{fetch:false}, config:{directory, project:false, content:"{}"},
  fs:{filewatcher:false}}).pipe(Layer.provideMerge(NodeHttpServer.layerHttpServices)))`
  (`:30-39`). No `LayerNode.Replacements` overrides — the only test-side
  surface is the built `context`.
- The test owns the listener: `NodeHttpServer.make(() => server, {port:0})`
  + `http.serve(Context.get(context, HttpRouter).asHttpEffect())`
  (`:40-45`). **This ownership is load-bearing:** the shim cannot
  substitute its own raw-TCP proxy upstream of this server (contrast
  `test/fixture/server.ts:startServer`, §6).
- `inLocation(effect)` (`:61-62`) provides the per-location Layer from
  `LocationServiceMap.Service.get(canonical(ref))` (`:47-49`) plus the
  built context, and test code then runs `Mcp.Service.use(mcp => mcp.tools())`,
  `mcp.callTool({server, name, sessionID})`, `McpTool.Service.flush`,
  `Tool.Service.list()` inside it (`:112-119,128-144,252`). These are
  **direct Effect service calls, not HTTP** — no Rust HTTP route can
  answer them; only a service present in the shim context can.
- WS URL builder `server.url(query)` (`:54-60`):
  `ws://127.0.0.1:<port>/api/experimental/client-mcp?location[directory]=<dir>&name=<name>[&ticket=...]`.

### 1.2 `connectClient` — recording fake host (:66-106)

Raw Bun `WebSocket(url, {headers})` with a message switch that is the
exact mirror of what the server sends:

| Inbound (server→host) | Fake-host reply |
|---|---|
| `initialize` | result echoing `params.protocolVersion`, `capabilities:{tools:{}}`, `serverInfo:{name:"test-client",version:"1.0.0"}` (`:79-84`) |
| `notifications/initialized` | sets `state.initialized=true`, no reply (`:85-88`) |
| `tools/list` | `[{name:"open_terminal", description:"Open a terminal", inputSchema:{type:"object"}}]` (`:89-92`) |
| `tools/call` | records `params._meta["ai.opencode/sessionID"]` into `sessions[]`, replies `{content:[{type:"text",text:"opened"}]}` (`:93-96`) |
| other method with `id` | `{}` result (`:97`) |

Close events record `state.closed`/`state.code` (`:99-102`). The
`notifications/initialized` notification is the test's "attached"
marker (also in test 2's `RecordingWebSocket`, `:168`).

### 1.3 The six cases

| # | Case (`it.live`, 20s timeout each) | Fake host | Assertions that matter |
|---|---|---|---|
| 1 | attaches for socket lifetime (`:122-155`) | `connectClient` | `Mcp.tools()` → `[["tui","open_terminal"]]`; after `McpTool.flush`, `Tool.list()` ids include `tui_open_terminal`; `callTool({server:"tui",name:"open_terminal",sessionID:"ses_client_mcp"})` returns `opened` **and** host saw `_meta["ai.opencode/sessionID"]==="ses_client_mcp"`; on socket close both listings empty again |
| 2 | reload closes `1012`, reattaches (`:157-212`) | real `connectClientMcp` from `packages/client/src/mcp.ts:64` with `RecordingWebSocket` | events `["attached","close 1012","attached"]`; `POST /api/location/reload` → 204; old `LocationLifecycle` closed+not retained, fresh lifecycle object retained; `locations.has(ref)` true while attached |
| 3 | single-use ticket (`:214-267`) | `connectClient` ×6 | mint without `x-opencode-ticket: 1` → 403 even with Basic; unauth WS never opens; ticket minted for `web` presented as `other` → closed; ticket presented with other `location[directory]` over HTTP → 403; fresh ticket → opens + registers; reused ticket → closed |
| 4 | rejects invalid name (`:269-284`) | raw `fetch` + `connectClient` | `name="bad name!"` HTTP GET → 400; `name="bad.name"` WS → closed, never open (pattern `^[a-zA-Z0-9_-]+$`, `protocol/src/groups/mcp.ts:19`) |
| 5 | `1011` when client rejects initialize (`:286-314`) | raw socket replying JSON-RPC error `-32603 "not today"` to server's `initialize` | server closes socket with code **1011** |
| 6 | shutdown while attached (`:316-348`) | `connectClient` against `ServerProcess.start` (`:323`) | host `initialized`; `Scope.close` finishes within 5s (`Some`); client socket then closes |

`until()` (`:108-113`) polls every 10ms ×500 (≈5s) and dies `pending`.

## 2. Upstream server side: server-initiated JSON-RPC

`packages/server/src/handlers/mcp.ts`, `mcp.client` (`handleRaw`,
`:137-206`):

1. Origin check → empty 403 (`:140-141`).
2. If `?ticket=`: `tickets.consume({ticket, mcpClient:name, directory,
   workspaceID})` bound to name+directory+workspace; fail → 403
   (`:145-154`). If *no* ticket and auth required and not
   `authorizedRequest` (Basic) → 401 (`:155-156`). I.e. **Basic alone
   is a valid attach credential upstream.**
3. `ctx.request.upgrade` → Effect socket; `holdLocation(outbox)` keeps
   the location retained while attached (`:161-163`).
4. `McpSocketClient.make({send: text => Queue.offerUnsafe(outbox, text),
   close: ...})` (`:165-172`) —
   `packages/core/src/mcp/socket-client.ts:20-32`: "The app runs the
   MCP server and opencode runs the MCP client, so only the connection
   direction is inverted." `mcp.attach(name, transport)` forked scoped
   (`:175-191`); attach failure before `attached=true` queues
   `Socket.CloseEvent(1011, "attach failed")` (`:181-190`) — this is
   test 5's `1011`.
5. `runPtySocket({socket, outbox, onMessage: msg => transport.deliver(...)})`
   (`:192-202`): one JSON-RPC message per text frame (binary decoded
   UTF-8); detach on socket end.

`Mcp.attach` (`packages/core/src/mcp/index.ts:1170ff`) connects an MCP
client over that transport, lists tools, registers them in the tool
registry as `<name>_<tool>`, and refcounts the attach for the socket
lifetime (detach on release, `:1226-1227`). `callTool` forwards
`tools/call` with `params._meta["ai.opencode/sessionID"]`
(client-side mirror: `packages/client/src/mcp.ts:54,133-148`).

Ticket mint (`handlers/mcp.ts:118-135`): requires
`x-opencode-ticket: <PTY_CONNECT_TOKEN_HEADER_VALUE>` (forces CORS
preflight) + allowed origin, else `ForbiddenError`; issues a
`PtyTicket.ConnectToken` bound to `(name, directory, workspaceID)`.
Route/schema: `packages/protocol/src/groups/mcp.ts:166-210`
(`POST …/client-mcp/token`, `GET …/client-mcp` with `x-websocket: true`).

## 3. Rust today, leg by leg

Routes (`src/routes_misc.rs`, `router()`): `POST
/api/experimental/client-mcp/token` → `client_mcp_token`; `GET
/api/experimental/client-mcp` → `client_mcp_attach`.

### 3.1 HTTP legs — mostly real, one auth gap

| Leg | Rust | Upstream | Verdict |
|---|---|---|---|
| Mint without `x-opencode-ticket: 1` | 403 `ForbiddenError` (`client_mcp_token`: header+origin gate) | 403 (`handlers/mcp.ts:122-126`) | ✓ probe-confirmed |
| Mint with header (+Basic via outer auth middleware) | 200 `located(dir,{ticket,expires_in:300})` → `{location:{directory},data:{ticket,…}}`; test reads `data.ticket` only | 200 `Location.response(PtyTicket.ConnectToken)` | ✓ probe-confirmed |
| Ticket binding | `TicketStore::mint("<name>@<location[directory]>")` (`src/pty_ws.rs` `TicketStore`); `consume` single-use, wrong-binding rejected **not** burned, expired removed | bound `(name,directory,workspaceID)` | ✓ name+dir; workspaceID not modelled (no test leg reaches it: different-workspace ≠ different-directory here) |
| Attach auth, ticket present | `client_mcp_attach`: name pattern first → ticket `consume` → else 403 (`routes_misc.rs:client_mcp_attach`) | ticket consume → 403 | ✓ probe: fresh opens, reused refused |
| Attach auth, **Basic only, no ticket** | **403 always** — handler checks ticket only, no credential fallback | valid credential attaches (`handlers/mcp.ts:155-156`) | ✗ **gap.** Tests 1,2,5,6 all attach with Basic+no ticket. Outer middleware (`src/main.rs:1924ff` `ticket_exempt_route`) exempts the route from Basic only when a `ticket=` query is present; with Basic and no ticket the request passes middleware, then the handler 403s |
| Attach auth, no credentials | middleware 401 (password set, no ticket exemption) → socket never opens | 401 | ✓ (test 3 `:235-237`) |
| Invalid `name` | pattern `^[A-Za-z0-9_-]+$` checked before ticket → `payload_error` 400 (`InvalidRequestError`) | schema decode 400 | ✓ HTTP leg; WS leg indistinguishable from bridge failure today |
| Other-directory ticket (HTTP fetch) | bound_loc mismatch → consume false → 403 | 403 | ✓ passed in baseline up to `:252` (§5) |
| `POST /api/location/reload` | 204 + `close_all_client_mcp(1012)` + `close_all_pty_sockets(1012)` (`src/main.rs:251-255` `location_reload`) | 204 + old location invalidated, sockets close 1012 | ✓ status+code; lifecycle-object semantics are shim-side (§4.1) |

### 3.2 WS leg — inverted stub (`src/pty_ws.rs`)

`client_mcp_ws_handler` registers the socket in a process-global
registry (`CLIENT_MCP_SOCKETS`, `register_client_mcp_socket`;
`close_all_client_mcp(code)` signals per-socket channels; `1011` =
`CLIENT_MCP_CLOSE_ATTACH_FAILED`, `1012` =
`CLIENT_MCP_CLOSE_SERVICE_RESTART`) and loops
`mcp_rpc_reply_state(&req, &mut initialized)`:

- `initialize` with missing/empty/non-string `params.protocolVersion`
  → `(None, Some(1011))`; valid → marks initialized and replies **as
  the MCP server** via stateless `mcp_rpc_reply`: `serverInfo
  {name:"opencode-rust",version:"0.1.0"}`.
- JSON-RPC **error response before initialize** → close 1011. This
  unit-matches test 5's shape (`-32603`) *if* something had sent an
  `initialize` first — nothing does: Rust never initiates.
- `tools/*` before initialize → 1011; after initialize,
  `mcp_rpc_reply`: `tools/list` → `{"tools":[]}` (**stub**),
  `tools/call` → `-32601 Method not found` (**stub**), `ping` → `{}`,
  unknown → `-32601`, notifications → none. The doc comment says it
  plainly (`mcp_rpc_reply_state`, "Everything else keeps stateless
  compat behaviour … this peer does not host tool execution").
- Binary frames parsed identically; invalid JSON ignored.

Pure-fn lifecycle tests exist (`client_mcp_lifecycle_tests`:
1011-on-bad-initialize, tools-before-init 1011, error-response 1011,
registry close-all 1012). They pin the *compat/server* direction, not
the upstream client direction. Probe-confirmed live (§5.2): with a
ticket the socket opens, answers client-sent initialize/`tools/list`
`[]`/`tools/call` `-32601`, and stays open.

There is **no attached-host tool registry in Rust**: nothing stores
`tools/list` results per `(directory,name)`, nothing sends server-side
JSON-RPC, nothing correlates replies, no `_meta` injection. `/api/mcp`
(`mcp_list`) lists configured servers only.

## 4. Shim `createRoutes` graph today (upstream checkout, dirty)

### 4.1 What `rustShimRoutes` provides

`createRoutes` → `rustShimRoutes(options)` when shim enabled
(`routes.ts:456-463`; test env / `RUST_SHIM_ROUTES=1`):

- Spawns a **dedicated Rust** per `createRoutes` build:
  `spawnDedicatedRust(directory, dbPath, …, password, …)`
  (`routes.ts:247-261`; `fetch.ts:265-440`) — free port, temp DB file
  when upstream options say `:memory:` (`fetch.ts:289-296`),
  `OPENCODE_RUST_PASSWORD=<password>`, readiness on `/api/info`.
  Shared `RUST_TEST_URL` (the 14394 server in §5) is only the fallback
  base (`routes.ts:274`) if dedicated spawn fails twice. Scope
  finalizer stops the child (`routes.ts:269-273`).
- Materializes `config.content` into `<directory>/opencode.json` so
  the dedicated Rust reads the same config (`routes.ts:220-223`).
- Context provides **exactly four** services (`routes.ts:448-452`):
  `HttpRouter` (fake, §4.2), `CodeModeApi.fetch` (self-router →
  forwardAuthorized), `LocationServiceMap` (fake), `SdkPlugins`
  (capture fake, §6).
- The `LocationServiceMap` fake (`routes.ts:372-384`): `get(ref)` /
  `contextEffect(ref)` return a context with **only** `Location.Service`
  + `Permission.Service` (`contextFor`, `:370-371`); `has()` always
  `false`; `keys()` `[]`; `invalidate`/`reload` no-ops. So test 2's
  `locations.has(ref) === true` (`:188`), `LocationLifecycle`
  `isRetained()/isClosed()` (`:190-205`), and test 1/3's
  `Mcp.Service`/`Tool.Service`/`McpTool.Service` in `inLocation` all
  have nothing to read. `serve()`'s own
  `LocationServiceMap.Service.get(...)` (`:47-48`) works only because
  the fake `get` returns a Layer of that thin context.

### 4.2 The router cannot carry the upgrade

`rustShimRouter` (`routes.ts:181-205`): `asHttpEffect` yields
`HttpServerRequest`, converts with `HttpServerRequest.toWeb`, then
`forward(web)` → `rustForwardTo(base, request)` (`fetch.ts:481-500`):
build target URL, `fetch(target, {method, headers, body})`, wrap with
`handleArtifactRequest` intercept, return `HttpServerResponse.fromWeb(response)`.

A WS upgrade arriving at the test-owned `NodeHttpServer` is an HTTP
request with `Upgrade: websocket` + an Effect `Socket` upgrade service
provided by `NodeHttpServer.layerHttpServices`. The shim never calls
`request.upgrade`; `toWeb`+`fetch` turns the upgrade into a plain GET
to Rust. Rust's axum `WebSocketUpgrade` may handshake (ticket case) or
403 (Basic case), but either way the response re-entering Effect is a
web `Response`, not the upgraded socket pair — the test's Bun
`WebSocket` sees a broken/aborted handshake → `close 1006`, `open`
never fires. Baseline evidence: test 5 (which needs only
server-speaks-first) fails `Expected: 1011, Received: 1006` in 121ms;
test 2 never emits `attached` and dies `pending` after ~5s (§5).

This is the same ceiling documented for HTTP-only paths in
`docs/r19-shim-matrix.md` §2 "WS/SSE" (pty-transport works only because
`ServerProcess` returns the Rust origin and the test dials Rust
directly) and why r18 ranked client-mcp XL.

### 4.3 Test 6's pass is not Rust evidence

This round's baseline left `RUST_SHIM_PROCESS` unset (mirroring
`scripts/upstream-c.sh:74`). Test 6 boots via `ServerProcess.start`;
`process.ts:71-82` — shim-eligible only with `RUST_SHIM_PROCESS=1`,
otherwise `startRealServerBoot` sets `__rustShimRealServerBoot=true`
and runs the **real TS server**. Test 6 therefore passes against
upstream TS (same vacuity class as `integration-policy` in
upstream-b). With `RUST_SHIM_PROCESS=1` it would dial the dedicated
Rust origin directly (`process.ts:100`) and fail at Rust's ticket-only
attach (§3.1) — `initialized` never set.

## 5. Baseline (measured this round)

`client-mcp` is **not** in `scripts/upstream-c.sh` FILES (`:95-106`;
positional filter would exit 2 "unknown test file"), so the baseline
is the manual equivalent of the upstream-c single-file env: shared
Rust on **14394** with temp DB, `RUST_TEST_URL` fallback, dedicated
spawns by the shim per `serve()`.

```sh
# shared: OPENCODE_RUST_PORT=14394 OPENCODE_RUST_HOST=127.0.0.1 \
#   OPENCODE_RUST_DIRECTORY=$TMP OPENCODE_RUST_DB=$TMP/opencode-rust.db \
#   target/debug/opencode-rust        (nice -n 10, temp dir /tmp/opencode/r23-client-mcp/run.*)
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14394 \
RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
RUST_SHIM_TRUST_PEER=1 RUST_SHIM_ROUTES=1 \
nice -n 10 bun run ../core/script/test.ts test/client-mcp.test.ts
```

Existing debug binary, no cargo build: binary mtime predates only a
parallel xAI-voice edit in `routes_misc.rs`; the client-MCP regions
(`client_mcp_token`/`client_mcp_attach`, `pty_ws` handler) are
unchanged since the binary was built, so the baseline is current for
this surface (under the "flock only if stale" rule, a rebuild would
only have churned on the parallel owner's in-flight file).

**Result: 2 pass / 4 fail, 11 `expect()` calls, 6 tests, 7.10s,
`bun_rc=1`.**

| Test | Result | First failure |
|---|---|---|
| 1 attaches (`:122`) | **FAIL** 89ms | `Service not found: @opencode/MCP` at `client-mcp.test.ts:130` (inside `until(tools)`, `:109`) — the poll itself defects because `Mcp.Service` is absent from shim context. WS state irrelevant; happens-before any handshake assert |
| 2 reload 1012 (`:157`) | **FAIL** 5173ms | `pending` from `until(() => events.includes("attached"))` (`:185` via `:108-113`): server never sends `notifications/initialized` — WS upgrade dies in the fetch bridge (§4.2), `connectClientMcp` reconnect-loops silently. `has()`/lifecycle asserts (`:188-205`) never reached |
| 3 ticket (`:214`) | **FAIL** 143ms | `Service not found: @opencode/MCP` at `:252` (`until(tools.some(web))`). All earlier legs passed: mint-403, unauth-closed, name-mismatch-closed, other-directory-403, fresh-ticket `connectClient` issued — i.e. **HTTP token/attach-auth legs through shim→dedicated Rust already work**; death is at the in-process service read, before the `state.open` assert (`:256`) |
| 4 invalid name (`:269`) | PASS | HTTP 400 leg is genuinely Rust (`payload_error` precedes ticket). WS `bad.name` leg passes vacuously (bridge death also yields closed/never-open) |
| 5 initialize-rejected 1011 (`:286`) | **FAIL** 121ms | `expect(state.code).toBe(1011)` received **1006** (`:311`): upgrade broken by bridge; Rust handler (which has a 1011 path for exactly this shape) never sees a socket |
| 6 shutdown (`:316`) | PASS (TS-served) | Real upstream boot, `RUST_SHIM_PROCESS` unset (§4.3). Not Rust evidence |

### 5.2 Direct-Rust probe (dedicated port 14395, password `secret`)

Independent of the shim (`bun` WS client vs stock binary):

- Mint without `x-opencode-ticket` → `403 ForbiddenError`; with → `200
  {"data":{"expires_in":300,"ticket":"ticket_…"},"location":{…}}`.
- WS Basic-only (`name=tui`, valid Basic, no ticket) → never opens,
  close `1006` (403 under the hood). Upstream: attaches.
- WS with fresh ticket (`name=web`) → **opens**; client-sent
  `initialize` → Rust replies as server (`serverInfo.name:
  "opencode-rust"`); `tools/list` → `{"tools":[]}`;
  `tools/call` → `-32601`. Confirms §3.2 inversion live.
- Reused ticket → refused. `bad.name` WS → refused.

## 6. Recipe for the shim owner (`routes.ts` / `fetch.ts` only — not done here)

Two honest shapes. **Shape A (shim-terminated)** gets the file green
fast but the shim *is* the SUT for attach/tools/call (vacuous, same
class as `docs/r23-fetch-option.md` §0 / r18 rank 5). **Shape B
(bridged)** forwards frames to Rust and is Rust-served for the WS
handshake + HTTP legs, but still needs shim fakes for the in-process
service reads, and needs real Rust work (§6.3). Do not claim B's
evidence for A's pass.

### 6.1 Fake host service in the shim context (required in both shapes)

Mirror the artifact/provider capture pattern: a per-`createRoutes`
registry keyed by directory, populated by interception, read by fake
services. Precedents in-tree: artifact providers
(`fetch.ts:handleArtifactRequest` + `artifactProviderRegistry()` —
fake `experimental.artifact.transform` editor captures plugin
providers into `Map<directory, Map<id, provider>>`, then
`rustForwardTo` intercepts artifact HTTP and serves them from the
capture layered over Rust's local provider); provider/VCS editors in
`routes.ts:388-425` (`capturedProviders`/`capturedVcsProviders` fed by
the fake `SdkPlugins`/`pluginContext`). Those work because
registration is an **in-process Effect call**. Client-MCP registration
arrives over a **socket**, so capture must happen at upgrade
interception (§6.2), then:

- `Map<directory, Map<name, FakeHostSession>>` where a session holds
  the bridged socket pair, pending JSON-RPC requests
  (`id → Deferred`), the host's tool list (learned at attach), and
  attach/detach state.
- Fake `Mcp.Service` in both the top context and `contextFor(dir)`:
  `tools()` → flatten sessions for that directory to
  `[{server:name, name:tool, …}]`; `callTool({server,name,sessionID})`
  → send `tools/call` frame with
  `params._meta["ai.opencode/sessionID"]=sessionID`, await correlated
  reply, return its `result.content`.
- Fake `McpTool.Service` (`flush` no-op) + `Tool.Service.list()` →
  derive ids `<server>_<tool>` from live sessions (test 1 reads these
  via `:115-119`; flush-then-list must reflect attach/detach).
- Fake `LocationServiceMap` lifecycle: per-directory lifecycle object
  `{isRetained(), isClosed()}` (per test 2's reads, `:190-205`):
  created+retained on first attach; on reload-close → old object
  closed/not-retained, `has(ref)` false until reattach creates a
  *fresh* object (identity `!==` asserted, `:204`). Today `has()` is
  hard-`false` and `contextEffect` fabricates a new thin context per
  call (`routes.ts:370-384`) — both must become stateful. Note
  `contextEffect` is called under `Effect.scoped` in the test
  (`:190,203`): the lifecycle object must be the *stored* one, not
  per-call.

### 6.2 Upgrade interception (the hard part)

The test owns `NodeHttpServer.make(...).serve(router.asHttpEffect())`
(`client-mcp.test.ts:41-46`), so the `fixture/server.ts` byte-tunnel
(`forwardUpgrade`, `test/fixture/server.ts:124-145` — raw
`net.connect` + header replay + `pipe` both ways) is **not available**:
that proxy sits in front of Rust for `startServer` callers
(pty-transport class), but here the listener is Effect's and the shim
only controls the `HttpRouter`. Options inside `rustShimRouter`:

- **(Preferred, Shape B)** In `asHttpEffect`, detect a WS upgrade
  (`HttpServerRequest` upgrade capability / `upgrade: websocket`
  header + `sec-websocket-key`) and take the Effect socket via
  `request.upgrade` (the service `NodeHttpServer.layerHttpServices`
  provides; upstream handler uses the same at
  `handlers/mcp.ts:161`). Bridge: dial Rust dedicated WS
  (`ws://127.0.0.1:<dedicatedPort>/api/experimental/client-mcp?…`),
  minting a ticket first if the client presented Basic (POST
  `…/token` with `x-opencode-ticket: 1` + shim authorization — needs
  Rust Basic fallback or shim-side mint, §6.3), then pump text frames
  both ways 1:1, propagating close codes. Non-upgrade requests keep
  the current `fetch` forward. Close/reload semantics then ride on
  Rust's registry (`close_all_client_mcp(1012)` reaches the bridged
  socket; shim marks lifecycle closed on bridge teardown).
  Frame pumping through Effect `Socket`/`Queue` mirrors upstream's
  `runPtySocket`+`outbox` shape (`handlers/mcp.ts:162-202`).
- **(Shape A)** Terminate the upgrade in the shim: the fake
  `Mcp.Service` itself becomes the MCP client (sends `initialize`,
  awaits reply, sends `notifications/initialized`, `tools/list`,
  registers, answers `callTool`). Rust serves only mint/reload HTTP.
  Green-capable, but attach/tool semantics are shim-provenance —
  label vacuous.
- **Not viable:** `fetch`-based forwarding (current), or expecting
  the test to dial Rust directly (it dials `server.base` = shim
  listener; only test 6's `ServerProcess` path returns a dialable
  Rust origin, `process.ts:100`).

Evidence from sibling work, same ceiling: **provider** capture works
because `SdkPlugins.register` is in-process (`routes.ts:428-447`);
**xAI voice** works because the shim forwards only the HTTP
ephemeral-token mint (`voice_session_handler` →
`xai_websocket_url`) and the realtime WS is dialed by the client
directly to xAI — no WS ever traverses `createRoutes`;
**pty-transport** works only via direct-to-Rust dial (§4.2).
Client-MCP is the first shimmed file whose SUT *is* a WS upgrade
through `createRoutes`.

### 6.3 Rust work if Shape B is claimed as Rust-served

1. **MCP-client direction in `client_mcp_ws_handler`**: on attach,
   send `initialize` (protocolVersion e.g. `2025-11-25` per
   `client/src/mcp.ts:55`), await result (error → close `1011`, which
   the current state machine already closes on — re-point it: error
   *response to our request* before attached), send
   `notifications/initialized`, send `tools/list`, store tools in an
   attached-host registry keyed `(directory, name)`; on socket end,
   drop the registration. `tools/call` then arrives only as
   server-initiated; correlate replies by `id`; inject `_meta`.
   Keep the existing close-code registry (`1011`/`1012`) — reload via
   `location_reload` already signals it.
2. **Basic fallback in `client_mcp_attach`**: no ticket + authorized
   Basic (middleware-approved) → upgrade; no ticket + unauthorized →
   401 (mirror `handlers/mcp.ts:155-156`). Currently ticket-only 403.
3. **A query/call surface for the shim's fake `Mcp.Service`** (Shape B
   still reads services in-process): e.g. extend `GET /api/mcp` or add
   `GET/POST /api/experimental/client-mcp/{tools,call}` backed by the
   attached-host registry, so shim `tools()`/`callTool()` proxy to
   Rust instead of terminating JSON-RPC locally. Without this, even a
   bridged pass has shim-provenance for test 1's tool/call asserts.

### 6.4 Per-test expected state after §6.1+§6.2 (+§6.3 for B)

| Test | Needs |
|---|---|
| 1 | upgrade bridge + fake `Mcp`/`Tool`/`McpTool` + `_meta` forwarding |
| 2 | bridge close-code propagation (`1012` both ways), `connectClientMcp` auto-reconnect re-bridges, stateful lifecycle fakes, `POST /api/location/reload` already 204 in Rust |
| 3 | already passes to `:252` via HTTP forward; rest needs bridge + ticket consume on Rust (exists) |
| 4 | already passes (HTTP leg); WS leg becomes real under bridge |
| 5 | server-initiated `initialize` (Rust §6.3.1 or shim §6.2-A) + error→1011 mapping |
| 6 | `RUST_SHIM_PROCESS=1` + Rust Basic fallback (§6.3.2); or stays TS-boot vacuous — either way not `createRoutes` evidence |

Sequencing note for the owner: adding `client-mcp` to
`scripts/upstream-c.sh` FILES before §6.1 lands guarantees failure #1
(`Service not found`) — land the fake services + upgrade branch in
`routes.ts` first, keep the file out of FILES until then.

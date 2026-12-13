# R19-M19 — the 29 remaining NOT-RUN files: substrate, shim ceiling, cheapest five

Round 19, subagent M19. **Docs only: this file is the only file owned or changed.**
No code edits, no builds, no test runs. Sources are read-only:

- `scripts/official-full.sh` ROWS (working tree, HEAD `0fe41cf` plus parallel r19
  edits). The script still prints **30** NOT-RUN rows, but `remote-access` is now
  in `scripts/upstream-c.sh` FILES (`:99`) and its ROWS entry (`:101`) is stale.
  Excluding it leaves **29**, the set audited here.
- `/tmp/opencode/upstream/packages/server/test/*.test.ts` at v2.5.1
  (`d98c6c18`), plus the patched shim in
  `/tmp/opencode/upstream/packages/server/{src/fetch.ts,src/process.ts,src/routes.ts,test/fixture/*}`.
- Runner files: `scripts/upstream-{a,b,c}.sh`; upstream-b FILES `:80-94`,
  upstream-c FILES `:95-105`.

Two ledgers stay separate. **Runner green** is what a delegate prints. **Strict
Rust evidence** asks who answered the assertion. This file audits the second and
only uses runner work as a tie-breaker.

## 0. One-screen answer

- **29 = 11 direct TS units + 9 `createRoutes`/`createEmbeddedRoutes` builds +
  3 already-shimmed facades + 6 `ServerProcess`/native/WS files.** The 29 define
  **166 test bodies** (167 runner cases because `rpc-handler-errors` loops twice;
  `persistent-pty` skips its smoke test when the native binary is absent).
- **Exactly one file is a small shim-only unlock: `schema-error` (S).** The
  `Generate` override is already detected (`src/fetch.ts:1682`), but the generate
  intercept (`:1968-1978`) ignores the replacement and returns a stringified
  object, so the expected encoding-500 never happens.
- **Four more are bounded shim candidates:** `provider` (M; needs a
  `SdkPlugins.Service` fake plus an activation gate for config providers),
  `machine-workspace-routes` (M-L; needs `Workspace.Service` in the fixture
  context and a mapping from the in-memory driver registry to Rust's workspace
  registry), and `fetch-option` / `rpc-handler-errors` (M each, but forced-green:
  the shim becomes the SUT). Everything else needs a JS-side runtime/service
  graph, a native transport, or cannot be reached by HTTP at all.
- **The 11 direct units cannot be made to pass by any forwarding shim.** They
  import TS modules (`ServerAuth`, `EventFeed`, `Status`, `ServerOptions`,
  `runPtySocket`, …) and never construct an HTTP handler. The cheap move is a
  Rust mirror test, not a runner row: `service-status` is already exact,
  `auth` is close (empty-password guards), `options` has one real divergence
  (port 0), and `handler-policy` is the largest gap (missing decode branch).
- **Named-runtime impossible set** (JS plugin runtime / workerd / Iroh / native
  PTY): `browser-tunnel`, `client-mcp`, `flag-channel`, `rpc-handler-errors`,
  `provider`, `session-instances`, `workerd`, `workerd-machine-link`,
  `machine-iroh`, `machine-routes`, `persistent-pty`, plus `process` and
  `defect-response` for non-runtime reasons. The remaining unit/embedded files
  are non-shimmable for the reasons in §5. One-line reasons per file below.

## 1. Definitions and current shim facts

**Substrate.** The first thing the test constructs:

| Code | Substrate |
|---|---|
| `U` | pure TS unit import; no HTTP server |
| `CR` | `createRoutes` / `createEmbeddedRoutes` → `Layer.build` → `HttpRouter` |
| `SF` | already-shimmed facade: `ServerFetch.make` / `serveRoutes` |
| `SP` | `ServerProcess.start` (Rust only when `RUST_SHIM_PROCESS=1`) |
| `WS` | raw WebSocket/`node:net`/`NodeWS` upgrade |
| `NAT` | native binary or native binding (PTY, Iroh, workerd) |

**"Shim could make it pass"** means a small change to the patched upstream
harness (`src/fetch.ts`, `src/routes.ts`, `src/process.ts`, `test/fixture/*`),
not a rewrite of the test. A green row where bun answers the asserted behavior
is marked **vacuous**; it does not move strict evidence.

**Current shim surface that matters here:**

- `createRoutes` is shimmed (`src/routes.ts:305`) to a fake `HttpRouter` that
  forwards to Rust, with fake `CodeModeApi`, `Permission`, `LocationServiceMap`,
  and a test-only peer header (`:177-186`).
- `createEmbeddedRoutes` is **not** shimmed (`src/routes.ts:323`): it always
  builds the real TS service graph.
- The fake context in `serveRoutes` carries only `Artifact` +
  `LocationServiceMap` (`test/fixture/routes.ts:91-113`). `Database.Service` and
  `Workspace.Service` are deliberately absent.
- `ServerProcess.start` refuses the Rust path whenever a `transform` is passed
  or no Scope exists (`src/process.ts:71-79`).
- `ServerFetch.makeWithContext` already extracts `UsageLimits`, `Generate`,
  `SessionExecution`, `Voice`, `Job`, and `SdkPlugins` replacements, but only
  `Generate` has a route intercept (`src/fetch.ts:1682-1758,1968-1978`).

## 2. Master table — all 29

`T` = test bodies; `E` = static `expect(` sites (coverage ceiling). Effort is
the work to make the **upstream file** meaningful, not the work to fake it.

| # | File | T/E | Substrate | Exact missing capability | Shim? | Effort |
|---:|---|---:|---|---|---|---|
| 1 | `auth` | 4/35 | U `@opencode/server/auth` | Direct token/session/file-ticket calls; no HTTP. Rust has HMAC session + machine-file ticket code, but `issue_session("")`/`machine_file_ticket_mint("")` do not return `undefined`. | No — Rust mirror | S |
| 2 | `browser-tunnel` | 2/19 | SP + raw `node:net` upgrade + plugin-browser | JS plugin-browser runtime, `Browser.Definition` RPC, `StreamWire` WS host, attachment/ticket gateway, reserved-port block. | No | L |
| 3 | `client-mcp` | 6/20 | CR `Layer.build` + Node HTTP + Bun WS | WS upgrade proxy, MCP-over-WS host, `LocationLifecycle` retention/reload, `Mcp`/`Tool`/`McpTool` services, `ServerProcess.start` test. | No | L |
| 4 | `defect-response` | 3/7 | SF `serveRoutes` + `Database.Service` | Fixture DB service **and** connection-affine SQLITE_FULL / `TEMP` shadow injection into Rust's SQLite connection. A bun handle cannot set Rust's PRAGMA or temp schema. | No | L |
| 5 | `event-feed` | 8/16 | U `EventFeed.make` + core `Bus`/`Agent` | No HTTP surface. Needs a Rust event-feed mirror: frame encoding, single encode per subscriber, filters, lag capacity, extension isolation. | No — mirror | M |
| 6 | `fetch-option` | 1/6 | CR `Layer.build`; embedder `fetch` is SUT | In-process `options.fetch` for `console.invalid`/`mcp.invalid` plus an `Mcp.Service` client. Rust owns a reqwest client and cannot call a JS function. | Forced-green only | L (M shim) |
| 7 | `flag-channel` | 2/4 | CR `createEmbeddedRoutes` + 4 replacements; never uses router | Real embedded service graph (`Global`, `aiClient`, `SessionRunnerModel`, `Image`), direct `Session.Service`/`Database.Service` asserts. A forwarding router is irrelevant here. | No | L |
| 8 | `handler-policy` | 2/7 | U `handlers/session-error` | Direct `failedMessageDecode`/`missingSession` mapping, `UnknownError` ref shape, logger annotations. HTTP missing-session half exists in Rust; decode half does not. | No — mirror | S-M |
| 9 | `machine-iroh` | 12/53 | CR `Layer.build` + native `iroh-binding` + `Iroh.Testing` | Native Iroh endpoint/QUIC carrier, `Machines`/`Identity`/`Database`/`KV` reads, `makeWorker` dial. | No | L |
| 10 | `machine-link` | 27/119 | CR/embedded + `NodeWS` + `TestClock` | WS carrier, `Frames`/`Link` handlers, test-clock server, `Global` replacement, hibernation/refusal cases. | No | L |
| 11 | `machine-routes` | 7/70 | SP + `Iroh.Testing` + raw WS | Native Iroh offline binding, link pairing over WS, direct `ServerAuth` ticket minting, file-ticket headers. | No | L |
| 12 | `machine-workspace-routes` | 2/17 | SF `serveRoutes` + `WorkspaceDriver.node.replace` | `Workspace.Service` in fixture context; map memory driver `disk`/`broken` providers to Rust's workspace registry (or intercept file routes); broken-provider 503. | Partial | M-L |
| 13 | `options` | 6/11 | U `@opencode/server/options` | No HTTP. Rust `src/options.rs` models only `{port, host}`; upstream schema accepts port 0, `app`, `events.persist`, `cors`, embedder `fetch`. Rust CLI deliberately rejects 0. | No — mirror | S |
| 14 | `persistent-pty-handoff` | 11/43 | U handler + `TestClock` | `ServerHandoff` state machine: in-flight signal, prepare/discard order, 10 ms cap, 10-minute uncapped, single-flight, shutdown. | No — mirror | M |
| 15 | `persistent-pty` | 2/94 | SP + native `@opencode/pty` + WS | Native PTY daemon/binary, `fakeDaemon` injection, framed WS input, restart/scope handoff. | No | L |
| 16 | `process` | 4/55 | SP + `transform` + `node:net` | Frontend transform callback is the SUT; the Rust gate deliberately refuses `transform` (`src/process.ts:71-79`). Also raw path-smuggling over `node:net` and direct `ServerAuth`. | No | L |
| 17 | `provider` | 1/4 | CR `Layer.build` + `SdkPlugins` | `SdkPlugins.Service` fake and a config-provider activation gate. Rust lists configured providers immediately (`tests/official_providers.rs:415`), including the one the test expects absent while a plugin is pending. | Partial | M |
| 18 | `pty-socket.property` | 1/14 | U `runPtySocket` + fake `Socket` + fast-check | TS socket state machine under random interleavings; Rust proptest mirror. | No — mirror | M |
| 19 | `pty-socket` | 4/11 | U `runPtySocket` + fake `Socket` | Same handler: ordered input, close frame, read/write failure, interruption, one detach. | No — mirror | S-M |
| 20 | `request-tracing` | 2/11 | U `withoutParentSpan` + `Tracer`; SP | Effect `NativeSpan` parentage/attributes (`http.route`, `Session.create`) and startup-span separation. Not observable on the wire. | No | M |
| 21 | `rpc-handler-errors` | 1 (2 runs)/2 | CR `createEmbeddedRoutes` + `SdkPlugins` RPC | Embedded shim + plugin RPC registry + JS input-schema evaluation. Rust answers unknown ids with 400 `rpc.unavailable`; no `RpcInternalError` path exists. | Forced-green only | L (M shim) |
| 22 | `schema-error` | 1/4 | SF `ServerFetch.make` + `Generate.node.replace` | The generate intercept must call the replacement's `text()` and turn a non-string result into the 500 response-encoding error; today it returns `{data:{text: JSON.stringify(...)}}` 200. Decode leg already reaches Rust for 400. | **Yes** | S |
| 23 | `service-status` | 3/5 | U `Status.make` | No HTTP. Rust `src/service_status.rs` already has the exact three transitions and names (`:302-333`). | No — mirror is zero-code | S |
| 24 | `session-admit-location` | 1/8 | CR `createEmbeddedRoutes` + 7 replacements | Embedded service graph and direct `Session.Service`/`LocationServiceMap.keys`/`sessions.inbox`; HTTP synthetic/compact legs are secondary. | No | L |
| 25 | `session-instances` | 1/28 | CR `createEmbeddedRoutes` + 9+ replacements | `Instance.node.replace`, same-directory instance selector, plugin hooks/tools/commands/forms; direct service asserts. | No | L |
| 26 | `space-store` | 19/75 | U `LayerNode` + `Database.configuredClient` + `recordedSql` | TS `SpaceStore`/`EventFeed`/`Bus` graph, SQL recording, Deferred edit gates, extension streams. | No | L |
| 27 | `sse-failure` | 2/5 | Own `HttpApi` + mock `HttpClient` | Not the real server: tests `schemaErrorLayer` and reserved SSE failure encoding in a bespoke Effect app. | No | M |
| 28 | `workerd-machine-link` | 17/69 | `ServerWorkerd` + `WebSocketPair` + `ServerFetch.makeWithContext` | workerd runtime, DurableObject `ctx`, in-memory `WebSocketPair`, hibernation/wake/serializeAttachment. | No | L |
| 29 | `workerd` | 14/73 | `ServerWorkerd` + DO storage + 24-service replacement graph | workerd runtime, DO storage/alarms, `Environment` gating, Npm/PluginUpdate/PTY rejection. | No | L |

## 3. Group notes

### 3.1 Direct TS units (11)

`auth`, `event-feed`, `handler-policy`, `options`, `persistent-pty-handoff`,
`pty-socket.property`, `pty-socket`, `request-tracing`, `service-status`,
`space-store`, `sse-failure`.

None imports `ServerFetch`, `serveRoutes`, or `createRoutes`; ten do not touch
`ServerProcess.start` either. A forwarding shim has no seam: there is no request
to forward and no handler to replace. A module-level mock would reimplement the
asserted behavior in JS, which is the definition of vacuous. The only honest
paths are:

- **Rust mirror tests** for the pure units. This is cheap for `service-status`
  (exact tests already exist), `auth` (implementation exists), `options`
  (implementation exists but diverges on port 0), `handler-policy` (missing
  decode branch), `pty-socket`/`pty-socket.property` (Rust `pty_ws` exists),
  `event-feed`/`space-store` (Rust events/space exist), and
  `persistent-pty-handoff` (Rust handoff signal exists).
- **Accept that the file is a TS-internal test** and keep it out of the runner
  ledger. `sse-failure` is a middleware unit against a bespoke `HttpApi`, not a
  server route; there is nothing to port one-to-one.
- `request-tracing` is the one unit whose second test does boot
  `ServerProcess.start`, but it asserts Effect `Tracer` span parentage, which
  the Rust process cannot report back into bun's tracer. Keep it unit-only.

### 3.2 `createRoutes` / `createEmbeddedRoutes` (9)

`client-mcp`, `fetch-option`, `flag-channel`, `machine-iroh`, `machine-link`,
`provider`, `rpc-handler-errors`, `session-admit-location`,
`session-instances`.

`createRoutes` is shimmed, so the boot cost for `client-mcp`, `fetch-option`,
`machine-iroh`, and `provider` is already near zero. The `session-*` files use
`createEmbeddedRoutes`, which is not shimmed and still pays the full TS graph
build. Passing the *boot* is not passing the *file*:

- **`provider`** is the closest: add a `SdkPlugins.Service` fake and hold config
  providers out of `/api/provider` while the plugin effect is pending. The test
  never asserts post-release provider visibility, so the seam is bounded. It is
  still an activation model Rust does not have; call it partial.
- **`machine-workspace-routes`** uses `serveRoutes` (already shimmed) but dies
  at `Context.get(server.context, Workspace.Service)`. Even with a fake service,
  the test's `disk`/`broken` providers come from an in-memory
  `WorkspaceDriver.node.replace`, and Rust's registry is disk-only by design
  (`src/machine_workspace.rs:1-10`). Materialize the memory driver into a temp
  dir and register it, or intercept the broken leg. Partial, M-L.
- **`client-mcp`** needs the `HttpRouter` fake to proxy a WebSocket upgrade and
  a real MCP-over-WS host on the other side; Rust's client-MCP handler is a
  stub. No.
- **`fetch-option`** makes `options.fetch` the SUT. Rust uses reqwest; the JS
  function cannot cross the process boundary. A shim that answers the console
  and MCP calls itself would be the SUT, not Rust.
- **`rpc-handler-errors`** has two tests that register a broken RPC in-process.
  Rust has no registry; the existing official tests are `#[ignore]` for exactly
  this reason (`tests/official_mcp.rs:1611,1633`).
- **`flag-channel`**, **`session-admit-location`**, and **`session-instances`**
  never make the router the SUT: they build `createEmbeddedRoutes` to obtain
  services, then drive `Session.Service`/`Database.Service`/`Instance.Service`
  directly. No forwarder can satisfy them.

### 3.3 Already-shimmed facades (3)

`defect-response`, `machine-workspace-routes`, `schema-error`.

Within this group, these are the only files where a small shim addition is conceivable.

- **`schema-error`** — yes, S. See §4.
- **`machine-workspace-routes`** — partial, M-L. See §3.2.
- **`defect-response`** — no. The fixture has no `Database.Service`, but adding
  one is not enough: `PRAGMA max_page_count = 1` and `CREATE TEMP TABLE` are
  **per-connection** SQLite state. A bun handle cannot constrain or shadow
  Rust's connection. The alternative is a new Rust DB-admin test endpoint that
  executes the statement on the serving connection, which is a production test
  hook and connection-affinity work. Rust already has a wire analogue
  (`tests/official_security.rs:1026`) that passes.

### 3.4 `ServerProcess` / native / WS (6)

`browser-tunnel`, `machine-routes`, `persistent-pty`, `process`,
`workerd-machine-link`, `workerd`.

`ServerProcess.start` itself is gated and works when the test only needs the
returned address (`push-routes`, `pty-transport`). These six are not blocked by
the gate; they are blocked by what they assert:

- `browser-tunnel` needs the plugin-browser RPC/StreamWire host. The process
  gate would boot Rust, but the test then fails at `client.plugin.list` because
  Rust has no `opencode.browser` plugin.
- `machine-routes` injects `Iroh.Testing` via `Effect.provideService`; a Rust
  child cannot receive it and would try a real Iroh bind.
- `persistent-pty` needs the native `@opencode/pty` daemon and framed WS.
- `process` passes a `transform`, which the gate explicitly rejects so the
  frontend callback can remain the SUT.
- `workerd` and `workerd-machine-link` run on workerd's `WebSocketPair` /
  DurableObject storage, which Bun does not provide.

## 4. Top five cheapest shim candidates

Scope: files a shim addition can make pass. All five are runner-visible; evidence
quality is marked because the last two are forced-green. The cheapest
strict-evidence work — Rust mirrors that can never become runner rows — is in
§4b.

### 1. `schema-error` — S, runner-visible, partial

This is the cheapest file that can actually be added to a delegate.

Current path: `ServerFetch.make` → `makeWithContext` detects
`Generate.node.replace` (`src/fetch.ts:1682`) → the generate intercept
(`:1968-1978`) returns `{data:{text: JSON.stringify(...)}}` with 200. The test
expects 500 because the replacement's `text()` returns the number `42`, which
fails the response schema.

Sketch:

1. Build the replacement target once (`Layer.build(LayerNode.compile(
   generateReplacement.target))`) and read `Generate.Service`.
2. On `POST /api/experimental/generate`, call `text()`. If the result is not a
   string, return the upstream encoding-failure body:
   `{"_tag":"UnknownError","message":"Server failed to encode its response.
   Check server logs for details.","ref":"err_<8 hex>"}` with status 500.
3. Leave the `prompt: 1` request forwarded to Rust; its 400
   `InvalidRequestError`/`kind:"Payload"` is already correct.

This makes the encoding half bun-answered. For full Rust evidence, add a
test-only `OPENCODE_RUST_TEST_GENERATE_TEXT=42` seam to the Rust generate handler
and have the shim set it from the replacement; that is more invasive but keeps
Rust's serializer as the SUT. Either way the file moves; mark the evidence
partial in the ledger.

**Acceptance:** add `schema-error` to `scripts/upstream-b.sh` FILES
(`:80-94`), then `scripts/upstream-b.sh schema-error` → expected 1/0.
**Runner/file:** `scripts/upstream-b.sh schema-error`.

### 2. `provider` — M, runner-visible, partial

`createRoutes` already forwards. The test dies at
`Context.get(context, SdkPlugins.Service)` because the shim context has no such
service. Even with a fake, Rust lists the configured `custom` provider
immediately (`tests/official_providers.rs:415`), while the test expects it absent
and `GET /api/provider/custom` → 404 while a plugin effect is still blocked on a
`Deferred`.

Sketch:

1. Add a fake `SdkPlugins.Service` to `rustShimRoutes` (`src/routes.ts:193`):
   `register` forks the descriptor effect in the current scope, marks
   `pending`, and clears it on completion; `all` returns the descriptors.
2. While `pending`, either filter `/api/provider`'s `data` and synthesize the
   404 for `/api/provider/custom` in the shim, **or** pass a test-only
   `x-opencode-test-plugin-pending: 1` header and have Rust's provider handler
   hide config providers. The header variant is Rust-answered but is still a
   test-only activation signal, not a real plugin host.
3. The test releases the `Deferred` at the end and makes no post-release
   provider assertion, so the seam is bounded.

**Acceptance:** add `provider` to `scripts/upstream-b.sh` FILES, then
`scripts/upstream-b.sh provider` → expected 1/0.
**Runner/file:** `scripts/upstream-b.sh provider`.

### 3. `machine-workspace-routes` — M-L, runner-visible, mostly Rust

Add `Workspace.Service` to the `serveRoutes` fake context; compile the
`WorkspaceDriver.node.replace` target, call `disk.connect`, mirror its memory
driver tree into a temp directory, and register that directory with Rust via
`POST /api/experimental/machine/workspace`. `workspaces.create({provider})`
returns the Rust id. The successful read/range/list/404 legs then run on Rust;
the `broken` provider's 503 must be synthesized by the shim. This is the best
remaining C candidate that is mostly Rust-served, but it is not small.

**Acceptance:** add `machine-workspace-routes` to `scripts/upstream-c.sh` FILES
(`:95-105`), then `scripts/upstream-c.sh machine-workspace-routes` → expected 2/0.
**Runner/file:** `scripts/upstream-c.sh machine-workspace-routes`.

### 4. `fetch-option` — M, runner-visible, forced-green

`createRoutes` is already shimmed, but the SUT is `options.fetch`. Rust cannot
call a JS function, so the shim must answer the two `.invalid` origins itself.

Sketch:

1. Thread `options.fetch` into `rustShimRoutes`; intercept requests whose origin
   is `https://console.invalid` or `https://mcp.invalid` and call the embedder
   fetch instead of Rust.
2. Provide a fake `Mcp.Service` in the fake `LocationServiceMap` whose
   `tools`/`callTool` speak JSON-RPC over that fetch to `mcp.invalid`; the test's
   `echoMcpHandler` answers `server/discover`, `tools/list`, `tools/call`.
3. Forward the credential/provider legs to Rust; on `POST /api/credential` with
   `metadata.server`, issue the console-config GET through `options.fetch`
   (Rust stores the credential but does not fetch the console config), and
   intercept `POST /api/experimental/mcp/gateway/connect` to reset the shim
   client and record `server/discover`.

This passes by making the shim the SUT; it proves wiring, not Rust's MCP client.
Do not count it as Rust evidence.

**Acceptance:** add `fetch-option` to `scripts/upstream-c.sh` FILES, then
`scripts/upstream-c.sh fetch-option` → expected 1/0.
**Runner/file:** `scripts/upstream-c.sh fetch-option`.

### 5. `rpc-handler-errors` — M, runner-visible, forced-green

`createEmbeddedRoutes` is not shimmed, and the broken RPC is registered by a JS
plugin in-process. A shim can pass the file only by answering the RPC itself.

Sketch:

1. Add a `createEmbeddedRoutes` shim — the same fake `HttpRouter` forwarder as
   `rustShimRoutes`, with no password.
2. Add a fake `SdkPlugins.Service` whose `register` invokes the descriptor's
   `effect(ctx)` with a fake `ctx.rpc.register(id, methods)` that records
   `broken` and its `handler`/`schema` methods.
3. Intercept `POST /api/rpc/broken/{handler,schema}` and return the exact 500
   `{"_tag":"RpcInternalError","type":"rpc.internal","message":"RPC call failed"}`
   body; forward everything else to Rust.

Rust still answers unknown ids with 400 `rpc.unavailable`; the 500 is
fabricated. The existing official tests stay `#[ignore]`
(`tests/official_mcp.rs:1611,1633`).

**Acceptance:** add `rpc-handler-errors` to `scripts/upstream-c.sh` FILES, then
`scripts/upstream-c.sh rpc-handler-errors` → expected 2/0.
**Runner/file:** `scripts/upstream-c.sh rpc-handler-errors`.

## 4b. Cheaper strict-evidence retirements (never runner rows)

These cost less than the shim candidates but cannot appear in a delegate because
they import TS modules directly. Retire them in the strict ledger, not the
runner count.

| Candidate | Work | Sketch | Acceptance |
|---|---|---|---|
| `service-status` | S, zero code | `src/service_status.rs:302-333` already has the three upstream tests by name and transition. Mark the file "ported at unit level; no HTTP surface". | `cargo test --bin opencode-rust service_status::tests` |
| `auth` | S | `src/pairing.rs:155-180` and `src/routes_misc.rs:11325-11380` already implement the session/file-ticket HMACs. Add a mirror for the four tests; first guard empty passwords in `issue_session`/`machine_file_ticket_mint`. | `cargo test --bin opencode-rust upstream_auth_parity` |
| `options` | S | `src/options.rs:39-45` models only `{port, host}` and rejects port 0; upstream accepts 0 and covers `app`/`events`/`cors`/`fetch`. Add a schema-only type/test or record the CLI divergence. | `cargo test --bin opencode-rust options::tests` |
| `handler-policy` | S-M | Missing-session mapping is already HTTP-covered; the `failedMessageDecode` branch and logger annotations are not. Add a Rust mirror for the decode/ref/log policy. | `cargo test --bin opencode-rust session_error` |

## 5. Structurally impossible without the named runtime

This table is about **honest Rust evidence**. Several entries can still be
forced green by moving the SUT into the shim (§4); that does not change the
reason they cannot be Rust-served.

### JS plugin runtime / JS service graph

| File | Why one line |
|---|---|
| `browser-tunnel` | The SUT is the `opencode.browser` plugin: `Browser.Definition` RPC plus `StreamWire` WS frames; Rust has no plugin host. |
| `rpc-handler-errors` | The broken RPC method and its throwing input schema are registered by a JS plugin in-process; Rust has no plugin RPC registry. |
| `provider` | The assertion is that config providers stay hidden until SDK plugin activation completes; Rust has no activation phase to gate. |
| `session-instances` | The SUT is the per-directory `Instance` selector and plugin hooks/tools/commands; the router is incidental. |
| `flag-channel` | Four `Layer` replacements build the session/image/model graph; the test never sends an HTTP request through the router. |
| `client-mcp` | Needs a JS MCP-over-WS host, `LocationLifecycle` retention/reload, and `Mcp`/`Tool` services; Rust's client-MCP is a stub. |

### workerd

| File | Why one line |
|---|---|
| `workerd` | Boots `ServerWorkerd` on DurableObject storage with a 24-service replacement graph and `TestClock` alarms; Bun has no workerd runtime. |
| `workerd-machine-link` | Requires `WebSocketPair`, DO `ctx.acceptWebSocket`/hibernation, `serializeAttachment`, and wake semantics; none exist in Bun/Rust. |

### Iroh

| File | Why one line |
|---|---|
| `machine-iroh` | Uses the native `iroh-binding` endpoint/QUIC carrier and `Iroh.Testing`, then pairs a `makeWorker` over it. |
| `machine-routes` | Boots `ServerProcess.start` with `Iroh.Testing` offline binding and pairs a machine over the real link; the injected binding cannot cross into a Rust child. |

### Native PTY

| File | Why one line |
|---|---|
| `persistent-pty` | Drives the native `@opencode/pty` daemon over framed WebSockets, including `fakeDaemon` injection and process restart/handoff. |

### Other non-shimmable (unit, embedded graph, or per-connection state)

| File | Why one line |
|---|---|
| `process` | The frontend `transform` callback is the SUT, and the Rust gate deliberately refuses transforms; also raw `node:net` path smuggling. |
| `defect-response` | SQLITE_FULL/TEMP shadow state is per-connection; a bun DB handle cannot affect Rust's connection without a new DB-admin endpoint. |
| `fetch-option` | The embedder `fetch` function is the SUT and cannot cross the process boundary. |
| `session-admit-location` | Builds `createEmbeddedRoutes` for its service graph and drives `Session.Service`/`inbox`/`locations.keys` directly. |
| `machine-link` | The SUT is `Frames`/`Link` over `NodeWS` with `TestClock`; the HTTP router is only one part. |
| `space-store` | Pure `LayerNode`/SQLite/`recordedSql` store semantics; no HTTP surface. |
| `event-feed` | Pure `EventFeed`/`Bus` stream unit; no HTTP surface. |
| `pty-socket(.property)` | Pure `runPtySocket` handler over a fake Effect `Socket`; no HTTP surface. |
| `persistent-pty-handoff` | Pure `ServerHandoff`/`TestClock` state machine; no HTTP surface. |
| `request-tracing` | Asserts Effect `NativeSpan` parentage inside bun's tracer; not observable on the wire. |
| `sse-failure` | Builds its own `HttpApi` and mock `HttpClient`; it never serves the real server routes. |
| `auth` | Direct `ServerAuth` function calls; no HTTP surface mints the exact tokens. |
| `options` | Direct `Schema.decodeUnknownOption(ServerOptions)`; no HTTP surface. |
| `service-status` | Direct `Status.make()` state machine; no HTTP surface. |
| `handler-policy` | Direct `session-error` mapping and logger annotations; no HTTP surface for the decode branch. |

## 6. Ledger actions this audit implies

1. **Fix the stale row.** `scripts/official-full.sh:101` still says
   `remote-access|C|NOT-RUN`; the file is in `scripts/upstream-c.sh` FILES and is
   already ported. Update the row to `upstream-c` and the NOT-RUN count to 29.
2. **Runner additions, only when their shim lands:**
   `schema-error` → upstream-b, `provider` → upstream-b,
   `machine-workspace-routes` → upstream-c. Expected delegate deltas: B +2
   files/+2 tests, C +1 file/+2 tests.
3. **Do not add the 11 direct units to any delegate.** Bun would run the TS
   implementation and print green with no Rust in the path. Record them as
   "unit-ported" (or "unit-only, not applicable") in the strict ledger instead.
4. **Keep the forced-green pair out.** `fetch-option` and `rpc-handler-errors`
   can be made green only by making the shim the SUT; if they are ever added,
   mark them bun-answered.
5. **Re-rank after the next shim round.** If `createEmbeddedRoutes` gets the
   same forwarder as `createRoutes`, `rpc-handler-errors` moves from L (honest)
   to M (still vacuous unless a Rust RPC registry appears), and
   `machine-workspace-routes` moves from M-L to M. The other 27 (all but these
   two) do not move.

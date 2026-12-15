# Official server tests — classification (A / B / C)

Round-2 subagent 10/12. Scope: upstream `packages/server/test/` in
`/tmp/opencode/upstream`, read-only. Method (`port-to-rust`, inventory phase):
skim imports + first 60 lines of the 17 named experimental files, plus
harness/injection keyword scan of every test file; no upstream test was run.

## Count discrepancy (evidence first)

The brief says "74 server test files". On disk:

- `ls packages/server/test/*.test.ts | wc -l` → **69** test files (classified below).
- `find packages/server/test -name '*.ts' | wc -l` → **74**: the 69 tests plus
  5 fixture `.ts` files (`fixture/interactions.ts`, `fixture/routes.ts`,
  `fixture/server.ts`, `fixture/worktree-delegate/index.ts`,
  `fixture/worktree-plugin/index.ts`).
- 75 files in total including `fixture/mcp-starts.cjs`.

So "74" is the `*.ts` count, not the test count. All **69** `*.test.ts`
files are classified; the 5 fixture `.ts` (+1 `.cjs`) are harness, listed
in §5, not tests. If a later upstream adds tests, this table is stale —
regenerate from `ls`.

Local-copy caveat: in this checkout `fixture/routes.ts` and
`fixture/server.ts` already carry local "RUST SHIM" patches that forward
to a Rust server at `RUST_TEST_URL` (default `http://127.0.0.1:14301`)
instead of booting the TS server. Classification below is by the
*harness API/semantics* used (`serveRoutes`/`startServer`/…), not by the
shimmed implementation in this copy.

## Classes and priority rule

- **A — black-box HTTP, shimmable/portable now.** Test drives the server
  only through HTTP request → status/body: `ServerFetch.make`
  (`../src/fetch`, in-process fetch handler), or `serveRoutes`
  (`fixture/routes`), or `startServer` (`fixture/server`,
  `ServerProcess.start` on a real socket), or the generated
  `OpenCode` client over one of those. Config/db/log dirs on disk are
  boot plumbing, not a blocker.
- **B — needs HTTP + WS/SSE transport.** Everything in A, plus the test's
  assertions require a real WebSocket upgrade/frames or a streamed SSE
  body (`/api/event` reader, `pty …/connect` socket). No Effect service
  is injected and no TS handler is driven directly.
- **C — needs TS internals.** Test injects or calls Effect services
  (`Layer.effect/succeed`, `*.node.replace`, `provideService`,
  `makeGlobalNode`/`makeLocationNode`), loads plugins/SDK providers,
  uses workerd/Durable Objects, the native Iroh binding, `TestClock`/
  `TestAI`, direct `../src/handlers/*` or `../src/{cors,auth,options,…}`
  imports, raw DB-schema seeding (`bun:sqlite` INSERTs, `PRAGMA`), or
  spawns a fixture subprocess (MCP stdio server, fake PTY daemon,
  fake machine worker) whose behaviour the server must talk to.

Priority when a file needs several: **C > B > A** (strongest blocker
wins; C is the class that stays blocked even after WS/SSE exists).
A file tagged `C (+WS/SSE)` therefore also needs B-class transport work.
Two plumbing exceptions, applied uniformly:

1. Overrides that only point boot roots (config/log/data tmp dirs) at a
   tmpdir — e.g. `Global.node.replace(Global.layerWith({config, log}))`
   in `heap-dump.test.ts` — do **not** make a file C. Overrides that
   substitute a *behaviour* (fake Job/Generate/Voice service, unavailable
   spawner, flag overrides, memory workspace driver) **do**.
2. Assertion-side decoding (`Schema.decodeUnknownSync(Session.Info)`,
   `Config.Entry`) does not make a file C; the schema is only reading
   the HTTP body. Driving the system under test through a schema
   (`Schema.decodeUnknownOption(ServerOptions)`) does.

## Counts

| class | count (of 69) |
|---|---:|
| A black-box HTTP | **18** |
| B needs WS/SSE transport | **2** |
| C needs TS internals | **49** |

Named-17 subset (§4): A=4, B=1, C=12. Files carrying a secondary
WS/SSE need on top of C: `browser-tunnel`, `client-mcp`, `machine-link`,
`machine-routes`, `persistent-pty`, `process`, `sse-failure`,
`workerd-machine-link` (+ the 2 primary-B files = 10 files that need a
streaming transport in some form).

## 1. Per-file classification (all 69)

Harness abbreviations: `ServerFetch` = `ServerFetch.make` from
`../src/fetch`; `serveRoutes`/`startServer` = `test/fixture/{routes,server}`;
`ServerProcess.start` = real socket on port 0; `createRoutes` /
`createEmbeddedRoutes` = `Layer.build` of `../src/routes` in-process;
`direct` = imports the unit under test from `../src/…` or `@opencode/core/…`.

| file | class | harness | reason |
|---|---|---|---|
| `artifact.test.ts` | C | serveRoutes | Writes a custom artifact plugin (`package.json`+`index.js`, `ctx.experimental.artifact.transform` editor) to disk, `pluginsLoaded()`; plugin-backed S3 provider behaviour is the thing under test. Imports `@opencode/core/artifact`, `LocationServiceMap`. |
| `auth.test.ts` | C | direct | Unit tests `ServerAuth.authorized/issueSession/verifySession/issueFileTicket` from `@opencode/server/auth`; no HTTP. |
| `automation.test.ts` | A | ServerFetch, startServer, ServerProcess.start | `OpenCode` client over handler + raw `handler(new Request(POST /api/experimental/automation))`; project/global config via `opencode.json` on disk. No overrides, plugins, WS or SSE. (1 of 17 named; see §3.) |
| `browser-tunnel.test.ts` | C (+WS/SSE) | ServerProcess.start | Boots real server but waits for plugin `opencode.browser` in `/api/plugin`, RPCs `Browser.Definition` from `../../plugin-browser/src/rpc`, drives `BrowserTunnelHost`/`StreamWire` frames over a WS upgrade (raw `node:net` handshake for refusals, SSE `event.subscribe` for attach). Plugin + transport. |
| `client-mcp.test.ts` | C (+WS) | createRoutes, ServerProcess.start | `Layer.build(createRoutes(...))` with core `Location/Mcp/Session/Tool/McpTool` services; hosts a recording MCP server over WebSocket (`node:http` + `new WebSocket(ws:…)`), swaps global `WebSocket`. MCP-over-WS internals. |
| `codemode-api.test.ts` | C | createRoutes | `Layer.build(createRoutes(...))`; imports core `CodeModeApi/CodeModeTool/Permission/Tool` — send `opencode://` requests through the server's own router with server credential. CodeMode internals. |
| `config.test.ts` | A | startServer | Real-HTTP `fetch` against `startServer`; `opencode.json(c)` files on disk; `Schema.Array(Config.Entry)` decode is assertion-side only. |
| `cors.test.ts` | C | direct | Unit tests `isAllowedCorsOrigin/isAllowedRequestOrigin` from `../src/cors` (the PTY-origin half is exercised via the function, not a socket). |
| `defect-response.test.ts` | C | serveRoutes | `serveRoutes` plus reaches into `Context.get(server.context, Database.Service).db` and runs `PRAGMA max_page_count = 1` to force a real `SQLITE_FULL`; `Global.node.replace(tempGlobalLayer)`. DB-schema injection. |
| `env-secret.test.ts` | A | ServerFetch | Client over `ServerFetch.make` handler only; gate toggled via HTTP `experimental.config.update`. No injection. (Named; §3.) |
| `event-feed.test.ts` | C | direct | `EventFeed.make(bus.listen, …)` with core `Bus/Agent` services and Effect `Stream`; no HTTP server at all. |
| `fetch-option.test.ts` | C | createRoutes | `Layer.build(createRoutes(...))` with core location/MCP services and `echoMcpHandler` fixture; the *embedder-provided `fetch`* option is the behaviour under test. |
| `fetch.test.ts` | C | ServerFetch | Mostly HTTP via `ServerFetch.make`, but OAuth-callback tests inject `Effect.provideService(CallbackBindRetryDelay, 0)` (from `@opencode/core/plugin/provider/openai`) and stand up `node:http` callback servers. Mixed → C by priority. |
| `flag-channel.test.ts` | C | createEmbeddedRoutes | `Layer.build(createEmbeddedRoutes(...))`; replaces `Global`, `aiClient.replace(TestAI.layer(llm))`, `SessionRunnerModel`, `Image` layers; `provideService(Flag.Overrides)`. Full service-graph substitution. |
| `flag.test.ts` | C | ServerFetch | HTTP via `ServerFetch.make`, but every case injects behaviour with `Effect.provideService(Flag.Overrides, string)` — not reachable black-box (Rust reads env/config). Borderline A; classed C because the override *is* an input channel. |
| `fs.test.ts` | C | startServer | Range/HEAD/watch HTTP tests are A-shaped, but the first test configures a local MCP server subprocess (`fixture/mcp-starts.cjs`) in `opencode.json` and counts its spawns via a side file. Subprocess fixture → C. |
| `generate.test.ts` | C | ServerFetch | `ServerFetch.make(..., {overrides:[Generate.node.replace(fake)]})` with `makeLocationNode`/`Layer.effect` fake `Generate.Service`. |
| `handler-policy.test.ts` | C | direct | Imports `failedMessageDecode/missingSession` from `../src/handlers/session-error`, core `Session/SessionMessage`; pure Effect/Logger unit test. |
| `heap-dump.test.ts` | A | ServerFetch | `POST /api/debug/heap-dump` through `ServerFetch.make` handler; `Global.node.replace(Global.layerWith({config,log}))` is tmp-root plumbing only (exception 1). Upstream snapshot-file/auth assertions exceed the Rust stub — see §3. |
| `integration-policy.test.ts` | C | createRoutes | `Layer.build(createRoutes(...))` + `pluginsLoaded(context, dir)` from fixture; integration/provider policy enforced after plugin load. |
| `job.test.ts` | C | ServerFetch | Captures and replaces the real service: `makeGlobalNode({service: Job.Service, layer: Layer.effect(Job.Service, …Deferred…)})` passed as `overrides` — jobs only exist because the fake Job service registers them. |
| `machine-iroh.test.ts` | C | createRoutes, direct | Native Iroh binding (`loadBinding` from `@opencode/core/machine/iroh-binding`), core `Machines/Identity/Join/Link/Frames/KV`, `makeWorker` fixture, loopback Iroh endpoints. Transport is Iroh/QUIC, not WS. |
| `machine-link.test.ts` | C (+WS) | ServerProcess.start, createRoutes, direct | Imports `carrier/keepalive/upgrade/Watch` from `../src/handlers/machine` directly; core `Link/Machines/Identity` layers; `makeWorker` dials `Link.connect` over WS; `TestClock` (`it.effect`) + `ChildProcess` fixtures. |
| `machine-routes.test.ts` | C (+WS) | ServerProcess.start | Real server, but injects `Effect.provideService(Iroh.Testing, {offline:true, load: loadBinding})` and dials the machine link as `ws:` via core `Link/Join/Identity`. |
| `machine-workspace-routes.test.ts` | C | serveRoutes | `WorkspaceDriver.node.replace(WorkspaceDriver.registryNode({disk: memory-driver provider, broken: failing provider}))`; `Context.get(server.context, Workspace.Service)`. Fake workspace driver is the behaviour under test. |
| `mcp-route.test.ts` | A | startServer | Plain `fetch` DELETE/POST to `/api/experimental/mcp/{name}` asserting routing (404 long name / 403 app call). No MCP server is spawned in these tests. |
| `media.test.ts` | C | ServerFetch | HTTP via `ServerFetch.make`, but seeds orphan rows with raw `bun:sqlite` (`INSERT INTO blob/session_message …`) that no HTTP route can create. DB-schema seeding. |
| `message.test.ts` | A | ServerFetch | `OpenCode` client over `ServerFetch.make` handler; type-filter/pagination at the HTTP boundary. |
| `model.test.ts` | C | serveRoutes | Config declares a custom provider package `aisdk:@ai-sdk/openai-compatible`; test waits `server.pluginsLoaded(tmp)` and expects that provider's model listed/filtered. Provider-plugin loading is required. |
| `options.test.ts` | C | direct | `Schema.decodeUnknownOption(ServerOptions)` unit tests (port range, app metadata, cors, embedder `fetch`); no HTTP. Portable *logic*, but the upstream harness is a direct schema import. |
| `permission-duplicate-id.test.ts` | A | ServerFetch | Client/handler HTTP only. |
| `permission-saved.test.ts` | A | ServerFetch | Client/handler HTTP only; `Schema` used assertion-side. |
| `persistent-pty-handoff.test.ts` | C | direct | `makePersistentPtyHandoff` from `../src/handlers/persistent-pty-handoff`, core `PersistentPty`, `TestClock`. No HTTP. |
| `persistent-pty.test.ts` | C (+WS) | ServerProcess.start | Real WS `…/connect` sockets, a native PTY binary via `@opencode/pty` `binaryPath`, and one suite injects `fakeDaemon()` (core fixture) as the server's `pty:` implementation and asserts on its recorded ops. |
| `process.test.ts` | C (+WS/SSE) | ServerProcess.start | Starts server with a custom frontend-transform callback (`HttpServerRequest` handler injection), reads the `/api/event` SSE stream (`server.connected`, update events), and raw `node:net` HTTP for traversal smuggling. Transform callback → C; SSE/raw socket → also B. |
| `provider.test.ts` | C | createRoutes | `Layer.build(createRoutes(...))`; registers a provider via `Context.get(context, SdkPlugins.Service)` + `Plugin.define` from `@opencode/plugin/effect`. |
| `pty-socket.property.test.ts` | C | direct | Drives `runPtySocket` from `../src/handlers/pty-socket` with a fake Effect `Socket`; `fast-check` property test. No HTTP/WS wire. |
| `pty-socket.test.ts` | C | direct | Same direct handler with in-memory fake `Socket.make` + `Queue` backpressure. |
| `pty-transport.test.ts` | B | ServerProcess.start | Black-box: `OpenCode` PTY create/token over HTTP, then a real `WebSocket(/api/pty/{id}/connect)` asserting replay, text/binary, resize, reconnect, exit. No injected service. |
| `push-routes.test.ts` | A | ServerProcess.start | Real-HTTP `fetch` to `ServerProcess.start`; ECDH (`createECDH`) runs client-side only to mint keys. No WS/SSE/injection. (Named; §3.) |
| `remote-access.test.ts` | C | createRoutes | `Layer.build(createRoutes(...))`, then spoofs peer address with `Effect.updateService(HttpServerRequest… remoteAddress)` + `HttpEffect.toWebHandlerWith`; session token via direct `ServerAuth.issueSession`. |
| `request-site.test.ts` | C | startServer, direct | First test is black-box HTTP (`Sec-Fetch-*` headers); second calls `RequestSite.rejected({url,headers} as HttpServerRequest)` from `../src/request-site` directly. Mixed → C. |
| `request-tracing.test.ts` | C | direct, ServerProcess.start | Custom `Tracer.make` capturing `Tracer.NativeSpan`s around `withoutParentSpan` from `../src/request-tracing` + `HttpMiddleware.tracer`; assertions are on span parentage, not HTTP output. |
| `rpc-handler-errors.test.ts` | C | createEmbeddedRoutes | `createEmbeddedRoutes` + `SdkPlugins.Service` + `define` from `@opencode/plugin/effect/plugin`; registers RPC handlers via plugin API and calls them over HTTP. |
| `schema-error.test.ts` | C | ServerFetch | `Generate.node.replace(makeLocationNode(fake Generate.Service))` whose responses fail encoding on purpose. |
| `service-status.test.ts` | C | direct | `Status.make()` from `../src/service-status` state-machine unit tests (`it.effect`); no HTTP. |
| `session-admit-location.test.ts` | C | createEmbeddedRoutes | Core `App/Bus/Database/Watcher/ModelsDev/Session/SessionExecution` layer graph with replacements; embedded routes built directly. |
| `session-create.test.ts` | A | ServerFetch | HTTP create/read via handler; schema decode assertion-side. |
| `session-delete-interactions.test.ts` | A | ServerFetch | HTTP via `fixture/interactions.makeRequest` polling helper; no service injection. |
| `session-diff.test.ts` | C | ServerFetch | Replaces `SessionExecution` via `makeGlobalNode({layer: Layer.effect(…Service.of…)})` in `overrides`; core `Agent/Bus/Model/Provider/Session*` imports. |
| `session-form.test.ts` | A | ServerFetch | HTTP form lifecycle via handler. |
| `session-import.test.ts` | A | ServerFetch | Raw `handler(new Request(...))` POST/GET; `Session.Info` schema decode assertion-side. |
| `session-instances.test.ts` | C | createEmbeddedRoutes | 13 core imports (`App/Bus/Database/Instance/LocationServiceMap/ModelsDev/Form/Permission/…`), `TestAI`, `aiClient.replace(...)` layer substitution. |
| `session-move-interactions.test.ts` | A | ServerFetch | HTTP via `fixture/interactions` polling helper. |
| `session-shell.test.ts` | C | ServerFetch | `ServerFetch.makeWithContext(..., {overrides:[CrossSpawnSpawner.node.replace(unavailableSpawnerLayer), EnvironmentHost.node.replace(unavailableLayer)]})` — shim translates the replacement to `OPENCODE_RUST_NO_EXECUTION_PLANE=1` on the dedicated spawn; Rust owns the 503s (r48 reclassification, `docs/r48-session-diff-seam.md`). |
| `session-unarchive.test.ts` | A | ServerFetch | HTTP via handler/client. |
| `session-update.test.ts` | A | ServerFetch | HTTP via handler/client. |
| `shell-machine-cwd.test.ts` | A | serveRoutes | `serveRoutes(opts, [])` — explicitly no overrides; polls `POST/GET /api/shell` + `/output` over HTTP. `experimental.machines` is config-only here (unknown-machine cwd → 503, no link dialled). |
| `skill.test.ts` | A | serveRoutes | Skills on disk + `skills:` config; `server.pluginsLoaded()` is only a boot wait (no plugin package under test). HTTP list + file read. |
| `space-store.test.ts` | C | direct | Builds `Database/Bus/SpaceStore` via `LayerNode.compile`, `recordedSql()` statement recording, `Deferred` revision gates, `EventFeed.make` streams. No HTTP. |
| `space.test.ts` | B | ServerFetch | `ServerFetch` HTTP for space sync/write/subscribe **plus** SSE: opens `/api/event`, reads framed `data:` chunks via `getReader()`/`TextDecoderStream`, subscribes a space to a live stream across restarts. No injected service. |
| `sse-failure.test.ts` | C (+SSE) | direct | Builds its own `HttpApi/HttpApiGroup` app + mock `HttpClient` via `Layer.provide`, applies `schemaErrorLayer` from `../src/middleware/schema-error`; tests Effect stream-failure framing, not the real server's routes. |
| `usage.test.ts` | C | ServerFetch | `UsageLimits.node.replace(makeLocationNode({layer: Layer.succeed(UsageLimits.Service, .of({get}))}))` fake limits service. |
| `vcs.test.ts` | C | startServer, serveRoutes, ServerFetch | Mixed harnesses plus `SdkPlugins.node.replace(Plugin.Service.of(fake VCS provider))`, `pluginsLoaded()`, `initGit`/`$` git subprocess fixtures. Fake provider registration → C. |
| `video-generate.test.ts` | C | ServerFetch | `Generate.node.replace(makeLocationNode(fake))` + `Global` replace; background video job/blob behaviour comes from the fake `Generate.Service`. |
| `voice.test.ts` | C | ServerFetch | `Voice.node.replace(makeLocationNode(Layer.succeed(Voice.Service.of(fake))))` in overrides. |
| `workerd-machine-link.test.ts` | C (+WS) | ServerWorkerd, direct | `ServerWorkerd.create` + `WorkerdMachineLink` over an in-memory `WebSocketPair` server half; core `Machines/Identity/Database/Noise/Frames` via `AppNodeBuilder`; `makeWorker` dials with `Link.connect`. |
| `workerd.test.ts` | C | ServerWorkerd | `ServerWorkerd.create({storage: makeDurableObjectStorage()})`; replacement graph over ~24 core services (Machine/Iroh/Link/Noise/Pty/Vcs/Workspace/Worktree/Image…), `TestClock`, `ChildProcessSpawner`. |
| `worktree.test.ts` | C | startServer | `git` via Bun `$` + `initRepo` fixtures, and config declares plugin packages `fixture/worktree-plugin` / `fixture/worktree-delegate` whose canonical strategies are under test. |

## 2. Harness inventory (what the upstream files actually use)

Counts below are files using each harness (files may use several).

| harness | shape |
|---|---|
| `ServerFetch.make` (`../src/fetch`) | In-process fetch handler; most session/experimental HTTP tests. Overrides `[]` = A; `overrides:[*.node.replace(...)]` = C. |
| `serveRoutes` (`fixture/routes`) | Returns `{context, handler, fetch, pluginsLoaded}`. Reaching into `context` (`Database.Service`, `Workspace.Service`) or passing behaviour overrides → C; plain `fetch` → A. |
| `startServer` (`fixture/server`) | Upstream: `ServerProcess.start` on a socket, returns `{base, headers}`. Plain `fetch(base…)` → A (unless config spawns MCP/plugin processes → C). |
| `ServerProcess.start` (direct) | Real socket, port 0, password/cors options, optional custom transform callback. Plain → A (`push-routes`) or B (`pty-transport`); transform callback / `Iroh.Testing` provideService → C. |
| `createRoutes` / `createEmbeddedRoutes` | `Layer.build(...)` in-process, `Context.get(context, HttpRouter)` → web handler. Always paired with service-layer surgery in this corpus → C. |
| Direct imports | `../src/handlers/*`, `../src/{auth,cors,options,service-status,request-site,request-tracing,event-feed,space-store,workerd*}`, `@opencode/core/*` services, `Schema.decode…(ServerOptions)`. → C. |

## 3. Named experimental files vs current Rust stubs

Rust stubs live in `src/routes_misc.rs`: `accept_list` =
`{location:{directory}, data:[]}` (l.629–631) and `accept_empty` =
`{location:{directory}, data:{}}` (l.626–628), wired at l.692–703.
Active tests in `tests/official_experimental.rs` pin **only** these
already-returned shapes (fresh server, empty state); everything beyond
them is `#[ignore]`d with a citation.

| upstream file | class | Rust stub today | active in `official_experimental.rs`? |
|---|---|---|---|
| env-secret | A | `GET /api/experimental/secret` → `accept_list` (l.699), ungated | **Active:** GET list = 200, `data:[]`, `location.directory` = server dir, no secret material. Diverges: upstream gate `ForbiddenError` when `env_secrets` off (`env-secret.test.ts:44-47`) and spec shape is `{data:[Summary]}` with **no** `location`. PUT/DELETE return `accept_empty`, not `EnvSecret.Summary`/204 — ignored. |
| automation | A | `GET /api/experimental/automation` → `accept_list` (l.693) | **Active:** GET list = 200, `data:[]`, `location`. Diverges: upstream `{data:[Automation.Info]}` no `location`, 403 when `automations` off, create/pause/resume/run + scheduler semantics (`automation.test.ts:58-98,210-308`) — ignored. POST returns `accept_empty`, not `Automation.Info`. |
| heap-dump | A | `POST /api/debug/heap-dump` → `accept_empty` (l.703) | **Active (stub characterization):** POST = 200, `{location, data:{}}`, and explicitly **no** `path`/`pid`/`memory` keys. Diverges from upstream `heap-dump.test.ts:48-59`: 401 unauthenticated, 400 `InvalidRequestError` for relative `?directory=`, 200 `{path,pid,memory}` with a private snapshot file written under the log dir — snapshot/auth/file assertions ignored. |
| push-routes | A | Only `PUT /api/experimental/push/settings` → `accept_empty` (l.700); device/session push routes are not routed at all | **Active:** PUT settings = 200, `{location, data:{}}` (body ignored). Diverges: upstream echoes `{data:{paused,until}}` (`push-routes.test.ts:122-127`) and persists settings/sessions/devices; register/list/remove-device and session-bell CRUD (`:57-154`) — ignored. |
| job | C | `GET /api/experimental/job` → `accept_list` (l.696) | Ignored: upstream needs injected `Job.Service` to have any jobs to list (`job.test.ts:29-48`); empty-list stub shape alone would falsely imply C-class behaviour is covered. |
| artifact | C | `GET/POST /api/experimental/artifacts`, `GET …/providers` → `accept_list` (l.694–695) | Ignored: plugin-backed providers + `pluginsLoaded` (`artifact.test.ts:29-111`); also spec list shape is `{location,data}` so the stub list coincidentally matches an *empty* server — still not active, file is C. |
| browser-tunnel | C (+WS) | `GET /api/experimental/browser/tunnel` not routed (no WS upgrade handler) | Ignored: browser plugin RPC + tunnel ticket/WS/`StreamWire` (`browser-tunnel.test.ts:1-21,72-200`). |
| `machine-*.test.ts` (4 files) | C | `GET/POST /api/experimental/machine` → `accept_list`/`accept_empty`, `GET …/machine/link` → `accept_empty` (l.697–698) | Ignored: Iroh binding, `Link` WS dial, fake workers/drivers (see table). Machine *file* ticket/read/list routes are not routed. |
| options | C | n/a (no HTTP) | Ignored: direct `Schema.decodeUnknownOption(ServerOptions)` (`options.test.ts:5-42`). |
| request-tracing | C | n/a | Ignored: Effect `Tracer`/`NativeSpan` parentage (`request-tracing.test.ts:8-50`). |
| space | B | No `/api/experimental/space/*` routes; `/api/event` SSE exists in `src/main.rs` but space subscribe/sync semantics do not | Ignored: needs SSE stream + space store across restart (`space.test.ts:21-45,47+`). |
| space-store | C | n/a (no store) | Ignored: direct `SpaceStore`/`Bus`/`Database` layer graph + recorded SQL (`space-store.test.ts:18-48`). |
| `workerd.test.ts`, `workerd-machine-link.test.ts` | C | n/a (no workerd profile) | Ignored: Durable Object storage / `WebSocketPair` machine link (`workerd.test.ts:44-49`, `workerd-machine-link.test.ts:39-42`). |

## 4. Named-17 summary

A (4): `automation`, `env-secret`, `heap-dump`, `push-routes`.
B (1): `space`.
C (12): `artifact`, `browser-tunnel` (+WS/SSE), `job`, `machine-iroh`,
`machine-link` (+WS), `machine-routes` (+WS), `machine-workspace-routes`,
`options`, `request-tracing`, `space-store`, `workerd`,
`workerd-machine-link` (+WS).

## 5. Fixture files (not tests, for completeness)

| file | role |
|---|---|
| `fixture/interactions.ts` | `makeRequest(handler)` HTTP polling helpers (`waitForAskPermission`, `untilEmpty`) used by A-class interaction tests. |
| `fixture/routes.ts` | `serveRoutes` + `pluginsLoaded` (local copy RUST-SHIMMED, see caveat above). |
| `fixture/server.ts` | `startServer` (local copy RUST-SHIMMED). |
| `fixture/mcp-starts.cjs` | Stdio MCP echo server that appends its pid per start; used by `fs.test.ts` (→ C). |
| `fixture/worktree-plugin/index.ts` | `Plugin.define` worktree strategy (`git worktree add`) used by `worktree.test.ts` (→ C). |
| `fixture/worktree-delegate/index.ts` | `Plugin.define` delegating to another project's worktree create (→ C). |

## 6. Verification

Classification was derived from the files listed in §1 (imports +
harness scan), cross-checked against `src/routes_misc.rs:626-703` for
stub shapes and `docs/spec/openapi.json` for upstream envelopes.
Per task memory, **no `cargo` and no `bun install` were run**; the Rust
test file was written std-only (port **14219**, mirroring
`tests/conformance.rs` raw-`TcpStream` harness) and is uncompiled —
first `cargo test --test official_experimental` run by the integrator
is the compile check.

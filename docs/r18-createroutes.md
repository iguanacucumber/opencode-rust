# R18-C — the 31 NOT-RUN C files by entrypoint, and the `routes.ts` shim ceiling

Round 18, subagent C. **Docs only: this file is the only file owned or
changed.** No code edits, no tests run. The inventory is the 31
`Runner=NOT-RUN` rows of the worktree's `scripts/official-full.sh`
(`:60-130`), cross-checked against the upstream tests at
`/tmp/opencode/upstream/packages/server/test/*.test.ts`.

Ledger note before anything else: the committed `HEAD` (`cb5f860`)
script still says **35** NOT-RUN. The worktree script says **31** because
`artifact`, `job`, `session-shell` and `voice` moved to
`scripts/upstream-c.sh` FILES. The 31 are reproduced exactly by:

```sh
bash scripts/official-full.sh | grep -E '\| C \| NOT-RUN'
```

This is the runner ledger, not the strict C ledger: r17's
**4 Yes / 8 Partial / 37 No** (49 C files) is a different count, and this
doc does not recount it. `integration-policy.test.ts` is the known 12th
`createRoutes` importer, but it is in `upstream-b.sh` FILES (a vacuous
run), so it is outside the 31.

## 0. One-screen answer

- **31 = (a) 9 + (b) 3 + (c) 10 + (d) 9.**
  - (a) `createRoutes` / `createEmbeddedRoutes`: `client-mcp`,
    `codemode-api`, `fetch-option`, `flag-channel`, `provider`,
    `remote-access`, `rpc-handler-errors`, `session-admit-location`,
    `session-instances`.
  - (b) already-shimmed entrypoint (`ServerFetch` / `serveRoutes`):
    `defect-response`, `machine-workspace-routes`, `schema-error`.
  - (c) direct unit, no route layer: `auth`, `event-feed`,
    `handler-policy`, `options`, `persistent-pty-handoff`, `pty-socket`,
    `pty-socket.property`, `request-tracing`, `service-status`,
    `space-store`.
  - (d) workerd / Iroh / other transport: `browser-tunnel`,
    `machine-iroh`, `machine-link`, `machine-routes`, `persistent-pty`,
    `process`, `sse-failure`, `workerd-machine-link`, `workerd`.
- Group (a) is the only set a `routes.ts` shim can even boot. **Six of
  the nine pass no `LayerNode.Replacements` at all**: `client-mcp`,
  `codemode-api`, `fetch-option`, `provider`, `remote-access`,
  `rpc-handler-errors`.
- **A `routes.ts` shim alone honestly unlocks exactly one file:
  `codemode-api`.** No overrides, no WS, all SUT requests HTTP, and Rust
  already serves the same surface: `POST /api/codemode/fetch`
  (`src/routes_misc.rs:12560,12639`), including the
  `/api/session/current` rewrite (`:12579`), with the ported tuple green
  (`tests/official_mcp.rs:1490-1560`).
- Rank with a small Rust seam beyond the shim: **1 `codemode-api`,
  2 `remote-access`, 3 `provider`, 4 `rpc-handler-errors`, then
  5 `fetch-option` (green but vacuous — the shim would be the SUT).**
  #6-9 are not unlockable by `routes.ts`: three carry untranslatable
  Layer overrides, one needs WS upgrades plus Location lifecycle.
- Two files that *do* import `createRoutes` are counted in (d), not (a):
  `machine-iroh` (`:25`) and `machine-link` (`:43`). Their boot is
  replaceable; their assertions are Iroh/QUIC and `TestClock`/WS
  respectively, so a `routes.ts` shim does not cover them.

## 1. Method

- **Rows**: `scripts/official-full.sh:60-130`; the 31 NOT-RUN rows are
  the ones with `|C|NOT-RUN|`. Groups are by the *first* import that
  boots the SUT, not by class.
- **(a)**: imports `createRoutes` or `createEmbeddedRoutes` from
  `../src/routes` (`src/routes.ts:138,152` upstream).
- **(b)**: primary entrypoint is an already-shimmed facade —
  `ServerFetch` from `../src/fetch` or `serveRoutes` from
  `test/fixture/routes` (the fixture imports `rustForwardTo` /
  `spawnDedicatedRust` from the same modified `fetch.ts`).
- **(c)**: imports only the unit under test from `../src/...` or
  `@opencode/server/...`; no HTTP route layer.
- **(d)**: workerd, Iroh, native PTY/WS, own `HttpApi`, or
  `ServerProcess.start` with a transform/daemon injection.
- **"Extra Context services"** = `Context.get`, `yield* X.Service`,
  `X.Service.use`, `Effect.serviceOption`, or a layer pulled out of
  `LocationServiceMap`.
- **"Layer overrides"** = the `LayerNode.Replacements` argument
  (`.node.replace(...)` / `.replace(...)`) or an
  `Effect.provideService` wrapped around `Layer.build`. The existing
  fixture already states the rule: `overrides` is opaque and "stays
  untranslated" (`test/fixture/routes.ts:36-37`). A `routes.ts` shim
  inherits that limitation.
- **"Shim-unlockable"** means the test's asserted behaviour can be
  served by Rust through a replacement `createRoutes` Layer. A shim that
  *implements* the asserted behaviour itself is called out as vacuous.

## 2. Inventory — all 31, by entrypoint

| # | File | Group | Entrypoint import (`:N` = that same file) | Why still NOT-RUN |
|---:|---|---|---|---|
| 1 | `auth.test.ts` | c | `ServerAuth` `:2` | Direct token/session/file-ticket unit; no HTTP surface mints or verifies these. |
| 2 | `browser-tunnel.test.ts` | d | `ServerProcess` `:21`, boot `:72` | Needs plugin `opencode.browser` (`:97`), `Browser.Definition` RPC, `StreamWire` WS frames (`:181-198`). |
| 3 | `client-mcp.test.ts` | a | `createRoutes` `:19`, build `:30` | MCP-over-WS host (`:70`, `:293`), `LocationLifecycle` state (`:190,203`), `ServerProcess.start` `:323`. |
| 4 | `codemode-api.test.ts` | a | `createRoutes` `:19`, build `:26` | In-process `CodeModeApi.Service` (`:56`) + `opencode://` self-router; no TS graph in a plain forwarder. |
| 5 | `defect-response.test.ts` | b | `serveRoutes` `:10`, build `:16` | Fixture context has no `Database.Service`, so `Context.get(...).db` `:25` dies; PRAGMA/TEMP seeding `:55,72,94` is in the TS DB. |
| 6 | `event-feed.test.ts` | c | `EventFeed` `:9`, `EventFeed.make` `:51` | Direct Effect-stream unit with core `Bus`/`Agent`; no HTTP server. |
| 7 | `fetch-option.test.ts` | a | `createRoutes` `:11`, build `:35` | The embedder-provided `fetch` (`:20-33`) is the SUT; `.invalid` hosts (`:17-18`) only it can answer. |
| 8 | `flag-channel.test.ts` | a | `createEmbeddedRoutes` `:27`, build `:50` | Four Layer replacements (`:59-69`) plus `Flag.Overrides` `:108`; asserts Session/DB state (`:73-105`). |
| 9 | `handler-policy.test.ts` | c | `../src/handlers/session-error` `:6` | Pure Effect/Logger unit of `failedMessageDecode`/`missingSession`; no HTTP. |
| 10 | `machine-iroh.test.ts` | d | `createRoutes` `:25`, but `iroh-binding` `:11` + `Iroh.Testing` `:145` | Native Iroh endpoint, QUIC carrier, `makeWorker`; `Machines/Identity/Database/KV` reads (`:160,311,337-338`). |
| 11 | `machine-link.test.ts` | d | `createRoutes`/`createEmbeddedRoutes` `:43`, but `handlers/machine` `:41` + `ServerProcess` `:42` | `TestClock` throughout (`:33`, `:679+`), WS `NodeWS` dials (`:365,818+`), `Global` replacement `:102`. |
| 12 | `machine-routes.test.ts` | d | `ServerProcess.start` `:36`; one `serveRoutes` `:710` | `Iroh.Testing` offline binding `:45`; `ServerAuth` direct `:24,657-665`. |
| 13 | `machine-workspace-routes.test.ts` | b | `serveRoutes` `:9,31` | `WorkspaceDriver.node.replace` `:44` never reaches Rust; fixture context has no `Workspace.Service`, so `:52` dies. |
| 14 | `options.test.ts` | c | `@opencode/server/options` `:2` | Direct `Schema.decodeUnknownOption(ServerOptions)` unit. |
| 15 | `persistent-pty-handoff.test.ts` | c | `../src/handlers/persistent-pty-handoff` `:7` | Direct `makePersistentPtyHandoff` + core `PersistentPty` + `TestClock`; no HTTP. |
| 16 | `persistent-pty.test.ts` | d | `ServerProcess` `:14,29` | Unshimmed `ServerProcess.start` ×10; `fakeDaemon()` `:218-225`; native `@opencode/pty` `:6,21`. |
| 17 | `process.test.ts` | d | `ServerProcess` `:7,12` | Frontend-transform callback is the SUT (`:21-28`); `ServerAuth` direct `:6`; raw `node:net` smuggling. |
| 18 | `provider.test.ts` | a | `createRoutes` `:8`, build `:17` | Slow-plugin activation gate via `SdkPlugins.Service` (`:40,46-53`); Rust lists config providers immediately. |
| 19 | `pty-socket.property.test.ts` | c | `../src/handlers/pty-socket` `:5` | Direct `runPtySocket` over a fake Effect `Socket`; `fast-check` property. |
| 20 | `pty-socket.test.ts` | c | `../src/handlers/pty-socket` `:5` | Same direct handler with in-memory `Socket` + `Queue`. |
| 21 | `remote-access.test.ts` | a | `createRoutes` `:8`, build `:19` | Peer spoof via `HttpServerRequest.updateService` (`:33-35`) + direct `ServerAuth.issueSession` (`:15`); third test `ServerProcess.start` `:85`. |
| 22 | `request-tracing.test.ts` | c | `../src/request-tracing` `:6` + `ServerProcess` `:5` | Asserts Effect `Tracer`/`NativeSpan` parentage, not HTTP output. |
| 23 | `rpc-handler-errors.test.ts` | a | `createEmbeddedRoutes` `:9`, build `:32` | Registers `Broken` via `SdkPlugins.Service` (`:40,46-51`); Rust has no plugin RPC registry. |
| 24 | `schema-error.test.ts` | b | `ServerFetch` `:7`, make `:32` | Fake `Generate.text` returns `42` (`:10-23,39`) to force a response-encoding failure; shim discards overrides. |
| 25 | `service-status.test.ts` | c | `Status` `:4` | Direct `Status.make()` state-machine unit. |
| 26 | `session-admit-location.test.ts` | a | `createEmbeddedRoutes` `:20`, build `:43` | Seven replacements (`:34-41`); direct `sessions.create`/`inbox` (`:63-64,90`) and `locations.keys`. |
| 27 | `session-instances.test.ts` | a | `createEmbeddedRoutes` `:32`, build `:168` | Nine-plus replacements including `Instance.node.replace` (`:74,159-161`); direct Session/Instance/LocationServiceMap (`:171-173`). |
| 28 | `space-store.test.ts` | c | `../src/space-store` `:12` + `../src/event-feed` `:13` | Direct `LayerNode.compile`, `recordedSql`, `Deferred` gates; no HTTP. |
| 29 | `sse-failure.test.ts` | d | own `HttpApi` `:9,15-32` + `schemaErrorLayer` `:11` | Builds its own app and mock `HttpClient`; not the real server's routes. |
| 30 | `workerd-machine-link.test.ts` | d | `ServerWorkerd` `:36` + `ServerFetch` `:6,339` | `ServerWorkerd` + `WorkerdMachineLink` over in-memory `WebSocketPair`; `makeWorker` `Link.connect`. |
| 31 | `workerd.test.ts` | d | `ServerWorkerd` `:37,44` + `ServerFetch.build` `:526` | DurableObject storage, ~24-service replacement graph, `TestClock` alarms. |

## 3. Group (a) — `createRoutes` / `createEmbeddedRoutes`

### 3.1 What a `routes.ts` shim has to return

Upstream `createRoutes(options, serviceURLs?, overrides?)`
(`src/routes.ts:138-144`) and `createEmbeddedRoutes(options, overrides?,
instances?)` (`:152-164`) both return the `Layer` built by `makeRoutes`
(`:166-286`): `AppNodeBuilder.build(applicationServices, ...)` (`:231-241`)
plus the `HttpApiBuilder.layer(Api, ...)` router (`:258-283`). The tests
take the built context and do one of:

- `Context.get(context, HttpRouter.HttpRouter).asHttpEffect().pipe(
  HttpEffect.toWebHandlerWith(context))` — `codemode-api:36`,
  `provider:51-53`, `remote-access:30-36`, `rpc-handler-errors:53-55`,
  `session-admit-location:48-50`, `session-instances:174-176`,
  `fetch-option:49-51`;
- `http.serve(Context.get(context, HttpRouter.HttpRouter).asHttpEffect())`
  on a test-owned `NodeHttpServer` — `client-mcp:44`;
- `Layer.build(createRoutes(...).pipe(Layer.provide(HttpServer.layerServices)))`
  or `provideMerge(NodeHttpServer.layerHttpServices)` — every file.

So a shim must export the same two functions and return a Layer that
provides **`HttpRouter.HttpRouter`**, not the fixture's plain
`{context, handler, fetch}` object. That is new code: the existing
`serveRoutes` (`test/fixture/routes.ts:32-40`) exposes a raw
`handler(request)` and never implements `asHttpEffect`. The shim also
has to provide every extra service the individual test reads (below).
`pluginsLoaded` is already a no-op in the fixture (`:17-22`), so
`rpc-handler-errors:56` costs nothing.

`Layer.provide(HttpServer.layerServices)` on a no-input shim Layer is
fine (unused inputs are allowed), so the tests' `.pipe(...)` need not be
changed. What the shim cannot synthesise is the real Effect service
graph; it can only put fakes in the context.

### 3.2 Per-file detail

| File (tests) | Layer overrides passed? | Extra Context services read (file:line) | Direct service setup/asserts | Shim verdict |
|---|---|---|---|---|
| `client-mcp` (6) | **No** | `HttpRouter:44`; `LocationServiceMap:186`; `LocationLifecycle:190,203`; `Mcp.Service:128,139,252`; `Tool.Service:118`; `McpTool.Service:116`; location layer from `LocationServiceMap.Service.get` `:47-48,61` | `Mcp.Tool.flush`/`Tool.list` `:112-119`; WS host `:70,293`; `ServerProcess.start:323` | Boot coverable, tests not: needs MCP-over-WS + Location lifecycle. |
| `codemode-api` (1) | **No** | `HttpRouter:36`; `LocationServiceMap:53`; `CodeModeApi:56`; `Permission.Service:55`; `Location.Service:57` | HTTP 401 `:37`, session create `:39-52`, then `CodeModeTool.create` `:58-83` over `opencode://` | **Only honest shim-only unlock.** |
| `fetch-option` (1) | **No** | `HttpRouter:49`; `Mcp.Service` via `LocationServiceMap.Service.get` `:69-73,89,94` | `options.fetch` is the SUT (`:20-33,45`); records `requested`/`methods` `:24-33` | Green only if the shim answers the embedder calls itself (vacuous). |
| `flag-channel` (2) | **Yes** — `Global`, `aiClient`, `SessionRunnerModel`, `Image` `:59-69`; `Flag.Overrides` `:108` | `Session.Service:73`; `LocationServiceMap:74`; `Database.Service:75`; `App.Service:76,85` | `sessions.create/prompt/wait` `:80-101`; `db.select(BlobTable/SessionMessageTable)` `:103-105` | Untranslatable: the session graph *is* the SUT. |
| `provider` (1) | **No** | `SdkPlugins.Service:40`; `HttpRouter:51` | `sdk.register(Plugin.define({effect: Deferred gate}))` `:46-53`; HTTP list/get asserts `:60-79` | Needs Rust activation gating; not shim-only. |
| `remote-access` (3) | **No** | `HttpRouter:30`; `HttpServerRequest` remote address `:33-35` | `ServerAuth.issueSession:15`; HTTP pair/info asserts; `ServerProcess.start:85` | Needs Rust remote-access middleware + token parity. |
| `rpc-handler-errors` (2) | **No** | `SdkPlugins.Service:40`; `HttpRouter:53` | `sdk.register(define(ctx.rpc.register(Broken)))` `:46-51`; `pluginsLoaded:56`; HTTP 500 asserts `:65-73` | Needs a plugin RPC registry; structural. |
| `session-admit-location` (1) | **Yes** — 7 replacements `:34-41` | `Session.Service:46`; `LocationServiceMap:47`; `HttpRouter:48` | `sessions.create` `:63-64`; `locations.keys`; `sessions.inbox` `:90` | Untranslatable: session/location graph is the SUT. |
| `session-instances` (1) | **Yes** — 9+ replacements `:61-76`, nested `Instance`/`LocationServiceMap` `:159-161` | `Session.Service:171`; `Instance.Service:172`; `LocationServiceMap:173`; `HttpRouter:174`; `Plugin.Service:213` | HTTP requests + plugin hooks/instance selector; `Form`/`Permission` inside plugins `:253-254,312-313,332-333` | Untranslatable: instance selection is the SUT. |

Notes that matter for the ranking:

- **No overrides does not mean no service reads.** `client-mcp`,
  `codemode-api`, `fetch-option`, `provider` and `remote-access` all
  read fabricated context services; only the *layer replacement list* is
  empty.
- **`flag-channel` never uses `HttpRouter`.** It builds
  `createEmbeddedRoutes` solely to obtain the service graph and then
  drives `Session.Service`/`Database.Service` directly (`:73-105`). A
  forwarding router cannot satisfy it even in principle.
- **`session-admit-location` / `session-instances`** likewise create
  sessions and read state through the Effect services, not through HTTP;
  their HTTP legs are secondary.
- `Flag.Overrides` is a translatable channel for the existing
  `serveRoutes` shim (`test/fixture/routes.ts:36-47`), but here it sits
  next to four untranslatable replacements, so it does not help.

### 3.3 Rank — easiest five a `routes.ts` shim could unlock

Criteria: (1) no untranslatable overrides, (2) no WS/TestClock/native
transport, (3) assertions reachable over HTTP, (4) Rust already serves
the asserted behaviour or needs only a bounded seam, (5) evidence is
Rust-served, not shim-served.

| Rank | File | Shim work | Remaining blocker after shim | Evidence quality | Effort |
|---:|---|---|---|---|---|
| **1** | `codemode-api` | Fake `HttpRouter` forwarding to Rust; fake `CodeModeApi.Service.fetch` that maps `opencode:///api/...` to Rust's `POST /api/codemode/fetch`; `LocationServiceMap` fake providing `Location.Service`+`Permission.Service` | None for the tuple; Rust route and rewrite exist (`src/routes_misc.rs:12560,12579,12639`; ported test `tests/official_mcp.rs:1490-1560`) | **Rust-served** | S |
| **2** | `remote-access` | Same forwarder; pass the test's `remoteAddress` to Rust as a trusted peer header | Rust applies the pair policy only to `/api/pair` and `/auth/connect` (`src/main.rs:73,80`); no `/api/info` remote gate, no peer plumbing, and Rust does not verify upstream's `<stamp>.<mac>` session tokens (`auth.ts:54-67`) — only pairing-store tokens (`src/pairing.rs:243`) | Rust-served after seam | M–L |
| **3** | `provider` | Forwarder + `SdkPlugins.Service` fake whose `register` runs the plugin effect to the `Deferred` gate | Rust must not list the configured `custom` provider until activation completes; today it lists config providers immediately (`tests/official_providers.rs:415-449`) | Rust-served after behavioural change | M–L |
| **4** | `rpc-handler-errors` | Forwarder + `SdkPlugins.Service` fake that invokes the RPC registration callback | Rust needs a plugin RPC registry; `rpc_call` always answers `rpc.unavailable` for unknown ids (`src/routes_misc.rs:8816-8826`), and both cases are ignored (`tests/official_mcp.rs:1611,1633`) | Rust-served after registry | L (structural, r16) |
| **5** | `fetch-option` | Shim can answer `/api/v2/config` and the remote MCP traffic itself, then forward the rest | No Rust embedder-fetch option exists; the shim would *be* the SUT | **Vacuous** (fails criterion 5) | S (green only) |
| 6 | `client-mcp` | Needs a 101/WS upgrade proxy, not an `asHttpEffect` bridge; plus `LocationServiceMap`/`LocationLifecycle` fakes | Rust serves token+WS (`src/routes_misc.rs:12651-12652`) but the shim cannot hand the test's WS upgrade to Rust | — | XL |
| 7 | `flag-channel` | Cannot translate four replacements; direct `Session`/`Database` asserts | Session/plugin graph is the SUT | — | — |
| 8 | `session-admit-location` | Cannot translate seven replacements; direct `Session.inbox` | Session graph is the SUT | — | — |
| 9 | `session-instances` | Cannot translate `Instance.node.replace`; direct `Instance`/`Session` reads | Instance selector is the SUT | — | — |

Bottom line: **one honest shim-only unlock (`codemode-api`), three that
need a bounded Rust seam (`remote-access`, `provider`,
`rpc-handler-errors`), and one vacuous green (`fetch-option`).** If the
bar is "Rust-served evidence", delete #5 and the honest ceiling of the
whole `routes.ts` line is four files, not nine.

"Not unlockable" in #6-9 means *not by a `routes.ts` shim*. In principle
a fake `Session`/`Instance` service could proxy each method to Rust HTTP
and manufacture the state the tests read, but then the fake service is
the SUT and the pass says nothing about Rust; that is a different
project (a service-level shim), not a router replacement.

### 3.4 The two createRoutes importers counted in (d)

- `machine-iroh.test.ts:25` imports `createRoutes`, and `:142-143`
  builds it, but every meaningful leg goes through
  `loadBinding`/`Iroh.Testing` (`:11,145`) and core `Machines`/`Link`
  services (`:160,311,337-338`). Replacing `createRoutes` only changes
  how the HTTP home is built; the Iroh carrier tests never touch it.
- `machine-link.test.ts:43` imports both constructors, and `home()`
  builds them (`:126-130`), but the file has 25 tests over `TestClock`
  (`:33,679+`), `NodeWS` dials (`:365,818+`), and direct
  `carrier/keepalive/upgrade/Watch` imports (`:41`); two tests also use
  `ServerProcess.start` (`:476,558`). The shim would boot the home but
  not satisfy one assertion about clock-triggered timeouts or WS frames.

## 4. Group (b) — already-shimmed entrypoint, still blocked

These are the files where "the shim already runs" is true and
insufficient. No `routes.ts` change helps; the blocker is the fixture
context or the untranslatable override.

| File | Entrypoint | Blocker (file:line) | Disposition |
|---|---|---|---|
| `defect-response` (3) | `serveRoutes` `:16` | Fixture context carries only `LocationServiceMap` (`test/fixture/routes.ts:193-194`), so `Context.get(server.context, Database.Service).db` `:25` throws before any HTTP. The seeded defects are TS-DB statements: `PRAGMA max_page_count = 1` `:55`, `CREATE TEMP TABLE session_v2` `:72,94`. Rust cannot be forced into SQLITE_FULL through the forwarded request. | Keep NOT-RUN; the Rust wire analogue is already ported (`tests/official_security.rs` `defect_500_unknown_error_shape`, per r17). |
| `machine-workspace-routes` (2) | `serveRoutes` `:9,31` | `WorkspaceDriver.node.replace(...)` `:44` is opaque; `Context.get(server.context, Workspace.Service)` `:52` throws on the fixture's context. Rust has only the disk-provider slice and says the memory/broken drivers stay C/ignored (`src/machine_workspace.rs:1-10`). | Keep NOT-RUN; needs a Rust workspace-driver registry, not a router. |
| `schema-error` (1) | `ServerFetch.make` `:7,32` | The overrides argument `{overrides:[Generate.node.replace(generate)]}` `:38-40` makes `Generate.text` return `42` (`:10-23`); the shim answers synthetically instead of reaching Rust (r14 §4.1: expected 500, received 200 at `:43`). | r14 measured **0/1**; keep NOT-RUN. |

## 5. Group (c) — direct unit, no route layer

No `createRoutes`/`ServerFetch`/`serveRoutes` can reach these SUTs. The
only honest dispositions are Rust-native unit ports (some already exist)
or deletion with a pointer.

| File | Direct import (file:line) | Unit under test | Note |
|---|---|---|---|
| `auth` | `@opencode/server/auth` `:2` | `ServerAuth.authorized/issueSession/verifySession/issueFileTicket` | Rust has pairing-token equivalents but not upstream's `<stamp>.<mac>` HMAC format. |
| `event-feed` | `../src/event-feed` `:9` | `EventFeed.make` over core `Bus`/`Agent` streams | r17 maps this to Rust-native stream units (`docs/r17-remaining.md:133-140`). |
| `handler-policy` | `../src/handlers/session-error` `:6` | `failedMessageDecode`/`missingSession` with Effect `Logger` | Pure handler policy; no wire shape. |
| `options` | `@opencode/server/options` `:2` | `Schema.decodeUnknownOption(ServerOptions)` | Rust has an options parser; r17 notes ported equivalents already flipped. |
| `persistent-pty-handoff` | `../src/handlers/persistent-pty-handoff` `:7` | `makePersistentPtyHandoff` + `TestClock` | Needs a Rust clock-control seam, not HTTP. |
| `pty-socket` | `../src/handlers/pty-socket` `:5` | `runPtySocket` with fake Effect `Socket`/`Queue` | Wire behaviour is `pty-transport`'s job (B-class, runs). |
| `pty-socket.property` | `../src/handlers/pty-socket` `:5` | `runPtySocket` under `fast-check` | Same. |
| `request-tracing` | `../src/request-tracing` `:6` + `ServerProcess` `:5` | `withoutParentSpan` + custom `Tracer.make` | Asserts span parentage; an HTTP test cannot observe it (r17 §3.4). |
| `service-status` | `../src/service-status` `:4` | `Status.make()` state machine | Ported Rust equivalent exists. |
| `space-store` | `../src/space-store` `:12` + `EventFeed` `:13` | `LayerNode.compile`, `recordedSql`, `Deferred` revision gates | HTTP surface is B-class `space.test.ts`; direct unit stays here. |

## 6. Group (d) — workerd, Iroh, native/other transport

| File | Bootstrap (file:line) | Why a `routes.ts` shim does not cover it |
|---|---|---|
| `browser-tunnel` (2) | `ServerProcess.start` `:21,72` | Waits for plugin `opencode.browser` in `/api/plugin` `:97`, RPCs `Browser.Definition` `:102`, drives `StreamWire` frames over a WS upgrade `:181-198`. |
| `machine-iroh` (12) | `createRoutes` `:25,142` + `Iroh.Testing` `:145` | Native `loadBinding` `:11`, loopback QUIC endpoints, `Machines`/`Link`/`Identity` (`:160,311`). |
| `machine-link` (25) | `createRoutes`/`createEmbeddedRoutes` `:43,126-130` | `TestClock` (`:33,679+`), `NodeWS` (`:365,818+`), direct `handlers/machine` `:41`, `ServerProcess.start` `:476,558`. |
| `machine-routes` (7) | `ServerProcess.start` `:36`; one `serveRoutes` `:710` | `Iroh.Testing` offline binding `:45`; direct `ServerAuth.issueFileTicket` `:657-665`. |
| `persistent-pty` | `ServerProcess.start` `:14,29` (×10) | `fakeDaemon()` `:218-225`; native `@opencode/pty` `:6,21`. |
| `process` (4) | `ServerProcess.start` `:7,12` | The frontend-transform callback is the SUT (`:21-28`); direct `ServerAuth` `:6`; raw `node:net` smuggling. |
| `sse-failure` (2) | own `HttpApi` `:9,15-32` | Tests Effect stream-failure framing with `schemaErrorLayer` `:29`; not the real server's routes. |
| `workerd-machine-link` | `ServerWorkerd` `:36` + `ServerFetch` `:339` | `WebSocketPair` server half, `WorkerdMachineLink`, `makeWorker` dials `Link.connect`. |
| `workerd` | `ServerWorkerd.create` `:37,44,73`; `ServerFetch.build` `:526` | DurableObject storage, ~24-service replacement graph (`ServerWorkerd.replacements` `:129,142,154`), `TestClock` alarms. |

## 7. Verification and open items

- **Count check**: the 31 rows come from
  `bash scripts/official-full.sh | grep -E '\| C \| NOT-RUN'` and match
  the brief. Group sums: 9 + 3 + 10 + 9 = 31. ✔
- **Reconciliation**: 49 C files − 18 distinct C files in the worktree
  runner FILES = 31. The 18 are `upstream-b` C files
  (`flag, fs, generate, integration-policy, usage, fetch, media, cors,
  request-site, session-diff, model`) plus `upstream-c`
  (`artifact, job, session-shell, vcs, video-generate, voice,
  worktree`). `space` and `pty-transport` are B-class in those lists.
- **Ledger warning**: this 31 is not the r17 strict `37 No`. The strict
  ledger counts Rust-served acceptance, not runner membership; three of
  the 18 runner C files are still strict No (`artifact`, `session-shell`,
  `voice`), while the eight C-partials have Rust-served legs but are not
  whole-file accepted.
- **No code or tests touched.** All line numbers are from the worktree
  files read this round: `scripts/official-full.sh` (worktree, 31 rows),
  `scripts/upstream-{b,c}.sh` FILES, the 31 upstream tests under
  `/tmp/opencode/upstream/packages/server/test/`, upstream
  `src/routes.ts` / `src/auth.ts` / `src/remote-access.ts` /
  `test/fixture/routes.ts`, and the local Rust evidence cited inline.
- **Open question for the routes owner**: whether a `routes.ts` shim
  should also implement the test-visible `server.context` keys
  (`LocationServiceMap`, `Sessions`, `Database`) as fakes, or refuse to
  boot those files. The fixture already fakes only `LocationServiceMap`
  (`test/fixture/routes.ts:193-194`), which is why `defect-response` and
  `machine-workspace-routes` crash before HTTP; `schema-error` instead
  runs but its fake `Generate` is answered synthetically. Whichever
  choice, it should be documented in the shim header, not inferred per
  test.

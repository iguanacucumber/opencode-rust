# R10 C-class refresh — post-r8/r9 HTTP-black-box runnability via shim (docs only)

Round 10, subagent 27/32. Scope owned: this file only. No code edits, no
tests run this round.

Scope: the **49 C-class files** in `docs/official-classification.md` §1
(`C = needs TS internals`, 49 of 69 `packages/server/test/*.test.ts`).
A/B files are excluded except where noted as context. Method: read-only
grep/read of every C file in `/tmp/opencode/upstream/packages/server/test`
(harness calls, imports, injection sites), cross-checked against the
*current* shim in that checkout and the latest measured runs
(`/tmp/tmp.flBgw1LWCd` B-run 21:56, `/tmp/tmp.9KdwgbdR7B` A-run 21:56;
`docs/upstream-shim.md` r9, `docs/r8-b-analysis.md`, `docs/r9-fetch-notes.md`,
`docs/r4-bc-feasibility.md`).

## Definitions

- **Runnable ≠ passing.** *Yes/Partial* means the suite (or the named
  subset) drives the Rust server only through a shimmed entry point, so a
  failure is a Rust-parity failure, not a harness failure. *No* means the
  SUT is TS execution itself (direct import, `createRoutes` TS server,
  unshimmed `ServerProcess.start` TS server, voided fake service, JS
  plugin, workerd/Iroh/TestClock) — Rust is never, or vacuously, under test.
- **Yes (full)** — every test in the file is HTTP-black-box via shim as-is.
- **Partial** — at least one whole test is genuinely black-box via shim
  as-is; the rest depend on a fake/direct/DB-seed assertion that the shim
  voids or cannot reproduce. File-level verdict stays "not fully runnable".
- **No** — no whole test is genuinely black-box against Rust as-is.
  Includes *vacuous runs*: files that execute under `bun` in
  `scripts/upstream-b.sh` but test TS code (`cors`, `integration-policy`).
  A green vacuous run is not evidence about Rust.

## Shim state post-r8/r9 (what actually landed, upstream-only)

Diff vs upstream HEAD: 3 files (`packages/server/src/fetch.ts`,
`test/fixture/routes.ts`, `test/fixture/server.ts`), +382/−35 on disk.

Landed and load-bearing here:

- **Dedicated spawn** (v2/r4, v3/r6): `ServerFetch.make`/`makeWithContext`
  and `serveRoutes` spawn a per-`config.directory` Rust process (fresh DB,
  probed port, Scope-stop); `startServer(directory)` does the same since
  r6. Spawn failure falls back to shared `RUST_TEST_URL`.
- **v5/r9 translations** (`fetch.ts` `makeWithContext`, `fixture/routes.ts`):
  `Effect.provideService(Flag.Overrides, string|undefined)` →
  child `OPENCODE_FLAGS` verbatim (`""` clears inherited env);
  `options.password` → `OPENCODE_RUST_PASSWORD` **with authenticated
  readiness probe** (r9 fix: pre-v5 probe got 401, burned 10s, silently
  fell back to the shared unauthenticated server);
  `options.app.channel` → `OPENCODE_RUST_CHANNEL`; `options.app.version`
  → `OPENCODE_RUST_VERSION` (Rust `src/main.rs` `info()` reads it);
  `options.cors` merged into materialized `opencode.json` **only on the
  no-`config.directory` branch** (`materializeConfigContent`).
  `config.content` likewise only materializes when no `directory` is set —
  with both set, `directory` wins and `content` is dropped (see `media`).
- `serveRoutes`: `context = Context.empty()`, `pluginsLoaded` no-op,
  behaviour `overrides` voided (opaque `LayerNode.Replacements`).

**Not landed** (still blockers, unchanged since r4/r8):

- `ServerProcess.start` (`src/process.ts`) is **unmodified upstream** —
  the r9 design (`docs/r9-fetch-notes.md` §3, env-gated `RUST_SHIM_PROCESS`)
  was explicitly *not applied*. Direct `ServerProcess.start` files boot
  the real TS server; Rust is never under test. (Contrast
  `fixture/server.ts:startServer`, which *is* shimmed and returns a real
  `127.0.0.1` base, so raw HTTP/WS against Rust is possible there.)
- `createRoutes`/`createEmbeddedRoutes` (`Layer.build` in-process) are
  unshimmed — the TS router is the SUT.
- Behaviour overrides (`*.node.replace(...)`, fake `Layer.succeed/effect`
  services) are opaque and voided; only the `Flag.Overrides` *string*
  channel above is translatable. Direct `../src/*` imports (other than
  the shimmed `../src/fetch`), `Context.get(server.context, …)`,
  `bun:sqlite` seeding, JS plugin execution, workerd, native Iroh,
  `TestClock`/`TestAI` remain TS-internal. WS upgrades through the
  fetch-forwarder are unsupported (real-socket `startServer` bypasses
  the forwarder).

Harness inventory over the 49 C files (grep; files may use several):
`ServerFetch.make/makeWithContext` 13, `serveRoutes` 6, `startServer` 4,
`ServerProcess.start` 8, `createRoutes/createEmbeddedRoutes` 12,
`ServerWorkerd` 2, `.node.replace` 20, `provideService` 12,
`Context.get` 18, direct `../src/*`/`@opencode/server/*` import
(excluding shimmed `../src/fetch`) 32.

## Headline counts

| Verdict | Count (of 49 C) | Files |
|---|---:|---|
| **Yes — fully HTTP-black-box via shim** | **3** | `fetch`, `flag`, `model` |
| **Partial — ≥1 whole test black-box, rest TS-internal** | **9** | `fs`, `generate`, `media`, `request-site`, `session-diff`, `usage`, `vcs`, `video-generate`, `worktree` |
| **No — TS internals / vacuous as-is** | **37** | table below |
| Total | **49** | |

**Newly runnable — read this carefully, three baselines:**

1. **Strict post-r8→r9 delta: 2 newly *fully* runnable** — `flag` and
   `fetch`. At r8 both were shim-structural failures (`flag` 4/1 sole fail
   = voided `Flag.Overrides`; `fetch` auth/CORS cases fell back to the
   shared server after the 10s unauthenticated-probe timeout). Shim v5
   (flag translation + auth-aware probe + CORS materialization + version
   forwarding) removes exactly those harness blockers. Measured after:
   `flag` **5/0**, `fetch` **7/7** (21:56 B-run; was 5/9 at r8) — remaining
   fails are Rust parity (loc-gates, session view/pending, preflight
   contract, OAuth bind), not shim.
2. **Cumulative vs official C: 3 full + 9 partial = 12** files are now at
   least partially HTTP-black-box runnable. `model` (full) was already
   runnable since r3/v2 (1/0, confirmed r4/r9/latest) — not new post-r8.
   `fs`/`request-site` partial status predates r9 (v3 dedicated
   `startServer`, r6); r9's probe fix makes their password-authenticated
   dedicated spawns actually stick instead of falling back shared.
3. **Vs `docs/r4-bc-feasibility.md` Y-set (11 C files, assuming H1+H2 +
   test rewrites):** 9 are Yes/Partial now (`fetch`, `flag`, `fs`,
   `generate`, `media`, `model`, `request-site`, `session-diff`,
   `usage`); **2 flipped to No as-is** — `cors` and
   `integration-policy` — because the assumed rewrites (HTTP-preflight
   rewrite; `createRoutes`→`serveRoutes` harness swap) never landed.
   The other 3 partials (`vcs`, `video-generate`, `worktree`) were
   file-level N in r4 with Y-shaped subtests; counted Partial here under
   the subtest rule above, still N at file level.

Latest measured context (21:56 runs, not run this round): B-run
**23 pass / 19 fail, 42 tests, 13 files** (r8 was 19/23);
A-run 42/2. Of the 11 C files in `upstream-b.sh`, fully passing:
`flag` 5/0, `model` 1/0 — and `cors` 2/0 *vacuously* (TS unit, see table).

## Table — all 49 C files (official-classification order)

Line refs are to the upstream test file unless noted. `†` = measured in
the latest B-run (21:56); unmarked partials are grep-based (never run).

| file | runnable? | blocker (evidence) |
|---|---|---|
| `artifact.test.ts` | **No** | `serveRoutes` transport only: writes a JS artifact plugin to disk (`ctx.experimental.artifact.transform` `:46`, `pluginsLoaded` `:102`), plugin-registered `s3` provider is the SUT, `Context.get(LocationServiceMap)` `:237`. Needs JS plugin runtime. |
| `auth.test.ts` | **No** | Direct unit: `ServerAuth.issueSession/verifySession/issueFileTicket` from `@opencode/server/auth` (`:5`); no HTTP surface mints/forges tokens. |
| `browser-tunnel.test.ts` | **No** | `ServerProcess.start` (unshimmed TS server `:89`+) + waits for plugin `opencode.browser` in `/api/plugin`, `Browser.Definition` RPC + `StreamWire` WS frames. Plugin + transport + unlanded process shim. |
| `client-mcp.test.ts` | **No** | `Layer.build(createRoutes(...))` `:30` + core `Location/Mcp/Session/Tool` services; recording MCP-over-WS host + global `WebSocket` swap. Service-graph driving is the SUT. |
| `codemode-api.test.ts` | **No** | `Layer.build(createRoutes)`; core `CodeModeApi/CodeModeTool` dispatched `opencode://` in-process from the built context. No HTTP-client equivalent. |
| `cors.test.ts` | **No** | Direct boolean unit `isAllowedCorsOrigin/isAllowedRequestOrigin` from `../src/cors` (`:2`, 24-line file). B-run 2/0† is **vacuous** (tests the TS function; Rust never spawned). r4-Y required an HTTP rewrite that never landed. (Shim v5 CORS materialization serves `fetch.test.ts`, not this file.) |
| `defect-response.test.ts` | **No** | `serveRoutes` + `Context.get(server.context, Database.Service).db` `:25` (shim context is empty → crashes pre-HTTP), `PRAGMA max_page_count`/per-connection TEMP shadow table, in-process `Logger` capture. |
| `event-feed.test.ts` | **No** | Direct `EventFeed.make(bus.listen, …)` from `../src/event-feed` with core `Bus/Agent`; Effect-stream lag/failure semantics, no HTTP server. |
| `fetch-option.test.ts` | **No** | `Layer.build(createRoutes)` + `echoMcpHandler` fixture; the embedder-provided `fetch` option is the SUT (`.invalid` hosts only it can answer). |
| `fetch.test.ts` | **Yes**† | `ServerFetch.make` ×12 only (`../src/fetch` is the shimmed entry). Post-v5: `password:"secret"` `:211`, custom `cors` `:280`, `app.version:"test-version"` `:16` all forwarded (+ auth-aware probe). OAuth tests occupy ports 1455/1457 with external `node:http` servers — black-box cross-process; injected `CallbackBindRetryDelay=0` `:175` is discarded but the 200ms default fits the 30s budget. Latest 7/7†: remaining fails Rust parity. |
| `flag-channel.test.ts` | **No** | `Layer.build(createEmbeddedRoutes)`; replaces `Global`, `aiClient.replace(TestAI.layer(llm))`, `SessionRunnerModel`, `Image`; `provideService(Flag.Overrides)`. Full service-graph substitution (its flag channel is not the translatable one — harness is `createEmbeddedRoutes`, not `make`). |
| `flag.test.ts` | **Yes**† | `ServerFetch.make` + the *only* injection is `Effect.provideService(Flag.Overrides, …)` `:26` — exactly the channel shim v5 translates to child `OPENCODE_FLAGS`; `app.channel` → env. Latest **5/0**† (was 4/1 shim-structural at r8). |
| `fs.test.ts` | **Partial**† | `startServer` (v3 dedicated, v5 auth probe). Tests 2/3/5 pure HTTP (latest: downloads+watch pass, Range/IMS test fails Rust-side†). Test 1 counts spawns of configured MCP subprocess `fixture/mcp-starts.cjs` — black-box observable, failure is Rust MCP-lifecycle parity. Test 4 counts `/proc/self/fd` of the *bun* process (`:391-405`) — invisible to a Rust child by construction. |
| `generate.test.ts` | **Partial**† | `ServerFetch.make`; test 2 (`:81+`) injection-free HTTP (passes†). Test 1's fake `Generate.node.replace(makeLocationNode(Layer.effect…))` `:12-60` is voided → Rust real handler 503s. r4-Y stub-provider rewrite never landed. |
| `handler-policy.test.ts` | **No** | Direct `failedMessageDecode/missingSession` from `../src/handlers/session-error` + Effect `Logger` unit test. |
| `integration-policy.test.ts` | **No** | `Layer.build(createRoutes)` `:12` + `Context.get(HttpRouter)` — the **TS server is the SUT**; B-run 0/1† is a TS-server result, Rust never involved. r4-Y harness swap to `serveRoutes` never landed. |
| `job.test.ts` | **No** | `ServerFetch.make` + `makeGlobalNode({service: Job.Service, layer: Layer.effect(…Deferred…)})` via `overrides` `:32-46`; jobs are created/completed by direct fake-service calls — the fake creates the entities under test. |
| `machine-iroh.test.ts` | **No** | `createRoutes` + native Iroh `loadBinding`, core `Machines/Identity/Join/Link/Frames/KV`, `makeWorker` fixture, loopback QUIC endpoints. |
| `machine-link.test.ts` | **No** | Direct `carrier/keepalive/upgrade/Watch` from `../src/handlers/machine`, `createRoutes`/`ServerProcess.start`, `TestClock` throughout, `makeWorker` dials `Link.connect`. |
| `machine-routes.test.ts` | **No** | `ServerProcess.start` + `Effect.provideService(Iroh.Testing, {offline, load: loadBinding})` `:45`, core `Link/Join/Identity` dialers. (One trailing `serveRoutes` file-ticket subtest is HTTP-shaped, but its `experimental.machines` config rides `config.content` under a set `directory` — dropped by the shim — and the file is Iroh-gated regardless.) |
| `machine-workspace-routes.test.ts` | **No** | `WorkspaceDriver.node.replace(memory + broken drivers)` `:44` + `Context.get(server.context, Workspace.Service)` `:52`. Fake driver registry is the SUT. |
| `media.test.ts` | **Partial**† | `ServerFetch.make` with `database.path` forwarded (dedicated Rust uses the same DB file). Two blockers: `serve()` sets both `config.directory` and `config.content` (`:65-70`) — shim drops `content`, so `experimental.media_blob` never reaches Rust that way; and orphan rows are seeded by raw `bun:sqlite` `INSERT INTO blob/session_message…` `:221-249,325` into the shared file (schema-coupled, not pure black-box). HTTP import/list paths do run; latest 0/2† on Rust media-ref parity, seeded-row asserts masked behind `:108`. |
| `model.test.ts` | **Yes**† | `serveRoutes` with `config.directory` (dedicated spawn); `pluginsLoaded()` `:32` is a boot-wait only — the `aisdk:@ai-sdk/openai-compatible` provider (`:17-22`) is config-interpreted by Rust, no JS executes. 1/0† measured r3→r4→r9→latest. (Already runnable pre-r8; not part of the post-r9 delta.) |
| `options.test.ts` | **No** | Direct `Schema.decodeUnknownOption(ServerOptions)` unit (`@opencode/server/options`); embedder options have no HTTP surface. |
| `persistent-pty-handoff.test.ts` | **No** | Direct `makePersistentPtyHandoff` from `../src/handlers/persistent-pty-handoff` + core `PersistentPty` + `TestClock`. No HTTP. |
| `persistent-pty.test.ts` | **No** | `ServerProcess.start` ×10 (unshimmed TS server), one suite injects `fakeDaemon()` as server `pty:` (`:218`) with recorded-op asserts, native `@opencode/pty` binary, real WS connect. Non-fake suites are B-shaped but blocked by the unlanded process shim. |
| `process.test.ts` | **No** | `ServerProcess.start` + frontend-transform callback (SUT for test 1), direct `ServerAuth` (`:6`), handle-driven `updateAvailable/updated` SSE, raw `node:net` smuggling asserts. No Rust equivalent for transform/handle API. |
| `provider.test.ts` | **No** | `Layer.build(createRoutes)`; slow plugin registered via `Context.get(SdkPlugins.Service)` + `Plugin.define` with a `Deferred` activation gate — catalog-snapshot-while-activating is the SUT. (Config-provider listing half is covered by `model`.) |
| `pty-socket.property.test.ts` | **No** | Direct `runPtySocket` from `../src/handlers/pty-socket` with fake Effect `Socket`; `fast-check` property test. Wire behaviour is `pty-transport`'s job. |
| `pty-socket.test.ts` | **No** | Same direct handler, in-memory fake `Socket.make` + `Queue` backpressure. |
| `remote-access.test.ts` | **No** | `Layer.build(createRoutes)` + `ServerProcess.start`; tokens via direct `ServerAuth.issueSession` `:13`, peer spoofed via `updateService(HttpServerRequest…remoteAddress)`. No HTTP surface fakes the peer address. |
| `request-site.test.ts` | **Partial**† | Test 1 black-box via `startServer` (v3/v5 dedicated; latest fails Rust-side on pair-connect 401†). Test 2 calls `RequestSite.rejected({url,headers} as HttpServerRequest)` directly `:75-82` — TS unit, passes vacuously. r4 raw-socket rewrite of test 2 never landed. |
| `request-tracing.test.ts` | **No** | `ServerProcess.start` + direct `withoutParentSpan` + custom `Tracer.make` capturing `NativeSpan` parentage. Assertions are on Effect span parentage, not HTTP output. |
| `rpc-handler-errors.test.ts` | **No** | `createEmbeddedRoutes` + `SdkPlugins.Service`/`define` plugin-RPC registration; defect non-leakage is the SUT. Rust RPC is a stub. |
| `schema-error.test.ts` | **No** | Single test; fake `Generate.text` returns `42` to force response-encoding failure (`Generate.node.replace` `:39`). The black-box request-decode assert is masked behind the fake-dependent first assert. |
| `service-status.test.ts` | **No** | Direct `Status.make()` state-machine unit from `../src/service-status`; no HTTP. |
| `session-admit-location.test.ts` | **No** | `Layer.build(createEmbeddedRoutes)` over core `App/Bus/Database/Watcher/ModelsDev/Session/SessionExecution` graph with replacements. |
| `session-diff.test.ts` | **Partial**† | All asserts HTTP via `ServerFetch.make`, but setup is a fake `SessionExecution` whose `wake()` publishes bus events (`:24-69`, `node.replace`+`makeGlobalNode`) — voided by shim. User message still arrives via the HTTP prompt call, so the suite executes to `:89`†, but the fake-created assistant step (`ids.assistant` found-but-non-user semantics `:90-94`) is not reproduced. Latest fail is Rust `from`-validation parity. |
| `session-instances.test.ts` | **No** | `createEmbeddedRoutes` + 13 core imports, `TestAI`, `aiClient.replace(...)`, instance-selector layer substitution. |
| `session-shell.test.ts` | **No** | `ServerFetch.makeWithContext` with `CrossSpawnSpawner.node.replace(unavailable)` + `EnvironmentHost.node.replace(unavailable)` `:13-14` — the asserted 503s exist only because the execution plane is replaced. |
| `space-store.test.ts` | **No** | Direct `SpaceStore`/`EventFeed` via `LayerNode.compile`, `recordedSql()` recording, `Deferred` gates, raw SQL tables. No HTTP (HTTP surface is B-class `space.test.ts`). |
| `sse-failure.test.ts` | **No** | Builds its own `HttpApi` app + mock `HttpClient` + `schemaErrorLayer` from `../src/middleware/schema-error`; tests Effect stream-failure framing, not the real server. |
| `usage.test.ts` | **Partial**† | `ServerFetch.make`; test 2 (signed-out → `data:null`) is genuine Rust behaviour and passes†. Tests 1/3 depend on fake `UsageLimits.node.replace(Layer.succeed(...))` `:27-34` (canned limits / `UnavailableError`) — voided, Rust returns `null`/200. r4 Go-stub-endpoint rewrite never landed. |
| `vcs.test.ts` | **Partial** | Git/Hg init tests are HTTP-shaped via `serveRoutes`/`startServer`/`ServerFetch.make` (`pluginsLoaded` no-op is a harmless boot-wait there; `initGit`/`$` fixtures are external). The 501/503 tests register fake providers via `SdkPlugins.node.replace` `:125,288` — plugin-registered VCS provider is the SUT for those. Never run via shim scripts. |
| `video-generate.test.ts` | **Partial** | Test 2 (blob upload/label/metadata CRUD `:129+`) is pure HTTP via the handler. Test 1 depends on fake `Generate.video` (instant-complete + canned MP4 `:16-51`, `node.replace`) — voided. |
| `voice.test.ts` | **No** | Single test; fake `Voice.node.replace(Layer.succeed(...))` `:87` supplies the model catalog + SDP/WS-token fabrication under assert. Realtime provider endpoints have no stubbable base URL. |
| `workerd-machine-link.test.ts` | **No** | `ServerWorkerd.create` + `WorkerdMachineLink` over in-memory `WebSocketPair`; core machine services via `AppNodeBuilder`, `makeWorker` dials `Link.connect`. (Token `ServerFetch` imports do not make it fetch-driven.) |
| `workerd.test.ts` | **No** | `ServerWorkerd.create({storage: makeDurableObjectStorage()})`; ~24-service replacement graph, `TestClock` alarms, `ChildProcessSpawner`. |
| `worktree.test.ts` | **Partial** | Non-plugin tests are HTTP via `startServer` (dedicated v3/v5) with external `git`/`$` fixtures — cross-process black-box. Tests 5/6 configure JS plugin packages `fixture/worktree-plugin`/`fixture/worktree-delegate` (`:180-181,257-259`) whose canonical strategies are the SUT. Never run via shim scripts. |

## Notes on the moved / borderline files

- **`flag` (C→Yes, the clean r9 win).** Its only C-class feature was the
  `Flag.Overrides` provideService; that channel is a plain string service,
  so v5 translates it losslessly. No test rewrite needed — unlike r4's
  sketch (env-before-`make`), the shim reads the Effect context itself.
- **`fetch` (C→Yes).** The file was always `ServerFetch.make`-only; what
  changed is that `password`/`cors`/`app.version` stopped being dropped
  *and* the readiness probe stopped falling back to shared. OAuth tests
  stay failure-prone, but on Rust parity (no bind/cancel/retry logic),
  not harness: occupier servers are external processes/ports, and the
  discarded `CallbackBindRetryDelay=0` only changes sleeps (200ms default
  × retries ≪ 30s test timeout).
- **`model` (C→Yes, pre-r8).** The original C tag rested on
  `pluginsLoaded` + a provider `package:` string. Post-shim evidence:
  `pluginsLoaded` is correctly a no-op boot-wait here and Rust interprets
  `aisdk:@ai-sdk/openai-compatible` config without executing JS — 1/0 in
  every run since r3. Contrast `provider`/`artifact`, where JS plugin
  *execution/activation* is the behaviour under test.
- **`cors` (r4-Y→No) and `integration-policy` (r4-Y→No).** Both are in
  `upstream-b.sh` and produce numbers (`cors` 2/0 "pass",
  `integration-policy` 0/1) that say nothing about Rust: a direct TS
  function and a TS `createRoutes` server respectively. Counting them
  runnable would inflate the B-run. They flip back to Yes only with the
  rewrites r4 sketched (preflight-HTTP rewrite; harness swap to
  `serveRoutes`) — neither landed in r8/r9, and neither is a shim change.
- **`fs`/`request-site` (Partial, ≤r6).** `startServer` dedication (v3)
  plus the v5 auth-probe fix means these now run against their own Rust
  process with upstream `secret` auth enforced. Remaining non-black-box
  residue is *inside* single tests (bun-process fd counting; direct
  `RequestSite.rejected` table), not harness-wide.
- **`generate`/`usage`/`session-diff` (Partial).** Each has ≥1 genuine
  black-box test, and each fake (`Generate`, `UsageLimits`,
  `SessionExecution`) is voided rather than crashing the file — so the
  suites execute end-to-end (B-run since r5) with failures that are
  fake-vs-real mismatches, *not* pure Rust parity. Do not "fix" these
  by deleting the fakes without replacing the setup (stub provider /
  stub usage endpoint / HTTP-created assistant step); that is the r4
  sketch, still unlanded.
- **`media` (Partial, lowest confidence).** Runnable-in-practice only
  because `make` forwards `database.path`, putting the seeded sqlite
  file and the Rust DB on the same file. Two independent blockers remain
  (content-under-directory drop; schema-coupled seeding), both masked
  today behind the earlier Rust media-ref failure.
- **`vcs`/`video-generate`/`worktree` (Partial, unmeasured).** Subtest
  splits are by inspection (grep above); they have never been in
  `upstream-a.sh`/`upstream-b.sh`. Adding them to a script would run
  the black-box subtests against Rust and the fake/plugin subtests
  vacuously — per-test accounting would be needed to read the result.
- **Excluded B-class context:** `space.test.ts` (B) rides the same v5
  password-probe fix — its anon-401 assert now passes and the latest
  fail moved to a duplicate-space assert (21:56). Warning on the other
  B file: `pty-transport.test.ts` boots via direct `ServerProcess.start`
  (`:21,139`, unshimmed), so its B-run 2/0† is likewise **vacuous**
  TS-server evidence, not a Rust pass — do not generalise it to the
  `ServerProcess.start` C files above, which remain unshimmed.

## Verification

- C list extracted from `docs/official-classification.md` §1 (49 rows)
  and cross-checked against `ls /tmp/opencode/upstream/packages/server/test/*.test.ts`
  (69 files; 49 C + 18 A + 2 B). Table order follows §1; count 3+9+37=49. ✔
- Per-file evidence from grep over all 49 files: `serveRoutes`,
  `ServerFetch.make/makeWithContext`, `startServer`,
  `ServerProcess.start`, `createRoutes/createEmbeddedRoutes`,
  `ServerWorkerd`, `.node.replace`, `provideService`, `Context.get`,
  direct `../src/*` / `@opencode/core/*` imports, `bun:sqlite`,
  `TestClock`/`TestAI`, plugin/workerd/Iroh markers (harness counts in
  §Shim state). Borderline files read in full or in the cited ranges
  (`model`, `flag`, `cors`, `session-diff`, `usage`, `generate`,
  `media`, `video-generate`, `schema-error`).
- Shim capabilities verified against the on-disk upstream diff
  (`fetch.ts` v5 spawn/env/probe/materialize code, `fixture/routes.ts`,
  `fixture/server.ts`; `src/process.ts` absent from the diff) and
  `docs/upstream-shim.md` r9 measurements (`flag` 4/1→5/0; `fetch`
  auth case 10041ms→55ms reaching the dedicated server).
- Latest run numbers read from `/tmp/tmp.flBgw1LWCd/results.tsv`
  (B-run 21:56: `flag` 5/0, `fs` 2/3, `fetch` 7/7, `media` 0/2,
  `request-site` 1/1, `session-diff` 0/1, `usage` 1/2, `model` 1/0,
  `cors` 2/0 vacuous, `integration-policy` 0/1 TS-server) — sums:
  23 pass + 19 fail = 42 tests, 13 files. ✔ No tests were run this round;
  verdicts for never-run partials (`vcs`, `video-generate`, `worktree`)
  are static-analysis judgments.

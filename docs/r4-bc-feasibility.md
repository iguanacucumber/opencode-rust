# R4 B/C feasibility — which blocked tests shim v2 can unlock

Round 4 subagent 13/24 (docs only). Scope owned: this file only.
Method: read-only greps of `/tmp/opencode/upstream/packages/server/test`
(69 `*.test.ts` on disk) + `docs/official-classification.md` (the A/B/C
source, 49 C + 2 B) + `docs/upstream-shim.md`; no `cargo`, no `bun install`,
no upstream test run. Line refs are to upstream test files unless noted.

## Definitions

- **Runnable ≠ passing.** *Y* means: after shim v2 + the small upstream-side
  patch sketched, the file executes end-to-end against a per-context Rust
  server with no TS code in the loop. Whether assertions then pass is Rust
  parity (route/provider owners); known Rust prerequisites are flagged † in
  the sketch. *N* means the system under test *is* TS/JS execution (Effect
  service graph, JS plugin runtime, workerd/Durable Objects, native Iroh,
  TestClock-precise internal state machines, TS-process-local state) and no
  HTTP/config/env/stub-server substitution preserves the assertions.
- **Effort** = upstream-side patch effort (shim fixture/`src/fetch.ts`/
  `src/process.ts` + test file), assuming the shared harness extensions
  below land once. Rust prerequisites (†) are not counted in effort.
  N rows: `—`.
- Verdict is per **file**: one fundamentally-blocked test makes the file N
  (partial coverage noted in the sketch where useful).

## Shim v2 assumed here

Landed (docs/upstream-shim.md §Round 4): `ServerFetch.make` + `serveRoutes`
spawn a dedicated Rust process per `config.directory` (fresh DB, free port,
`OPENCODE_RUST_DIRECTORY`, env spread from test process, Scope-stop);
`pluginsLoaded` is a no-op; `startServer` still points at the shared server;
`context` is empty; WS upgrades through the fetch forwarder are unsupported.

Two small shared extensions subagent 1 still needs (assumed for Y verdicts;
each is one fixture/`src/fetch.ts`/`src/process.ts` patch, reused below):

- **H1 — real-socket entry points.** `startServer` (fixture/server.ts) and
  `ServerProcess.start` (upstream `src/process.ts`, same patch pattern as
  the existing `src/fetch.ts` shim) spawn a dedicated Rust process and
  return its real `http://127.0.0.1:<port>` base/address (+ `ws:` derivable).
  Options map to child env: `password` → `OPENCODE_RUST_PASSWORD`
  (Rust reads it, `src/routes_misc.rs:3329`), `database.path` →
  `OPENCODE_RUST_DB` (reuse that file across restarts instead of mktemp).
- **H2 — options→spawn plumbing.** In `spawnDedicatedRust`: `app.channel`
  → channel env for the child; `config.content` → materialize as
  `<directory>/opencode.json` before spawn (only when the file is absent —
  test-written files win); `cors` → Rust config/env. Without H2,
  `config.content` callers silently lose their config (the move/delete
  discrepancy in upstream-shim.md).

## Counts

| class | Y | N | total |
|---|---:|---:|---:|
| B (needs WS/SSE) | 2 | 0 | 2 |
| C (needs TS internals) | 11 | 38 | 49 |
| **Total** | **13** | **38** | **51** |

Y (13): `cors`, `fetch`, `flag`, `fs`, `generate`, `integration-policy`,
`media`, `model`, `pty-transport` (B), `request-site`, `session-diff`,
`space` (B), `usage`.
Effort split among Y: S=2 (`flag`, `model`), M=11, L=0.

## Priority files (brief-named)

- **`flag.test.ts` — Y, S.** Only blocker is
  `Effect.provideService(Flag.Overrides, …)` (`:26`) + discarded
  `app.channel` (`:20-21`). Patch: helper sets
  `process.env.OPENCODE_FLAGS = input.overrides` before `make` (spawn env
  already spreads `process.env`) and H2 maps `app.channel` → child env;
  delete the `provideService`. †Rust prereq: real
  `/api/experimental/flag` (today `list_flags_out` stub `{}`,
  `src/routes_misc.rs:56`).
- **`fs.test.ts` (Range/watch) — Y, M.** Tests 2/3/5 are already black-box
  HTTP via `startServer` (`:101,314,425`); H1 makes `startServer` dedicated
  per test dir. Test 4 (`:375-414`) counts fds of the *test* process
  (`/proc/self/fd`, `:391-393`) — patch: drop the fd-count assertions (keep
  HEAD 200/length + abort-cancel), per docs/r3-fs-notes.md §3.5. Test 1
  (`:9-79`) additionally counts MCP subprocess spawns driven by config
  (`fixture/mcp-starts.cjs`, side-file count `:53-55,64,76`) — that is Rust
  MCP-lifecycle parity, not a harness blocker; file stays runnable, test 1
  passes only when Rust spawns/reuses configured local MCP servers. †Rust:
  fs handlers must honor `location[directory]` per request (today
  `confine(&s.directory, …)`, `src/routes_misc.rs:641,839`); Range/HEAD/watch
  handler itself already landed (`:837+`, watch route `:5234`).
- **`generate.test.ts` — Y, M.** Test 2 (unknown image/decision models 404,
  duplicate questions 400, `:81-113`) has no injection — already HTTP.
  Test 1's fake `Generate.Service` (`:12-39,60`) only echoes the resolved
  model as JSON text. Patch: point the global config `model` at a live
  provider whose endpoint is a test-local `node:http` stub returning that
  JSON as chat-completion text (stub echoes the `model` field it was called
  with, so base-vs-project precedence assertions keep their meaning);
  delete the `overrides` fake. †Rust prereq: a live provider for the stub —
  today only openrouter/go are registered live
  (`src/providers/mod.rs:434-444`); either honor `OPENROUTER_BASE_URL` stub
  with an `openrouter/…` model (assertions change provider name only) or
  register config-defined openai-compatible providers live.
- **`provider.test.ts` plugin case — N.** The slow plugin is registered
  in-process (`SdkPlugins.Service` via `Context.get`, `:40-50`
  `Plugin.define` + `Deferred` release gate); the assertions pin catalog
  *snapshot* semantics while that plugin is still activating (`:66-84`:
  `custom` absent, `GET /api/provider/custom` 404, reads must not block).
  Rust has no JS plugin runtime (plugin list is a stub,
  `src/routes_misc.rs:48`; RPC unavailable `:4776`), so no on-disk plugin
  fixture can hold activation open, and removing the gate deletes the SUT.
  Contrast `model.test.ts` — Y-S, already passing Round 3/4: its
  `aisdk:@ai-sdk/openai-compatible` config provider is *interpreted* by Rust
  config loading, no JS executes. Provider-case split: config-provider
  listing = solved (model); slow-activation gating = fundamental.
- **`mcp-route.test.ts`** — already A (excluded from this table); nothing
  to unlock beyond H1 parity. Round-3 shim run recorded it 0/2 on Rust
  parity (routing 404/403 shapes), not harness.

## Table (49 C + 2 B)

| file | blocker (evidence) | shim-v2 feasible? | effort |
|---|---|---|---|
| `artifact.test.ts` (C) | JS plugin written to disk (`package.json`+`index.js`, `ctx.experimental.artifact.transform`, `:29-46,81`), plugin-registered `s3` provider is SUT (`:110-111,195`); `Context.get(LocationServiceMap)` `:237` | **N** — needs JS plugin runtime; Rust executes no plugin JS | — |
| `auth.test.ts` (C) | Direct `ServerAuth.issueSession/verifySession/issueFileTicket` unit (`@opencode/server/auth`, `:5-77`); asserts token tamper/expiry-string forgery on self-minted tokens | **N** — no HTTP surface mints/forges session+file tokens with attacker-chosen expiry | — |
| `browser-tunnel.test.ts` (C+WS) | Plugin `opencode.browser` awaited in `/api/plugin` (`:97`), `Browser.Definition` RPC from `plugin-browser` pkg, `StreamWire` frames over WS (`:129-173`) | **N** — plugin JS + tunnel protocol; transport (H1) is not the blocker | — |
| `client-mcp.test.ts` (C+WS) | `Layer.build(createRoutes)` `:30`; direct `LocationServiceMap.contextEffect`/`LocationLifecycle` (`:186-203`); recording MCP-over-WS host + global `WebSocket` swap (`:163-179`) | **N** — service-graph driving is the SUT | — |
| `codemode-api.test.ts` (C) | `CodeModeApi.Service` from built context dispatched `opencode://` in-process (`:53-56`); `Layer.build` `:26` | **N** — CodeMode tool surface has no HTTP-client equivalent | — |
| `cors.test.ts` (C) | Direct `isAllowedCorsOrigin/isAllowedRequestOrigin` boolean table (`../src/cors`, `:4-24`, 25-line file) | **Y** — rewrite to HTTP: `Origin` preflight/simple requests assert `access-control-allow-origin`; PTY half via connect-token origin rejection. H2 plumbing for `cors` option. †Rust CORS allowlist parity | M |
| `defect-response.test.ts` (C) | `Context.get(Database.Service).db` `:25`; `CREATE TEMP TABLE session_v2` shadow `:72,94` (per-connection temp — impossible from a second process); in-process `Logger.make` capture `:91-99` | **N** — only test 1 (`PRAGMA max_page_count`, `:55`) is externally reproducible; 2/3 are connection/logger-internal | — |
| `event-feed.test.ts` (C) | `EventFeed.make(bus.listen,…)` Effect-stream unit (`../src/event-feed` `:9`); lag-capacity/encoding-failure subscriber semantics `:47-203` | **N** — internal stream-state SUT; HTTP SSE covers only frame encoding (1/8 tests) | — |
| `fetch-option.test.ts` (C) | Embedder-`fetch` option is SUT: `.invalid` hosts only the injected fetch can answer (`:13-34`); direct `Mcp.Service.use` via `LocationServiceMap` (`:69-95`) | **N** — stub-server rewrite changes SUT to outbound-URL config and needs HTTP tool routes; not a small patch (see Borderline) | — |
| `fetch.test.ts` (C) | Mostly HTTP (`ServerFetch.make`); OAuth tests inject `CallbackBindRetryDelay=0` (`:175`) + occupy ports 1455/1457 (`:130-168`); `password:"secret"` `:211` discarded by shim (Round-4 spot-check: 3 pass/11 fail, no hang) | **Y** — drop `provideService` (default delay is 200 ms×10, `core/.../openai.ts:25` — real timers fine); give each `make` a tmp `config.directory`; H1/H2 map `password`→env. Port-occupier servers stay valid cross-process. †Rust OAuth callback bind/fallback parity | M |
| `flag-channel.test.ts` (C) | Full graph replace: `TestAI.layer`, `SessionRunnerModel`, `Image` (`:59-69`); direct `Session/Database` (`:73-101`, asserts `BlobTable` rows) | **N** — patch is a rewrite (driver + DB assertions → HTTP), not small (see Borderline) | — |
| `flag.test.ts` (C) | `Effect.provideService(Flag.Overrides,…)` `:26`; `app.channel` discarded `:21` | **Y** — `OPENCODE_FLAGS` env + H2 channel env; drop `provideService`. †Rust flag endpoint (stub today) | S |
| `fs.test.ts` (C) | `startServer` shared-server isolation; test1 MCP-spawn counting `:53-76`; test4 test-process fd counting `:391-405` | **Y** — H1 dedicated `startServer`; drop fd assertions in test4. †Rust: honor `location[directory]` in fs handlers; MCP lifecycle for test1 | M |
| `generate.test.ts` (C) | Fake `Generate.Service` echo (`:12-39,60`); test2 already injection-free (`:81-113`) | **Y** — stub chat-completions provider via config/env (see Priority). †Rust live custom/OpenRouter-stub provider | M |
| `handler-policy.test.ts` (C) | Direct `failedMessageDecode/missingSession` + Effect `Logger` annotations (`../src/handlers/session-error`, `:8-44`) | **N** — handler-policy internals, no HTTP surface | — |
| `integration-policy.test.ts` (C) | `Layer.build(createRoutes)` `:12` + `Context.get(HttpRouter)` `:41`; policy itself is config-only (`config.content` policies `:21-37`) | **Y** — swap harness to `serveRoutes` (already used for `pluginsLoaded` `:62`, a boot-wait); H2 materializes `config.content`. All assertions HTTP (`/api/integration`, `/api/credential`, `/api/provider`). †Rust policy filtering parity | M |
| `job.test.ts` (C) | Fake `Job.Service` captured via `Deferred` (`:29-48`); jobs created/gated/completed via direct `jobs.start/background/wait/completeBackground` with synthetic ids (`:71-185`) | **N** — no HTTP route creates shell/subagent/image background jobs with those ids/kinds; rewrite + Rust job system = L (see Borderline) | — |
| `machine-iroh.test.ts` (C) | Native Iroh binding `loadBinding`, `Iroh.carrier/listen`, loopback QUIC endpoints (`:37,145,174,307-432`) | **N** — native Iroh is fundamental (brief) | — |
| `machine-link.test.ts` (C+WS) | Direct `carrier/keepalive/upgrade/Watch` (`../src/handlers/machine` `:41`), `provideService(Watch/Clock)` `:132-133`, `TestClock.adjust` at ms precision throughout (`:679-1303`), `makeWorker` fake | **N** — TS carrier logic + virtual-clock timeouts (30–60 s steps would run in real time) | — |
| `machine-routes.test.ts` (C+WS) | `Effect.provideService(Iroh.Testing,{offline,load:loadBinding})` `:45`; core `Link/Join/Identity` dialers `:10-15` | **N** — native Iroh binding in the loop | — |
| `machine-workspace-routes.test.ts` (C) | `WorkspaceDriver.node.replace(memory+broken drivers)` `:44`; `Context.get(Workspace.Service)` `:52` | **N** — fake-driver registry is the SUT; no config surface for memory/broken drivers | — |
| `media.test.ts` (C) | Raw `bun:sqlite` `INSERT INTO blob/session_message…` (`:221-249,325`); `config.content` media_blob flag (`:70`); assertion-side `ContentHeaders` import (`:11,173`) is fine | **Y** — H1/H2: shim respects test's `database.path` (`:65`) + materializes content; seeding then targets a known file (insert while Rust is up, poll route); drop/replace `ContentHeaders` const with literal. †Rust: media/blob must read DB rows (today `media_get` always 404, `src/routes_misc.rs:4463-4480`; blobs in-memory `:97`) | M |
| `model.test.ts` (C) | `pluginsLoaded` boot-wait `:32`; config provider `aisdk:@ai-sdk/openai-compatible` `:17-22` | **Y** — already runnable/passing under shim v2 (Round 3 1/0, Round 4 regression 1/0); `pluginsLoaded` no-op is correct here. No patch | S |
| `options.test.ts` (C) | `Schema.decodeUnknownOption(ServerOptions)` only (`:7-42`) | **N** — embedder options have no HTTP surface in Rust server | — |
| `persistent-pty-handoff.test.ts` (C) | Direct `makePersistentPtyHandoff` (`:7`) + `TestClock.adjust` 10 ms caps (`:105-170`) | **N** — handler-factory internal; no HTTP trigger with same semantics | — |
| `persistent-pty.test.ts` (C+WS) | Real WS suites + `fakeDaemon()` injected as server `pty:` (`:218-219`) with recorded-op assertions; `pty:{handoff}` option injection (`:551,609`); native `@opencode/pty` binary (`:12-29`) | **N** (file-level) — non-fake suites are B-shaped and would ride H1, but fake-daemon/handoff suites are TS-internal | — |
| `process.test.ts` (C+WS/SSE) | Frontend-transform callback is SUT: SPA fallback + compression + auth split (`:22-29,115-168`); `ServerProcess` handle methods `updateAvailable/updated` drive SSE (`:109-113`); direct `ServerAuth` `:6` | **N** — embedder transform + process-handle API have no Rust equivalent; ignoring them deletes tests 1–2 assertions | — |
| `provider.test.ts` (C) | In-process slow-plugin registration gating catalog reads (`:40-84`) | **N** — see Priority. (Config-provider half already covered by `model.test.ts` Y) | — |
| `pty-socket.property.test.ts` (C) | `runPtySocket` direct with fake Effect `Socket` + `fast-check` (`:5,234`) | **N** — property SUT is the fake-socket harness; wire version is `pty-transport` | — |
| `pty-socket.test.ts` (C) | `runPtySocket` direct, in-memory `Socket.make`/`Queue` backpressure (`:5,46-80`) | **N** — same; behavior overlap covered black-box by `pty-transport` | — |
| `pty-transport.test.ts` (B) | `ServerProcess.start` `:21,139`; real `WebSocket(/api/pty/{id}/connect)` `:55,164`; HTTP ticket flow `:50,159` | **Y** — H1 `process.ts` patch makes it a real-socket dedicated server; test unchanged (fetch-forwarder cannot upgrade, real base can). †Rust: PTY connect route + ticket store + replay/cursor/4404/1012 (absent today, `docs/r4-pty-notes.md` wiring spec) | M |
| `remote-access.test.ts` (C) | Peer spoof `updateService(HttpServerRequest…remoteAddress)` `:33-34`; tokens minted via direct `ServerAuth.issueSession` `:13`; `Layer.build` `:19` | **N** — no HTTP surface fakes `remoteAddress` (would need Rust to trust forwarded headers — a new Rust test hook, not an upstream patch) | — |
| `request-site.test.ts` (C) | Test 1 black-box HTTP via `startServer` `:15`; test 2 direct `RequestSite.rejected({url,headers} as HttpServerRequest)` `:75+` | **Y** — H1 for test 1; rewrite test 2 as raw-socket (`node:net`, cf. `process.test.ts:3`) requests asserting the same rejection table (`//`, case/percent/traversal variants). †Rust `Sec-Fetch-*` parity | M |
| `request-tracing.test.ts` (C) | Custom `Tracer.make` capturing `NativeSpan` parentage (`:8-50`); `withoutParentSpan` direct `:6` | **N** — span-parentage assertions are Effect-tracer-internal | — |
| `rpc-handler-errors.test.ts` (C) | RPC handlers registered via `SdkPlugins.Service` + `define` (`:40-53`), defects asserted not to leak (`:29`) | **N** — JS plugin RPC registration is the SUT; Rust RPC is unavailable stub | — |
| `schema-error.test.ts` (C) | Fake `Generate.text` returns `42` to force response-encoding failure (`:10-27,42-48`) | **N** — encoding failure must be induced inside the handler; no provider stub can make Rust's encoder fail on demand | — |
| `service-status.test.ts` (C) | `Status.make()` state machine, `it.effect` (`:6-35`) | **N** — lifecycle states not HTTP-observable on test timescales | — |
| `session-admit-location.test.ts` (C) | Graph replaces incl. `SessionExecution.noopLayer` (`:34-40`); direct `Session/LocationServiceMap` (`:46-48`) | **N** — admission logic driven through services; HTTP prompt would need stub-LLM rewrite + semantics change | — |
| `session-diff.test.ts` (C) | Fake `SessionExecution` publishing bus events (`:24-54,64-69`); all assertions HTTP diff range-validation (`:86-98`) | **Y** — remove fake; drive prompt against stub chat provider (same harness patch as `generate`): user-message creation + `from/context` validation assertions are HTTP-observable unchanged. †Rust stub-provider + prompt parity | M |
| `session-instances.test.ts` (C) | `TestAI.layer(llm)` `:67`; `Instance/LocationServiceMap` replaces `:74,159-160`; direct services `:171-174` | **N** — TestAI + instance-selector injection is the SUT | — |
| `session-shell.test.ts` (C) | `CrossSpawnSpawner/EnvironmentHost` → unavailable layers (`:13-14,27,61`) | **N** — 503s exist only because execution plane is replaced; no config/env surface disables Rust shell spawning | — |
| `space-store.test.ts` (C) | Direct `SpaceStore` via `LayerNode.compile`, recorded SQL, `Deferred` revision gates (`:18-48`); 974 lines | **N** — store internals (locks/tombstone GC `:914`); HTTP surface is `space.test.ts` (B/Y) | — |
| `space.test.ts` (B) | `ServerFetch.make` + SSE reader over handler (`:26-44`); restart with same DB file (`:53,64-67`); `password:"secret"` `:52` | **Y** — H1/H2: password→env, `database.path` reused across the two boots; SSE body streams through fetch forwarding to real Rust. Test unchanged. †Rust: space sync/subscribe routes + `/api/event` framing (absent today) | M |
| `sse-failure.test.ts` (C+SSE) | Builds own `HttpApi` app + `schemaErrorLayer` + mock `HttpClient` (`:11-64`) | **N** — middleware framing on a fake app; real-server mid-stream failure cannot be induced over HTTP | — |
| `usage.test.ts` (C) | Fake `UsageLimits.get` (`:26-34`): canned limits / `undefined` / `UnavailableError` (`:63,72,81`) | **Y** — stub Go usage endpoint: set `OPENCODE_GO_BASE_URL`+key in spawn env (Rust fetches `{inference}/v1/usage`, `src/providers/go.rs:365-374`); signed-out case = key unset (already `data:null`, `routes_misc.rs:64-66`). †Rust: map fetch failure → 503 `UnavailableError` shape (today empty Info `:70`) | M |
| `vcs.test.ts` (C) | Git/Hg init tests are HTTP-shaped (`:83-110,172-189`), but 501/503 tests register fake providers via `SdkPlugins.node.replace` (`:125-152,287-291`) | **N** (file-level) — plugin-registered VCS providers are SUT for 2 tests; git/hg-init subset alone would be Y-S under H1 | — |
| `video-generate.test.ts` (C) | Fake `Generate.video` provider: instant-complete status + canned MP4 (`:16-33,51`); restart-persistence re-`serve(dir)` (`:112`) | **N** (file-level) — no generic video-provider protocol to stub against; blob-only test 2 (`:129+`) alone would be Y. †also needs DB-persisted jobs/blobs | — |
| `voice.test.ts` (C) | Fake `Voice.Service`: canned model catalog + SDP/WS-token fabrication (`:12-71,87`); success asserts `answer:${model}:${sdp}`, `ek_test` (`:150-165`) | **N** — realtime provider endpoints (OpenAI/xAI WebRTC/WS) have no configurable base URL to stub; models/error cases alone would be HTTP-shaped once Rust catalog lands | — |
| `workerd-machine-link.test.ts` (C+WS) | `ServerWorkerd` + `WorkerdMachineLink` over in-memory `WebSocketPair` (`:36-45,410-422`); `makeWorker` `:149` | **N** — workerd/Durable-Object `WebSocketPair` is fundamental | — |
| `workerd.test.ts` (C) | `ServerWorkerd.create({storage: makeDurableObjectStorage()})` (`:44-45`); ~24-service replacement graph, `TestClock` alarms (`:164-449`) | **N** — workerd profile + DO storage are fundamental | — |
| `worktree.test.ts` (C) | Config plugins `fixture/worktree-plugin` / `worktree-delegate` strategies are SUT (`:180-181,257-259`); assertions on recorded strategy removal `:159` | **N** — JS plugin strategies; `git` via `$` fixtures (`:9`) is fine cross-process but not the blocker | — |

## Borderline calls (where flipping the verdict is defensible)

- **`provider.test.ts` = N** (brief listed it as a likely win). The win that
  exists — config-defined custom providers — is already banked via
  `model.test.ts` (Y-S, passing). What's left in `provider.test.ts` is
  precisely the slow-plugin-activation gating, which needs a JS plugin
  lifecycle Rust does not have. If subagent 1's shim v2 ever grows a
  *blocking* on-disk plugin loader, revisit; do not fake it by deleting
  the gate.
- **`fetch-option.test.ts` = N (not Y-L).** Replacing the embedder `fetch`
  with localhost stub servers is technically possible cross-process, but
  the file's SUT is the embedder-fetch hook itself (`.invalid` hosts,
  `:13`) plus direct `Mcp.Service` calls (`:89-95`) with no HTTP equivalent
  for tools/call. Patch size and semantics drift exceed "small".
- **`flag-channel.test.ts` = N.** The *behavior* (channel-default
  `media_blob`) is HTTP-observable via message list with capabilities
  (cf. `media.test.ts`), but the patch rewrites the driver
  (`TestAI`/`SessionRunnerModel`/`Image` replaces, direct `Session` +
  `db.select` assertions `:73-107`) — a rewrite, not a patch.
- **`job.test.ts` = N.** Same shape as `generate` (fake service → HTTP), but
  the fake *creates* the entities under test (synthetic job ids/kinds,
  `Deferred` gates, `completeBackground` `:71-185`) and the list route is
  the only HTTP surface. Recreating equivalents needs real shell/subagent/
  image background jobs in Rust — a subsystem, not a shim patch.
- **`media.test.ts` = Y-M (lowest-confidence Y).** Depends on H1's
  `database.path` reuse plus Rust actually serving media from DB
  blob/message rows. If Rust blob storage stays in-memory, this flips to N
  until the storage owner lands DB-backed blobs.
- **`cors.test.ts`, `request-site.test.ts` = Y-M (rewrite-shaped).** Both
  are small files whose direct-call tables translate 1:1 to wire
  assertions (Origin headers; raw-socket URLs). Any bigger direct-unit
  file would flip to N under the same rule.
- **`defect-response.test.ts` = N despite test 1.** `PRAGMA
  max_page_count` is file-persistent and convertible, but tests 2/3 need a
  *per-connection* TEMP shadow table plus in-process logger capture
  (`:72,91-99`) — not reproducible from a second process.
- **Partials noted in-table** (`vcs`, `video-generate`, `voice`,
  `persistent-pty`): subtests exist that would be Y under H1 alone. They are
  counted N because the brief asks per-file runnability; if the integrator
  prefers per-test accounting, those four files are the ones to split.

## Verification

- B/C list extracted from `docs/official-classification.md` table and
  cross-checked against disk: 69 `*.test.ts`, 49 C + 2 B, no missing/extra.
- Per-file evidence from grep/read of imports, harness calls, injection
  sites (`node.replace`, `provideService`, `Context.get`,
  `Layer.build`, `TestClock`, plugin/workerd/Iroh markers, `bun:sqlite`)
  in all 51 files; Rust-side prerequisite claims grepped in `src/`
  (`routes_misc.rs`, `providers/`, `main.rs`).
- No `cargo` build/test and no `bun install` were run (round memory);
  verdicts are static-analysis judgments, not measured runs. First
  integrator check for the Y set: H1+H2 in shim, then run the 13 files and
  compare against the † prerequisites listed per row.

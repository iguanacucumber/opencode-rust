# R30-6 — `createRoutes`-graph NOT-RUN re-assessment

Round 30, subagent 6. **Docs only: this file is the only file owned or
changed.** No builds, no shim/`src/` edits. Baselines are single-file
`bun` runs against the prebuilt `target/debug/opencode-rust` (HEAD
`ebbecd9`) on shared port 14381 with temp DBs (optional-baseline rule),
plus curl probes on 14381–14382. Line numbers are as read this round:
upstream checkout `/tmp/opencode/upstream` (shim-dirty: `src/routes.ts`,
`src/fetch.ts`, `src/process.ts`, `test/fixture/routes.ts`,
`test/fixture/server.ts`) and this repo. Note: parallel r30 agents had
the repo working tree dirty at read time (`tests/official_config.rs`
Round 30-2 port, `src/main.rs`/`src/session.rs` in flight); claims below
rest on the prebuilt binary and on files read directly, and say so where
a parallel change is the moving part.

Prior verdicts this refines: `docs/r18-createroutes.md` (rank #5
`fetch-option` vacuous, #7 `flag-channel`, #8 `session-admit-location`,
#9 `session-instances` untranslatable), `docs/r23-fetch-option.md`,
`docs/r27-defect.md`, `docs/r27-flag-channel.md`, `docs/r19-notrun.md`,
`docs/r26-remaining.md:137,248`.

## 0. One-screen verdicts

| File | Verdict (upstream file via shim) | First failure / blocker (measured where run) |
|---|---|---|
| `session-admit-location.test.ts` | **IMPLEMENTABLE-NOW\*** (shim fake + 1 bounded Rust fix) | Baseline today: 1/0 pass but vacuous (gate → upstream graph; dead-Rust proof §3.1). If gate lifted naively: `Session.Service` not in shim context (`:46`). With a proxy fake: `:90` inbox types — Rust `compact` enqueues no inbox item (probe: `['synthetic']`) |
| `fetch-option.test.ts` | **STRUCTURAL** (not-real; forced-green only) | Baseline identical to r23: 0/1, 2 expects pass, `waitUntil` timeout at `:86` (Console `/api/v2/config` never requested through `options.fetch`) |
| `defect-response.test.ts` | **STRUCTURAL** (Rust mapping improved; injection/logger seam still impossible honestly) | Baseline: 0/3, `Service not found: @opencode/storage/Database` at boot `:25`, pre-HTTP |
| `flag-channel.test.ts` | **STRUCTURAL** upstream; **coverage CLOSED by r30 port** | Baseline: 2/0 vacuous (gate → upstream; dead-Rust proof). Behaviour pinned by `tests/official_config.rs` Round 30-2 port + curl probe §3.4 |
| `session-instances.test.ts` | **STRUCTURAL** (deepest of the set) | Baseline: 1/0, 52 expects, vacuous (gate → upstream; dead-RUST proof). Per-session `Instance` selector + plugin hooks + scripted LLM are the SUT |

\* IMPLEMENTABLE-NOW means: a fake-service extension in the style of the
existing Mcp/Workspace/Rpc fakes makes the file pass with Rust serving
the asserted HTTP/storage behaviour — not the shim manufacturing it.
`session-admit-location` needs one bounded Rust parity fix first (§5);
that is the only file in the set where the shim fake would be a proxy,
not the SUT.

## 1. Scope: how the five files were selected

`scripts/official-full.sh` carries 23 `NOT-RUN` rows. Literal grep of
those rows for `createRoutes|createEmbeddedRoutes|Layer` (the row text,
`official-full.sh:60-132`) yields exactly four:

| File | Row text (abridged) |
|---|---|
| `fetch-option.test.ts:75` | `Layer.build createRoutes; embedder-provided fetch option is SUT` |
| `flag-channel.test.ts:77` | `createEmbeddedRoutes; Global/TestAI/Image layer substitution; Flag.Overrides provideService` |
| `session-admit-location.test.ts:110` | `createEmbeddedRoutes over core layer graph with replacements` |
| `session-instances.test.ts:116` | `createEmbeddedRoutes + 13 core imports; TestAI and aiClient.replace substitution` |

`defect-response.test.ts:72` (row: `serveRoutes context Database access
+ PRAGMA sqlite seeding…`) is added per brief: it boots through the same
shim family (`test/fixture/routes.ts` `serveRoutes`) and the brief poses
the Database-fake question explicitly. It is the fifth file below.

Excluded adjacent rows, deliberately:

- `integration-policy.test.ts:83` — row mentions `Layer.build
  createRoutes`, but runner is `upstream-b` (vacuous run), not NOT-RUN.
  Out of scope per brief.
- `machine-iroh.test.ts` / `machine-link.test.ts` import `createRoutes`
  upstream (`docs/r18-createroutes.md` §3.4), but their NOT-RUN rows do
  not name it and their assertions are Iroh/TestClock/WS, not routes.
  Already dispositioned in r18; not re-litigated here.

## 2. Shim maturity today (the fake-service patterns available)

Two shim layers exist. `packages/server/src/routes.ts` (in-tree shim,
`rustShimRoutes` `:236-849`, enabled under `NODE_ENV=test` `:151-154`)
replaces `createRoutes` (`:851-858`) and — only with **no** replacements
— `createEmbeddedRoutes` (`:874-889`, gate at `:882`:
`overrides.length === 0 && !instances`). `packages/server/test/fixture/routes.ts`
`serveRoutes` (`:122-317`) is the older fixture shim used by
`defect-response`. `packages/server/src/fetch.ts` holds the shared
registries/spawn machinery.

Context the `createRoutes` shim actually provides today
(`src/routes.ts:839-847`): `HttpRouter` (forwarder, `:205-234`),
`CodeModeApi` (`:691-697`, forwards `opencode://` fetches to Rust),
`LocationServiceMap` (`:726-757`), `SdkPlugins` (`:819-838`),
`Mcp`/`Tool`/`McpTool` (`:843-845`), `LocationLifecycle` (`:846`).
Per-location contexts (`contextFor`, `:716-725`) carry `Location`,
`Permission` (allow-all fake `:699-710`), `Mcp`, `Tool`, `McpTool`,
`LocationLifecycle`. **No `Session`, `Database`, `App`, `Instance`,
`Form` service exists anywhere in the shim context.**

Fake patterns already proven in-tree, relevant to §3:

| Pattern | Where | Shape |
|---|---|---|
| Per-directory fake service with live Rust-backed state | `Mcp` fake `src/routes.ts:471-526`: `tools()` reads WS-bridge-learned session tools (`:483`), `callTool` round-trips over the downstream socket (`:485-508`); `Tool`/`McpTool` fakes `:528-564` | Fake = thin proxy + shim-owned session registry; unimplemented methods `Effect.die` |
| `LocationServiceMap` fake | `src/routes.ts:726-757` (+ entry registry `shimLocationEntry` `:406-439`): `get`/`contextEffect` build per-directory contexts lazily; `keys` = non-closed registered entries (`:747-751`) | Registration is lazy — entries appear on `contextFor`/WS-session register |
| Fixture-side fake with Rust materialization | `fakeWorkspace.create` `test/fixture/routes.ts:255-264`: probes driver, materializes tree to temp dir, POSTs to Rust workspace registry (`:232-244`) | Fake create → real Rust registry entry; broken drivers stay shim-side 503s |
| Artifact registry fake | `fakeArtifact` `test/fixture/routes.ts:37-81` over `artifactPluginProviders(directory)` map (`src/fetch.ts:1143`) | Per-directory mutable map shared between fake service and HTTP intercept |
| Captured plugin registries | `SdkPlugins.register` fork + pending set (`src/routes.ts:820-836`, `src/fetch.ts:485-492`); `rpc.register` capture → `handleCapturedSdkPluginRpc` (`src/routes.ts:803-815`, `src/fetch.ts:752`) | Plugin side-effects captured in shim registries keyed by directory; HTTP forwards to Rust unless an intercept owns the route |
| Source-identity replacement classification | `findReplacement(overrides, v => v.source === X.node)` (`src/fetch.ts:1746-1747,1805`); extractors build the replacement target layer and run it (`extractWorkspaceRegistry` `:1802-1815`, `extractSdkPluginsVcs` `:1753-1793`) | Opaque `LayerNode.Replacements` *can* be classified by their node source — the precedent a gate translation would use |
| Direct bun:sqlite on the Rust DB file | `insertAssistantMessage` (`src/fetch.ts:1087-1117`): opens dedicated server's `dbPath` with `bun:sqlite`, inserts rows Rust then reads | Precedent that the shim *can* touch Rust's DB file directly (used for state Rust's wire cannot express) |
| Dedicated spawn forwards DB path + channel/flags | `spawnDedicatedRust` (`src/fetch.ts:266-459`, returns `dbPath` `:459`); `rustShimRoutes` forwards absolute `options.database.path` (`src/routes.ts:269-287`) | `createRoutes` shim honours `database.path`; the `serveRoutes` fixture does not (see §3.3) |

The `createEmbeddedRoutes` gate (`src/routes.ts:882`) is the single
honest refusal point for three of the five files: any non-empty
`overrides` sends the test to the real upstream graph, where it passes
against upstream's own implementation and never contacts Rust. That is
measured, not inferred, in §3.1/§3.4/§3.5 (dead-Rust runs).

## 3. Per-file assessment

Baseline method for all runs: shared Rust on `127.0.0.1:14381`, temp DB
under `/tmp/opencode/r30-graph/`, existing binary, then
`RUST_TEST_URL=http://127.0.0.1:14381 RUST_BIN=<repo>/target/debug/opencode-rust bun run ../core/script/test.ts test/<f>.test.ts`
from `packages/server`. Logs: `/tmp/opencode/r30-graph/logs/<f>.log`.
Dead-Rust proof runs (`logs-dead/`): same bun invocation with
`RUST_TEST_URL=http://127.0.0.1:14999 RUST_BIN=/nonexistent/opencode-rust`
(nothing listening; dedicated spawn impossible).

### 3.1 `session-admit-location.test.ts` — IMPLEMENTABLE-NOW\*

**Substrate.** One test (`it.live`, 92 lines). Boots
`createEmbeddedRoutes({}, replacements)` (`:43-45`) with seven
replacements (`:33-41`): `Global.node.replace(tempGlobalLayer)`,
`Database`/`Bus`/`App` identity (`X.node.replace(X.node)`),
`ModelsDev.configured({fetch:false})`, `Watcher.configured({enabled:false})`,
`SessionExecution.node.replace(SessionExecution.noopLayer)`. It then
uses **only two** `Session.Service` methods directly —
`create({location,title})` ×2 (`:63-64`) and `inbox(id)` (`:90`) —
plus `locations.keys` (`:68,75,79`) and three HTTP legs through the
built `HttpRouter` handler: `POST /api/session/{id}/synthetic` and
`/compact` for a cold session and for a session whose directory was
deleted after creation (`:67,70-88`). Persistence subject: synthetic
and compaction admission must succeed **without booting the session's
Location**; `keys` must stay `[]` throughout; final inbox types must be
`["synthetic","compaction"]` (`:90`).

**Baseline (measured).** 1 pass / 0 fail, 8 expects, 964ms — and
**vacuous**: identical 1/0 with dead Rust (`logs-dead/`). The `:882`
gate sees 7 overrides → upstream graph runs → Rust untouched.

**Rust seams (probe-measured, curl, temp DB).** All asserted Rust
behaviour already exists except one:

- `POST /api/session {location:{directory},title}` → 200, location
  preserved (`src/main.rs:552-566`; probe: cold + deleted-location
  sessions created, `location.directory` echoed).
- Directory deleted after create → `POST …/synthetic {resume:false}` →
  200 and `POST …/compact {}` → 200 for **both** cold and stranded
  (probe). Rust handlers consult only session existence, never the
  filesystem location (`src/main.rs:804-832,1332-1356`).
- **Divergence:** `GET /api/session/{id}/inbox` after synthetic+compact
  returns types `['synthetic']` only (probe). Rust `compact`
  (`src/session.rs:1737-1769`) appends a completed compaction *message*
  but enqueues no inbox item; upstream `/compact` admits a pending
  compaction inbox item (`packages/core/src/session/compaction.ts:259`,
  settled later by the runner — `Session.inbox` docs:
  "unhandled compaction barriers", `packages/core/src/session.ts:184-189`).

**Fake surface needed.** Following the Mcp/Workspace pattern, in
`rustShimRoutes` context (`src/routes.ts:839-847`):

1. `Session.Service` fake, per-pattern Mcp-style: implement `create`
   (proxy `POST /api/session` with `{location,title}` via the existing
   forwarder; return Rust `data` — test uses only `.id`) and `inbox`
   (proxy `GET /api/session/{id}/inbox`, return `data` items — test
   maps `.type` only); all other `Interface` methods (~40, `core/src/session.ts:135ff`)
   `Effect.die` like `shimUnavailable` (`src/routes.ts:469`). The test
   calls no other Session method.
2. `LocationServiceMap` — already fake (`:726-757`); no new surface.
   But see tweak (b) below.
3. Gate translation in `createEmbeddedRoutes` (`:882`): classify the
   seven replacement *sources* via the `findReplacement` precedent
   (`src/fetch.ts:1746`). All seven are hermetic/identity here:
   `Database`/`Bus`/`App` identity targets are no-ops; `Global` temp
   layer ≡ mkdtemp dedicated directory (`src/routes.ts:241-248`) +
   harness HOME isolation; `ModelsDev{fetch:false}` and
   `Watcher{enabled:false}` have no shim-spawn equivalent and no
   assertion in this file touches them; `SessionExecution.noopLayer`
   ≡ the HTTP legs' own `resume:false` + Rust synthetic/compact never
   waking a runner. Allowlist exactly these sources; anything else
   keeps today's upstream-graph refusal.

**Two required tweaks beyond the fake (both bounded).**
(a) *Lazy lifecycle registration:* the top-level context eagerly
registers the shim's own mkdtemp directory via
`shimLocationEntry(directory)` (`src/routes.ts:846` →
`:406-439`), so `locations.keys` would return `[<mkdtemp dir>]` and
`:68` (`keys == []`) fails before any HTTP. The entry must register
only when a location is actually entered (`contextFor`/WS register),
not when the lifecycle service object is minted. (b) *Rust compact
inbox enqueue:* `session_compact` should enqueue a `compaction` inbox
item on success, mirroring synthetic's enqueue
(`src/main.rs:812`) with upstream payload `{}`/delivery steer
(`compaction.ts:259`). Existing compact wire test
(`tests/official_session2.rs:1541-1563`) pins response shape only, so
this does not disturb it semantically — but it changes inbox-list
observability for every compact caller; audit `official_session2`
inbox-adjacent cases when landing.

**Verdict: IMPLEMENTABLE-NOW\*.** First failure if implemented naively
(proxy fake only, no tweaks): `:68` keys (tweak a). After (a): `:90`
inbox types `["synthetic"]` vs `["synthetic","compaction"]` (tweak b —
probe-measured Rust behaviour, not speculation). With both tweaks the
file is honestly Rust-served: creates, synthetic/compact admissions and
inbox storage are all Rust's; the fake is a 2-method proxy, and
`keys == []` reflects the shim's lazy-entry registry faithfully
(upstream's assertion is precisely "no Location was booted", which a
lazy registry expresses directly). Effort S–M (shim) + XS (Rust enqueue).

### 3.2 `fetch-option.test.ts` — STRUCTURAL (r23 verdict confirmed)

**Substrate.** One test (104 lines). `createRoutes` with **no**
overrides (`:35-48`), so the shim forwarder already boots it; the SUT
is `options.fetch` (`:24-34`): a stub recording requests, answering
`GET https://console.invalid/api/v2/config` with `{}` and delegating
`https://mcp.invalid/mcp` JSON-RPC to an echo handler. Legs: credential
POST + provider GET (`:79-85`), then waitUntil Console config was
requested (`:86`); direct `Mcp.Service.tools()/callTool()` via
`LocationServiceMap` (`:88-97`); reconnect POST asserting
`server/discover` immediately (`:99-102`). Full mechanism table in
`docs/r23-fetch-option.md` §1 — unchanged upstream.

**Baseline (measured, this round).** 0 pass / 1 fail, 2 expects,
10.71s. Identical to r23 §2: both forwarded expects (`:84,:85`) pass;
first failure is the `:86` `waitUntil` 10s timeout (`Timed out waiting
for value`, `core/test/lib/eventually.ts:14`; test 10083ms). Rust never
requests `console.invalid/api/v2/config` — and still cannot: no
`/api/v2/config` fetch exists in Rust `src/` (grep: zero hits), and
`src/mcp_runtime.rs:1-9,32-34` remains local-spawn-only ("remote …
skipped", "No request routing to servers yet").

**What changed since r23 (does not change the verdict).** The shim now
provides a per-location `Mcp.Service` fake (`src/routes.ts:720,843`,
`shimMcpFor` `:474-526`) — r23's predicted *second* wall (service
not-found at `:89`) is gone. But the fake's `tools()` returns only
WS-bridge-learned session tools (`:483`), `servers()` is `[]` (`:477`),
`connect` is void (`:479`), and `callTool` dies "not attached" without a
bridge session (`:488-489`). The `gateway` remote server (config
content `:45`) is HTTP MCP, not a WS client session, so past the
Console leg the next failure is the `:88-92` waitUntil timing out on
`tools()` == `[]`. The reconnect leg likewise: Rust `mcp_connect`
returns 204 but performs no `server/discover` through the embedder
fetch — a JS function cannot cross into Rust (r23 §3.3 stands verbatim).

**Fake surface that would be needed.** Exactly r23 §4's forced-green
recipe, now with hooks in place: capture `options.fetch` in
`rustShimRoutes` (`src/routes.ts:236` already receives `options`;
nothing reads `options.fetch` in the shim — the only hit is upstream's
`httpFetch.replace(fetchLayer(options.fetch))` at `:927`, unreachable
under the shim); fire the Console-config GET shim-side on credential
POST; extend `shimMcpFor` to speak StreamableHTTP JSON-RPC over the
captured fetch for the configured remote URL; intercept
`/api/experimental/mcp/gateway/connect` and await a fresh
`server/discover` before returning 204. Every asserted outbound leg
would then be executed **by the shim**: it is the Console-fetch trigger
and the MCP client. Green ≠ Rust evidence (same classification as r18
rank 5 "vacuous").

**Verdict: STRUCTURAL.** Keep NOT-RUN. A real pass needs the Rust
features listed in r23 §5 (Console-config client, remote-MCP
StreamableHTTP client, fetch relay) — none exists today; effort L and
outside shim-only scope.

### 3.3 `defect-response.test.ts` — STRUCTURAL (r27 verdict refined, not reversed)

**Substrate.** Three tests (105 lines) via `serveRoutes` fixture
(`test/fixture/routes.ts`), not `src/routes.ts`. Boot (`:14-47`) reads
`Context.get(server.context, Database.Service).db` (`:25`), creates a
session through the in-process client, then injects faults on that DB
handle: `PRAGMA max_page_count = 1` (`:55`, leg 1 prompt → expect 500
`Storage is full`), `CREATE TEMP TABLE session_v2 (shadow text)`
(`:72`, leg 2 GET session → expect generic 500 + unknown-route 404),
same TEMP shadow + a custom in-process `Logger` installed via
`Context.make(Logger.CurrentLoggers, …)` passed as the handler's second
argument (`:91-100`, leg 3: log annotation route must equal
`GET /api/session/{id}?ticket=REDACTED&auth_token=REDACTED`).

**Baseline (measured, this round).** 0 pass / 3 fail in 601ms. All
three die in `boot`: `Service not found: @opencode/storage/Database`
at `:25`. The fixture context (`test/fixture/routes.ts:93-118`)
provides `Artifact.Service` (per-directory fake `:37-81,94-95`),
`LocationServiceMap.Service`, and optionally `Workspace.Service` — no
`Database`, exactly as r27 §2 found. The test's `database.path` option
(`:19`) is also unforwarded by the fixture: dedicated spawn happens
only with `config.directory` (`:275-290`, absent here), so requests go
to the shared server whose DB path the fixture never learns (contrast
`rustShimRoutes`, which forwards absolute `database.path`,
`src/routes.ts:269-287`).

**Is a `Database` fake now possible? Physically yes; honestly no.**
Mechanically: spawn dedicated with `options.database.path` forwarded
(the `spawnDedicatedRust` `dbPath` parameter, `src/fetch.ts:266-330`,
already supports it) and add `Database.Service` to `fakeContext` with
`db.run(sql)` implemented over `bun:sqlite` on that file — the shim
already opens Rust's DB file directly elsewhere
(`insertAssistantMessage`, `src/fetch.ts:1087-1117`), and the test only
ever calls `db.run` with three literal SQL strings. But both
injections are **connection-affine** and Rust owns a different
connection (single `Mutex<Connection>`; WAL):

- `PRAGMA max_page_count` is a per-connection setting — setting it on a
  bun handle does not constrain Rust's writes.
- `CREATE TEMP TABLE session_v2` lives in the creating connection's
  temp schema — invisible to Rust, whose schema has no `session_v2`
  table at all (`sessions`, behind memory-first reads that collapse DB
  failures to 404/200 rather than 500 on these routes).

So a fake `db.run` can only *translate* the three strings into shim
"armed" state that manufactures the expected 500s in the fixture
handler. Leg 3 additionally requires the fixture handler to accept the
second-argument `Context`, extract the test's `Logger.CurrentLoggers`,
and emit the redacted-route annotation itself (today's handler is
`(request) => rustForwardTo(...)`, `test/fixture/routes.ts:295-310` —
the second argument is discarded). That is a shim-side reimplementation
of upstream `middleware/defect-response.ts` — the shim would be the SUT
for all three legs. Rejected as evidence, same class as r27 §2.

**Rust-side update since r27 (real progress, changes the *parity*
picture, not this file's runnability).** r27 §5.1–5.3 have largely
landed at HEAD `ebbecd9`:

- Typed `SQLITE_FULL` propagation at synchronous sites:
  `storage_full_error` (`src/session.rs:213-214`), checked prompt
  enqueue → 500 (`src/main.rs:1046-1054`), synthetic (`:823-824`),
  compact (`:1351-1353`).
- Message mapping: rusqlite `"database or disk is full"` →
  `"Storage is full"` via `db_error_message`/`db_error_body`
  (`src/types.rs:227-241`).
- `ref` shape fixed everywhere: `UnknownError` auto-ref is now
  `error_ref()` = `err_` + 8 lowercase hex (`src/types.rs:193-194,205-218`).

Remaining Rust gaps for legs 2–3 even *with* a real injection reaching
Rust's connection: no global defect layer mapping arbitrary defects to
the generic `"Server failed to handle the request…"` body
(`get_session` memory-hit answers 200/404), and no request-route
`REDACTED` log annotation (Rust `redact*` hits are transfer-sanitize,
`src/storage.rs:446ff`, unrelated).

**Verdict: STRUCTURAL.** Keep NOT-RUN. Honest evidence path is the
Rust-native analogue (`defect_500_unknown_error_shape`,
`tests/official_security.rs:1026`, plus the 404 leg) and, now that the
mapping exists, an ENOSPC fault-injection black-box test in the style
of r27 §4/§5.5 — not a `Database` fake in the fixture.

### 3.4 `flag-channel.test.ts` — STRUCTURAL upstream; CLOSED by r30 port

**Substrate.** Two tests (126 lines), **zero HTTP**. Builds
`createEmbeddedRoutes` (`:50-71`) purely to obtain the service graph,
then drives `Session.Service`/`Database.Service` directly (`:73-105`):
create session, scripted `TestLLM` reply (`:36,91`), prompt with an
inline 1×1 png (`:93-98`), assert direct DB rows — dev channel ⇒
`BlobTable` row + stored file rewritten to `media:<hash>`; latest ⇒ no
row + inline `data` retained (`:100-107,110-126`). Four replacements
(`:59-69`): `Global` temp, `aiClient.replace(TestAI.layer(llm))`,
`SessionRunnerModel` fake select/resolve, `Image` passthrough; plus
`Flag.Overrides = undefined` (`:108`) and `app:{channel,version:"test"}`
(`:53`), `database:{path:":memory:"}` (`:54`). Full analysis:
`docs/r27-flag-channel.md`.

**Baseline (measured, this round).** 2 pass / 0 fail, 6 expects,
1398ms — **vacuous**, identical with dead Rust (`logs-dead/`). The
`:882` gate (4 overrides) routes to the upstream graph; Rust is never
contacted. Same result r27 measured on 14385.

**Closure (r30 port, verified in-tree + probe).** The r27 §5 recipe —
Rust prerequisite + Rust-native wire test, *not* a shim translation —
has landed:

- *Prerequisite:* `experimental_media_blob` now resolves through the
  channel/`OPENCODE_FLAGS`/`all_flags` fallback when no explicit config
  boolean exists (`src/config.rs:5115-5136,5179-5190`), with exhaustive
  unit truth tables (`media_blob_default_for_channel_mirrors_resolve_feature_flags`
  `:5440-5510`; `experimental_media_blob_in_channel_default_when_unset`
  `:5530-5591`: dev/local on, latest/beta off, env and `all_flags` legs,
  explicit-config precedence). Prompt externalization is gated on it
  (`src/main.rs:968,1018-1042`; off ⇒ input unchanged, upstream
  `blob.ts:329` shape).
- *Port:* `tests/official_config.rs` "Round 30-2: Rust-native port of
  upstream `flag-channel.test.ts`" (`:1252-1554`, in-tree at read time
  as parallel r30-2 work): hermetic `spawn_flag_server` (`:1282-1324`,
  channel/flags env-controlled, provider keys stripped, empty global
  config dir); upstream's exact png + sha256 (`:1272-1274`);
  `flag_channel_endpoint_defaults_dev_latest_unknown_unset_and_all`
  (`:1420-1464`); `flag_channel_media_blob_prompt_channel_defaults_and_env_overrides`
  (`:1471-1489`: dev ⇒ externalized, latest ⇒ inline, `latest+media_blob`
  ⇒ externalized, `dev+-media_blob` ⇒ inline — prompt payload + stored
  message + referenced-only media GET 200/404, `:1368-1411`);
  `flag_media_blob_env_precedence_over_config_and_wildcards_prompt`
  (`:1498-1554`). Plus the explicit-config twins in
  `tests/official_events.rs:1233,2751`.
- *Probe (this round, prebuilt binary, no cargo build):* spawned
  servers with `OPENCODE_RUST_CHANNEL=dev|latest`, `OPENCODE_FLAGS=`,
  empty global config (ports 14381/14382, temp DBs) and replayed the
  port's legs by curl: dev ⇒ flag endpoint `full_codemode/mcp_apps:true`,
  prompt+messages carry `media:431ced…`, media GET 200 with exact png
  bytes; latest ⇒ endpoint all-off, prompt+messages keep inline base64,
  media GET 404 `FileNotFoundError`. Core port behaviour confirmed
  against the binary; the cargo verdict itself is r30-2's to land
  (its precedence legs at `:1498` pin env-over-config ordering that
  `src/config.rs:5173-5178` still documents as a scope limit — that
  divergence is the parallel agent's in-flight fix, noted here only so
  nobody credits this doc with running it).

Intentionally not covered by the port (per r27 §5.5): the in-process
`App.Service {name,version,channel}` asserts (`:76,85-89`, no wire
analogue) and direct `BlobTable`/`SessionMessageTable` row reads (wire
analogue = ref/inline payload + media GET). The `Image` passthrough
needs no translation (Rust ingestion never normalizes on this path).

**Verdict: STRUCTURAL for the upstream file (keep NOT-RUN); behaviour
closed by the port.** Do not lift the `:882` gate for it and do not add
it to any runner FILES: a green run would be the upstream graph
grading itself (dead-Rust proof above). Ledger-wise it moves from
"no coverage" to "covered by port" — the `flag-channel` row in
`docs/UPSTREAM-TESTS.md` ("no Rust port") is stale as of the r30-2 port.

### 3.5 `session-instances.test.ts` — STRUCTURAL

**Substrate.** One test (345 lines, 15s budget). Boots
`createEmbeddedRoutes({}, replacements)` (`:168-170`) with nine-plus
replacements (`:60-166`), the load-bearing one being a custom
`Instance.node.replace` (`:74-166`): a `makeGlobalNode` whose
`Instance.Service.provide(session)` selects, per `sessionID`, a private
instance built by `LayerMap` (`:82-153`) running a plugin `define(...)`
(`:90-148`) that per instance: rewrites the `build` agent's permissions
to allow-all, hooks `prompt` (append ` [<tool>]`), `context`/`generate`
(set temperature), `permission.evaluate` (ask for `instance-test`),
adds a tool (`instance_first`/`instance_second`) and a command
(`instance-check`). `TestLLM` is scripted with tool calls and the test
asserts the recorded LLM requests' temperatures/tool lists per instance
(`:219-246`). Direct services: `Session` create×2/list/messages/get/
prompt/resume/generate/command/inbox (`:189-234`), `Instance.provide`
wrapping `Plugin.awaitActivation` (`:213`), `Form.create/state` and
`Permission.ask/get` seeded *inside* each private instance (`:249-318`),
final replies via HTTP (`:288-340`). HTTP legs assert cross-instance
isolation: foreign form/permission IDs 404, own IDs list/reply 204.
Ends with `boots == [first, second]` exactly-once (`:217,341`) and
`locations.keys == []` (`:342`).

**Baseline (measured, this round).** 1 pass / 0 fail, 52 expects,
2.08s — **vacuous**, identical with dead Rust (`logs-dead/`). Gate
`:882` (non-empty overrides incl. the custom `Instance` node) → upstream
graph.

**Fake surface that would be needed.** Everything that is the SUT:
`Session` (~40-method interface; at least create/list/get/messages/
prompt/resume/generate/command/inbox), a per-session `Instance.Service`
selector with private per-session contexts, `Plugin.awaitActivation`
with exactly-once boot semantics, the plugin `define()` editor surfaces
(agent/tool/command transforms, session/permission hooks),
`SessionRunnerModel` fake, scripted `TestLLM` queue + request
recording, and per-instance `Form`/`Permission` stores. Rust has no
per-session instance/plugin-hook surface of this kind (its plugin host
serves plugin routes/RPC; there is no in-process `define()` editor or
per-session selector to proxy to), and the temperature/tool assertions
(`:236-246`) grade the scripted LLM's recorded requests — a shim fake
would *be* the runner being asserted. This is r18 rank 9 unchanged, and
the deepest graph in the set: even the HTTP legs (`:288-340`) only pass
because the direct-service seeding (`:249-287`) populated private
instances correctly.

**Verdict: STRUCTURAL.** Keep NOT-RUN; no bounded seam exists. (A
Rust-native per-session-isolation analogue would be a new-surface
design, not a shim extension — out of scope here.)

## 4. Cross-cutting notes

- **The `:882` gate is doing its job.** For every file with
  replacements (admit-location, flag-channel, session-instances) the
  honest behaviour today is "run upstream, grade upstream" — green and
  useless as Rust evidence, which the dead-Rust runs prove mechanically.
  Lifting the gate without the §3.1 fake+tweaks converts honest refusal
  into `Context.get` service-not-found failures (the `defect-response`
  baseline shape, §3.3) — strictly worse signal.
- **Fake-service maturity is asymmetric.** Routing-adjacent services
  (HttpRouter, CodeModeApi, LocationServiceMap/lifecycle, Mcp/Tool over
  WS, SdkPlugins/RPC/artifact/workspace registries) are mature and
  registry-backed. *State-owning* services (`Session`, `Database`,
  `Instance`, `Form`) have no fake anywhere — and of the five files,
  four assert behaviour that lives in exactly those services or in the
  graph that builds them. Only admit-location's asserted state
  (session rows + inbox items) already has a Rust wire home.
- **`serveRoutes` fixture ≠ `createRoutes` shim.** The fixture lacks
  the Mcp/Tool/SdkPlugins fakes and the `database.path` forwarding that
  `rustShimRoutes` has; defect-response's blockers (§3.3) are fixture
  gaps *plus* connection-affinity, so porting its boot to `createRoutes`
  would not help.

## 5. Recommendation

1. **`session-admit-location`: implement** (only actionable item).
   Shim: Session fake (`create`/`inbox` proxies, rest die) + lazy
   lifecycle registration + source-allowlist gate for the seven
   hermetic replacements (§3.1). Rust: enqueue compaction inbox item in
   `session_compact` (tweak b). Then add to `upstream-c.sh` FILES and
   measure; expected first failures if skipped are pinpointed in §3.1.
2. **`fetch-option`, `defect-response`, `session-instances`: keep
   NOT-RUN.** No runner changes. Forced-green recipes exist for the
   first two (r23 §4; §3.3 armed-intercept) and are explicitly not
   recommended as Rust evidence.
3. **`flag-channel`: keep NOT-RUN, mark covered-by-port.** Update the
   ledger row (`docs/UPSTREAM-TESTS.md` "no Rust port" → Round 30-2
   port in `tests/official_config.rs`, with `App.Service`/direct-row
   asserts noted as intentional non-coverage per r27 §5.5).

## Appendix — evidence inventory (this round)

- Baselines (shared Rust 14381, temp DB, prebuilt binary):
  `defect-response` 0/3 (`Service not found: @opencode/storage/Database`),
  `fetch-option` 0/1 (2 expects, `:86` waitUntil timeout 10083ms),
  `flag-channel` 2/0, `session-admit-location` 1/0,
  `session-instances` 1/0 (52 expects) — logs `/tmp/opencode/r30-graph/logs/`.
- Dead-Rust vacuity runs (nothing on 14999, `RUST_BIN=/nonexistent`):
  flag-channel 2/0, admit-location 1/0, session-instances 1/0 —
  `/tmp/opencode/r30-graph/logs-dead/`. Proves the `:882` gate path.
- Admit probe (curl, 14381): create×2 with locations, `rm` deleted dir,
  synthetic+compact 200×4, inbox types `['synthetic']`, late-create on
  deleted dir also 200 — `/tmp/opencode/r30-graph/probe-admit.py`.
- Flag probe (curl, 14381 dev / 14382 latest, empty global config):
  dev externalizes (media GET 200, png bytes), latest inline (media
  GET 404) — `/tmp/opencode/r30-graph/probe-flag.py`.
- No cargo builds, no `src/` or shim edits by this round; repo tree was
  concurrently dirty from parallel r30 agents (see header note).

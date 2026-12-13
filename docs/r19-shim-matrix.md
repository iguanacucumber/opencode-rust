# R19-H6 — upstream runner shim matrix (A/B/C files)

Round 19, subagent H6. **Owns only this file. No code edits, no tests run.**
Sources are read-only:

- Runner file lists: `scripts/upstream-a.sh:74-94` (19),
  `scripts/upstream-b.sh:80-94` (13), `scripts/upstream-c.sh:95-105` (9).
- Upstream test sources: `/tmp/opencode/upstream/packages/server/test/<file>.test.ts`
  at `d98c6c18` (`release: v2.5.1`), restored/pristine. All `<file>.test.ts:<line>`
  references below are those files; fixture/source refs use their upstream paths.
  Source line numbers are the pristine v2.5.1 lines (`git show HEAD:...`), not the
  line numbers of the in-progress shim diff.
- Layer implementation contract: `docs/r19-harness-restore.md` §4. This file maps
  that contract to every runner file and records the per-file evidence, env surface,
  and expected counts needed to catch a missing layer.

Two ledgers must not be merged: **runner green** (A 19 files/44 tests, B 13/42,
C 9/23) is operational; **strict Rust evidence** remains A 18 / B 2 / C 49 with
C = 4 Yes / 8 Partial / 37 No. A green row marked `bun`, `partial`, or `gated`
below is not proof that Rust answered every assertion.

## 0. How to read the matrix

**Counts.** `T` = bun runner test cases. `E` = static `expect(` call sites in the
file (the coverage ceiling; loops multiply at runtime and early failures skip later
sites). Neither column is a claim that every assertion executed in a failing run.

**Entry points.** `SF` = `ServerFetch.make`; `SF+` = `ServerFetch.makeWithContext`;
`SR` = `serveRoutes`; `SS` = `startServer`; `SP` = `ServerProcess.start`;
`CR` = `createRoutes`. A bare `@N` is the first call site; comma lists are further
call sites. `SF` and `SF+` are `packages/server/src/fetch.ts:22-29,91-93`;
`SR` is `test/fixture/routes.ts:23-37`; `SS` is `test/fixture/server.ts:5-20`;
`SP` is `src/process.ts:56-64`.

**Option/env codes in the `options -> env` column.**

| Code | Option / trigger | Child env or effect |
|---|---|---|
| `D` | `config.directory` | `OPENCODE_RUST_DIRECTORY`; dedicated spawn |
| `B` | absolute `database.path` | `OPENCODE_RUST_DB` (file preserved across restarts) |
| `M` | `database.path: ":memory:"` / absent | fresh temp DB owned by `spawnDedicatedRust` |
| `P` | `password` | `OPENCODE_RUST_PASSWORD`; Basic auth + authenticated readiness |
| `V` | `app.version` | `OPENCODE_RUST_VERSION` (`/api/info.version`) |
| `C` | `app.channel` | `OPENCODE_RUST_CHANNEL` (`dev`/`latest` flag defaults) |
| `F` | `Effect.provideService(Flag.Overrides, string)` | `OPENCODE_FLAGS` verbatim; explicit `undefined` -> `""` |
| `T` | `config.content` and/or `options.cors` | materialized into `<directory>/opencode.json`; no-directory branch gets a temp dir |
| `R` | no `config.directory` | `OPENCODE_RUST_REGISTER_CWD=1` so default Location is the harness cwd |
| `X` | direct `ServerProcess.start` | requires `RUST_SHIM_PROCESS=1` for Rust; otherwise upstream TS boot |
| `O` | OpenAI browser-OAuth tests | requires `RUST_SHIM_OAUTH=1`; bun OAuth stub, no Rust child env |
| `N` | replaced `EnvironmentHost`/`CrossSpawnSpawner` | `OPENCODE_RUST_NO_EXECUTION_PLANE=1`; Rust emits the 503s |
| `S` | `SdkPlugins.node.replace(...)` | v10 descriptor capture (VCS/worktree plugin ids) |
| `G` | other `*.node.replace(...)` | v6a/v8a/v8b/v9/v11/v12 service extraction or intercept |

**Layer names.** `v1` forwarder, `v2` dedicated spawn, `v3` `startServer`/pid/dev
channel, `v4` option->env, `v5` flags/CORS/probe, `v6a` UsageLimits, `v6b` OAuth,
`v7` config materialization/media/cwd, `v8a` Generate, `v8b` SessionExecution,
`v9` video, `v10` SdkPlugins/VCS/worktree, `v11a` artifact, `v11b` session-shell,
`v11c` voice, `v12` Job, `v13` `createRoutes` forwarder, `v14` space SSE,
`v15` trusted peer/host forwarder.
`P3` = the `src/process.ts` `RUST_SHIM_PROCESS` gate; `FD` = the `startServer`
fd-hold proxy required by `fs.test.ts` test 4. Definitions and acceptance commands
are in `docs/r19-harness-restore.md` §2-§4.

**Evidence codes.** `yes` = assertions drive Rust HTTP directly (bun is transport
only); `partial` = some tests/legs are bun/vacuous or fixture-proxied; `bun` = the
asserted behaviour is answered in bun by a shim layer; `gated` = Rust only when the
optional process gate is on; `none` = no Rust in the SUT path.

**Universal row assumptions.** Every shim-driven row needs `v1` forwarding,
`RUST_TEST_URL` fallback, and `RUST_BIN`/`OPENCODE_RUST_BIN` resolution (the direct
unit rows `cors` and `request-site` test 2 are the exceptions). Every dedicated row
needs `v2`, the per-spawn temp DB rule, Scope finalizer, and the 10 s readiness
probe (authenticated probe when `P` is present; bare 401 also counts as ready).

## 1. Expected runner totals

| Runner | Files | `T` | `E` | Expected result |
|---|---:|---:|---:|---|
| `scripts/upstream-a.sh` | 19 | 44 | 270 | 44 pass / 0 fail |
| `scripts/upstream-b.sh` | 13 | 42 | 351 | 42 pass / 0 fail |
| `scripts/upstream-c.sh` | 9 | 23 (24 with `hg`) | 172 | 23 pass / 0 fail |
| **Rows** | **41** | **109** | **793** | `model` runs in both A and B; **40 distinct files** |

`T` is the runner denominator, not `it.live(` text sites:

- `session-import.test.ts` has six `it.live` sites plus a two-iteration
  `forEach` at `:178-197`; the runner reports **7** tests. A 44 includes the +1.
- `vcs.test.ts` has six unconditional tests and one `describeHg` test at
  `:169-172`, skipped when `hg` is absent; C's 23 uses **6**, with `hg` it is 24.
- `worktree.test.ts` defines a local `live` helper at `:12`; the file has **6**
  tests, not 7.
- `pty-transport.test.ts` has **2** tests; both are skipped on win32
  (`:11`).

Static `expect(` counts are coverage ceilings. Measured counts are higher where
loops repeat (e.g. `fetch` static 72 -> 103 measured in `docs/r11-structural.md`
§4.1; `media` 38 -> 44; `heap-dump` 19 -> 21 in `docs/r10-heap-shim.md`).
Use `T` for pass/fail totals and `E` only to spot a file that stopped early.
C's 172 includes the conditional Hg test's sites; with `hg` absent those asserts
do not execute.

## 2. Canonical shim surface

| Surface | Required behaviour | Test evidence |
|---|---|---|
| `spawnDedicatedRust` | Free port 14601-15600, temp DB unless absolute `B`, readiness on `/api/info`, authenticated probe with `P`, idempotent SIGTERM/SIGKILL stop, owned-DB cleanup. Env: `DIRECTORY`, `DB`, `PORT`, `HOST=127.0.0.1`, plus `P/V/C/F/R` translations. | `test/fixture/server.ts:5-20`; `src/process.ts:56-64`; directory tests: `skill:22-24`, `model:26-28` |
| `SF`/`SF+` | Materialize `T`, spawn when a directory exists (v7 creates one when absent), register Scope stop, forward every request including bodies, return `{handler, context, stop, base}`. `context` cannot be `Context.empty()` for artifact; v13 needs service fakes. | `src/fetch.ts:22-29,91-93`; `heap-dump:14-24`; `artifact:93-102,237` |
| `SR` | Same dedicated/forwarded handler as `SF`; `fetch(URL)` and `fetch(URL, init)`; `pluginsLoaded` no-op; fake `LocationServiceMap` context; v10 SdkPlugins wrapper. | `test/fixture/routes.ts:23-37`; `model:26-32`; `artifact:93-102`; `vcs:117-154` |
| `SS` | `mkdir -p` config dir, dedicated child with fixture password `"secret"` / version `"test-version"`, `{base, headers}` with Basic auth, Scope stop, shared fallback. `FD` proxy is separate. | `test/fixture/server.ts:5-20`; users: `config:32`, `fs:36`, `mcp-route:10`, `request-site:15`, `vcs:72`, `worktree:22` |
| `SP` | Gate `RUST_SHIM_PROCESS=1`; ineligible on transform/remoteURLs/non-loopback/explicit port/relative DB/no Scope; `:memory:` is eligible; return upstream shape `{address, shutdown, remoteAccessDenied, updateAvailable, updated}`; Scope finalizer stop. | `src/process.ts:56-64`; `automation:286-296`; `push-routes:15-25`; `pty-transport:21-30` |
| `CR` (v13) | Return a Layer providing a fake `HttpRouter` that forwards to Rust; fake `LocationServiceMap`, `CodeModeApi.fetch` (`opencode:///api/...` -> `POST /api/codemode/fetch`), `Permission`, `SdkPlugins`; bypass with the real upstream routes during `ServerProcess.start` TS fallback. Under `RUST_SHIM_TRUST_PEER=1` (v15), forward the peer as `x-opencode-test-peer` and the original `Host` as `x-opencode-test-host`. | `integration-policy:13-43`; `codemode-api:27-57,85`; `remote-access:20-36` |
| Fixtures | `interactions.ts` content-only options; `mcp-starts.cjs`; `worktree-plugin`/`worktree-delegate`; git/tmpdir helpers. | `interactions:3-9,24-67`; `fs:29`; `worktree:180-182,257-260` |
| WS/SSE | `ServerProcess` returns the Rust origin, so `pty-transport` upgrades **directly to Rust**; no upgrade forwarding is needed on that path. The forwarded `SF`/`SR`/`SS` paths are plain HTTP and must stream SSE (`/api/event`) with abort/destroy-on-close; they must not buffer. | `pty-transport:55,164`; `space:26,50-62`; `fetch:326-412` (HTTP ticket checks only) |

`core/test/lib/effect.ts:31-47,59-60` runs every `it.live` body under
`Effect.scoped`, so Scope finalizers are the load-bearing cleanup. The test
runner isolates HOME/XDG and strips credential-shaped env
(`packages/core/script/test.ts:20-41`); `OPENCODE_FLAGS` and `RUST_SHIM_*`
survive, while `OPENCODE_RUST_PASSWORD` must be created by the shim for the child,
not inherited from the harness.

## 3. Matrix — A runner (19 files, 44 tests)

| File | T/E | Entry | Options -> env | Overrides/context | Fixtures/transport | Layers | Evidence |
|---|---:|---|---|---|---|---|---|
| `automation` | 3/28 | `SF@36`; `SS@213`; `SP@286` | `V@37,264,290`; `D@39,266,293`; `B@38,265,292`; `P@289` | - | `OpenCode@13`; two concurrent `SP` boots `:286` | v1-v4, `P3`, Rust automations | yes |
| `config` | 9/70 | `SS@32,79,118,157,219,252,299,390,464` | `P/V` from fixture `server.ts:9-10`; `D`=arg | - | on-disk `opencode.json(c)` + tmpdir | v2-v4, `SS` | yes |
| `env-secret` | 1/18 | `SF@26` | `V=1.0.0@27`; `C=latest@27`; `D@29` | - | `OpenCode@11`; project Location `:35` | v2, v4 | yes |
| `heap-dump` | 2/19 | `SF@14` | `P@17`; `V@16`; `D@19` | `Global@23` | snapshot dir/pid asserts `:63-67`; pre-rm log `:100` | v2, v4, Rust heap heuristic | yes |
| `mcp-route` | 2/4 | `SS@10,25` | `P/V/D` from fixture | - | raw `fetch` `:15,29` | v2-v4, `SS` | yes |
| `message` | 2/11 | `SF@36` | `V@37`; `M@38`; `R` (no `D`) | - | `OpenCode@43`; import fixture `:7-31` | v1, v2, v4, v7 | yes |
| `permission-duplicate-id` | 1/5 | `SF@12` | `V@13`; `M@14`; `R` | - | raw handler | v1, v2, v4, v7 | yes |
| `permission-saved` | 1/7 | `SF@15` | `V@16`; `M@17`; `R` | - | raw handler | v1, v2, v4, v7 | yes |
| `push-routes` | 2/35 | `SP@15` | `P@16`; `V@17`; `M@18`; `D@22`; host/port `:24-25` | - | `HttpServer.formatAddress@30`; raw Basic fetch `:31` | `P3`, v4 | yes if `X` |
| `session-create` | 2/6 | `SF@12,44` | `V@13,45`; `M@14,46`; `R` | - | raw handler; default Location `:25-37` | v1, v2, v4, v7 | yes |
| `session-delete-interactions` | 1/7 | `SF(options)@16` | `T@fixture/interactions.ts:6`; `V@interactions:4`; `M@interactions:5`; `R` | - | `interactions.ts:6,24-55`; `waitForAskPermission` | v1, v2, v4, v7 | yes |
| `session-form` | 1/3 | `SF@10` | `V@11`; `M@12`; `R` | - | raw handler | v1, v2, v4, v7 | yes |
| `session-import` | 7/11 | `SF@11` | `V@12`; `M@13`; `R` | - | test loop `:178-197` | v1, v2, v4, v7 | yes |
| `session-move-interactions` | 1/11 | `SF(options)@17` | `T@interactions:6`; `V@interactions:4`; `M@interactions:5`; `R` | - | `interactions.ts:6,24-67` | v1, v2, v4, v7 | yes |
| `session-unarchive` | 3/5 | `SF@9` | `V@10`; `M@11`; `R` | - | raw handler | v1, v2, v4, v7 | yes |
| `session-update` | 2/7 | `SF@10` | `V@11`; `M@12`; `R` | - | raw handler | v1, v2, v4, v7 | yes |
| `shell-machine-cwd` | 2/6 | `SR@12` | `P@14`; `M@15`; `D@18`; `T@20` | - | raw Basic fetch `:22`; 503 body `:56-63` | v2, v4, v7 | yes |
| `skill` | 1/11 | `SR@22` | `M@23`; `D@24` | - | `pluginsLoaded@28`; skill files `:15-21` | v2 | yes |
| `model` | 1/6 | `SR@26` | `M@27`; `D@28` | - | `pluginsLoaded@32`; aisdk config `:12-22` | v2 | yes |

## 4. Matrix — B runner (13 files, 42 tests)

| File | T/E | Entry | Options -> env | Overrides/context | Fixtures/transport | Layers | Evidence |
|---|---:|---|---|---|---|---|---|
| `flag` | 5/8 | `SF@20` | `V@21`; `C@21`; `D@23`; `F@26` | `Flag.Overrides` service ref `:26` | tmpdir + project config `:16-24` | v2, v4, v5 | yes |
| `fs` | 5/96 | `SS@36,101,314,382,425` | `P/V` fixture; `D` | - | `mcp-starts.cjs@29`; `/proc/self/fd` `:391-393`; fd assert `:405` | v3, `FD` | partial |
| `generate` | 2/8 | `SF@53,84` | `D@56,86`; `M` | `Generate@60` (`deps:[Config.node]`) | raw handler; config files `:46-50` | v2, v8a | bun/partial |
| `integration-policy` | 1/11 | `CR@13` | `P@14`; `M@15`; `D@19`; `T@21` | `Context.get@41`; `pluginsLoaded@62` | in-process `HttpRouter` `:41-43` | v13 | yes after v13 |
| `usage` | 3/6 | `SF@18` | `M@20`; `D@21` | `UsageLimits@27-32` (`deps:[]`) | raw handler `:37-39` | v2, v6a | bun |
| `space` | 2/47 | `SF@50,333` | `V@51,334`; `P@52,335`; `B@53,336`; `D@55,337`; `T@58,337` | - | SSE reader `:26`; restart `:50` | v2, v4, v7, v14 | yes |
| `pty-transport` | 2/14 | `SP@21,139` | `P@24,142`; `V@25,143`; `M@26,144`; `D@28,146`; `T@28,146` | - | `WebSocket@55,164`; win32 skip `:11` | `P3`, v4; direct WS | gated |
| `fetch` | 14/72 | `SF@27,80,174,211,235,245,255,277,423,491,539,681` | `V@16`; `M@17`; `P@211,278`; `T/CORS@281`; `D@27,80,174` | `CallbackBindRetryDelay@175`; OAuth env `@446-488` | `node:http` occupiers `:125-168`; raw requests | v1, v2, v4, v5, v6b, v7 | partial (OAuth bun) |
| `media` | 2/38 | `SF@63,296` | `V@64,297`; `B@65,298`; `D@68,299`; `T@70` | - | raw `bun:sqlite` seed `:324-329` | v2, v4, v7 | yes |
| `cors` | 2/14 | direct import `:2` | - | - | pure unit | none | none |
| `request-site` | 2/25 | `SS@15`; direct `test@75` | `P/V/D` fixture | - | raw fetch `:17-19` | v3 | partial |
| `session-diff` | 1/6 | `SF@55` | `V@57`; `D@58`; `M@59` | `SessionExecution@65` (`deps:[Bus.node]`) | raw handler `:71-79` | v2, v8b | bun |
| `model` | 1/6 | `SR@26` | `M@27`; `D@28` | - | `pluginsLoaded@32` | v2 | yes |

## 5. Matrix — C runner (9 files, 23 tests / 24 with `hg`)

| File | T/E | Entry | Options -> env | Overrides/context | Fixtures/transport | Layers | Evidence |
|---|---:|---|---|---|---|---|---|
| `artifact` | 1/24 | `SR@93` | `V@94`; `B@95`; `D@96` | `Context.get(server.context, LocationServiceMap)@237`; `pluginsLoaded@102` | JS plugin `:29-75`, config `:79-83`; artifacts CRUD `:104-229` | v2, v11a + fake context | bun |
| `codemode-api` | 1/3 | `CR@27` | `V@28`; `M@29`; `D@30`; `P@33` | `Context.get@36,53,56`; `CodeModeApi@56-57` | `CodeModeTool` `:58-83`; service provide `:85` | v13 | yes after v13 |
| `job` | 1/10 | `SF@38` | `V@40`; `B@41`; `D@42` | `Job@46` (`deps:[Database.node]`); `Deferred@48` | fake job service; sessions `:51-53` | v2, v12 | bun |
| `remote-access` | 3/12 | `CR@20`; `SP@85` | `P@21`; `M@22`; `D@25`; peer/host via `RUST_SHIM_TRUST_PEER` | `HttpServerRequest.remoteAddress@33-35`; `ServerAuth.issueSession@13` | cookie/token `:13-15`; raw requests `:38-51`; policy `:54-80` | v13, v15 + Rust auth/remote-access | yes (2 HTTP; test 3 upstream `SP`) |
| `session-shell` | 2/6 | `SF+@20,54` | `V@22,56`; `M@23,57`; `R` | `CrossSpawnSpawner@13`; `EnvironmentHost@14` | raw handler `:29-35,64-68` | v2, v11b | yes (env-gated) |
| `vcs` | 6 (7 hg)/43 | `SR@19,88,117,176`; `SS@72,225`; `SF@279` | `D@21,90,120,178,282`; `M`; `P/V` only via `SS` | `SdkPlugins@125-151,288-313`; `pluginsLoaded@25,47,154,182,189` | git helper `:14`; `hg` gate `:169-172` | v2, v3, v10 | partial |
| `video-generate` | 2/34 | `SF@36` | `V@38`; `B@39`; `D@41` | `Global@50`; `Generate@51` | blob/Range/ETag; restart `:112` | v2, v9 | bun |
| `voice` | 1/8 | `SF@80` | `M@82`; `D@83` | `Voice@87` (`deps:[]`) | models `:89-131`; session `:133-168` | v2, v11c | bun |
| `worktree` | 6/32 | `SS@22,61,106,136,186,264` | `P/V` fixture; `D` | - | git repos `:10`; plugins `:180-182,257-260` | v3, v10 | partial |

## 6. Env vars each test relies on

`D` (dedicated spawn) and `RUST_TEST_URL`/`RUST_BIN` apply to every row and are
omitted from the per-variable lists below. `OPENCODE_RUST_PORT/HOST` are used by
the shared server start (`scripts/upstream-a.sh:223-232` and equivalents), not by
individual tests.

| Env var | Forwarded / set by | Files that require it | Evidence | If missing |
|---|---|---|---|---|
| `OPENCODE_FLAGS` | `Flag.Overrides` in `SF` (`v5`) and `serveRoutes`; `startServer` inherits harness env | `flag` only (`:20-26,60-70`) | `flag.test.ts:60` title and both on/off cases | `flag` 4/1: `full_codemode` override not seen |
| `RUST_SHIM_OAUTH=1` | Runner default B/C (`upstream-b.sh:58`, `upstream-c.sh:65`); v6b bun stub | `fetch` tests `:446-488` (3 tests) | `occupy(1455/1457)` `:448,461,474`; `/cancel`, redirect URI `:453,455` | `fetch` 12/2: OAuth poll timeouts |
| `RUST_SHIM_TRUST_PEER=1` | C runner (`upstream-c.sh:84`); v15 `createRoutes` forwarder sets `x-opencode-test-peer`/`x-opencode-test-host`; the dedicated child then gets `OPENCODE_RUST_TRUST_PEER_HEADER=1` (`fetch.ts:334-336`) | `remote-access` (`:33-35,59-68`) | peer/host header forward + Rust `request_peer_remote`/`effective_host` | spoofed peer ignored (always loopback); remote-access 403 legs and origin/host cookie checks fail |
| `OPENCODE_RUST_PASSWORD` | `options.password` -> child env (`v4`) | direct: `automation` test 3 `:289`, `heap-dump:17`, `push-routes:16`, `shell-machine-cwd:14`, `space:52,335`, `pty-transport:24,142`, `fetch:211,278`; fixture: `config`, `fs`, `mcp-route`, `request-site`, `vcs` (`SS` tests), `worktree`, `automation` test 2; v13: `integration-policy:14`, `codemode-api:33` | `fetch:213-219` expects 401 then Basic 200; `space:52` unauthorized legs | 401s not enforced; if the env is set but the readiness probe is unauthenticated, 10 s then shared fallback |
| `OPENCODE_RUST_VERSION` | `options.app.version` -> child env (`v4`) | all `V` rows in the matrices; exact assertion only `fetch:227` (`"test-version"`), fixture supplies `"test-version"` for `SS` rows | `fetch:227`; `env-secret:27` (`1.0.0`) | `/api/info.version` mismatch; fetch auth test fails at `:227` |
| `OPENCODE_RUST_CHANNEL` | `options.app.channel` -> child env; `RUST_SHIM_CHANNEL=dev` only for fallback/shared | `flag:21` (`dev`/`latest`), `env-secret:27` (`latest`) | `flag:35-58` dev/release defaults; `env-secret:42-47` release gate | flag default subtests and env-secret gate fail |
| `OPENCODE_RUST_DB` | absolute `database.path` -> child env; temp path otherwise | `automation:38,265,292` (shared DB), `media:65,298`, `space:53,336`, `video-generate:39`, `artifact:95`, `job:41` | `automation:246-315` two boots/one DB; `space:50` restart; `video:112` restart | state lost across restart / two servers see different DBs |
| `OPENCODE_RUST_MEDIA_BLOB=1` | `config.content.experimental.media_blob` (`v7`) | `media:70` (first test) | `media:88-270` refs vs inline; `:296-321` project config second test | refs/inline assertions fail |
| `OPENCODE_RUST_NO_EXECUTION_PLANE=1` | detection of replaced `EnvironmentHost`/`CrossSpawnSpawner` (`v11b`) | `session-shell:13-15` only | `:43-45` shell 503; `:77-84` shell/pty 503 | 204/200 instead of 503 (r14: 0/2) |
| `OPENCODE_RUST_REGISTER_CWD=1` | spawn with no `config.directory` (`v7`) | `message`, `permission-*`, `session-create`, `session-form`, `session-import`, `session-unarchive`, `session-update`, interactions (`delete`/`move`), `fetch` default cases, `session-shell` | `fetch:365-372` expects `[{directory: process.cwd()}]`; `session-create:25-37` default Location inheritance | default Location/project grouping differs from `process.cwd()` |
| `RUST_SHIM_PROCESS=1` | process gate (`P3`), not a forwarder feature | `automation` test 3 `:286`; `push-routes:15`; `pty-transport:21,139` (only when deliberately run Rust-served) | A defaults it at `upstream-a.sh:40`; B/C do not | `automation` test 3 boots TS and fails; `push-routes`/`pty-transport` run upstream TS (vacuous for Rust) |
| `RUST_SHIM_CHANNEL=dev` | Passthrough (`v3`); maps to `OPENCODE_RUST_CHANNEL` only on dedicated spawns | no file requires it when `app.channel` is explicit; fallback/shared-server cases only | `upstream-b.sh:23-27` header; `flag:21` sets channel directly | no effect on dedicated `flag` cases; shared fallback keeps unset/latest defaults |
| `RUST_SHIM=0` | `makeWithContext` bypass to upstream TS (`v1`) | none; debug/regression switch | `docs/r19-harness-restore.md` §4.1 | tests still run, but prove TS not Rust |
| `RUST_SHIM_DEBUG=1` | One-line diagnostics, never functional | none | `spawnDedicatedRust`/fallback | silent fallback hard to diagnose; tests unaffected |

## 7. Per-file traps that a rebuild must not smooth over

- **`fs` is not plain forwarding.** Test 4 counts the **bun test process's**
  file descriptors (`fs.test.ts:385-394`) and expects `1` while streaming
  (`:405`). A separate Rust child can never create that fd. The prior green run
  used the `FD` `startServer` proxy: intercept GET `/api/fs/read/`, open the
  target in bun, forward and stream, close on abort/end. Without it the file is
  3/2 at `:405`; this is shim debt, not Rust parity. Test 1 is different: it
  counts spawns of `fixture/mcp-starts.cjs` (`fs.test.ts:29,57-64`), which Rust
  must drive through the project config.
- **`heap-dump` test 2 needs `<root>/log` to exist before the first request**
  (`heap-dump.test.ts:100`). The existing Rust startup heuristic
  (`src/main.rs:1886-1893`) derives it from `OPENCODE_RUST_DIRECTORY`; test 1's
  `pid == process.pid` and `heap-<pid>-` asserts (`:63-67`) are satisfied by the
  existing Rust `find_shim_heap_log`/`shim_heap_test_pid` shims
  (`src/routes_misc.rs:4049,4128`). Do not "fix" this by extracting `Global` at
  runtime unless replacing that heuristic.
- **`automation` test 3 is two servers, one DB, no lifecycle** (`:246-315`).
  It seeds through `SF` (`:263-267`), waits for the automation to fall due
  (`:283`), then boots `SP` twice (`:286-296`) and expects exactly one child
  (`:309-311`). `P3` must accept absolute DBs (not `:memory:`) and concurrent
  children; Rust must persist/claim via the `automations` table. A TS boot here
  is split-brain.
- **`pty-transport` is the only real WebSocket file in the runners.** `SP` must
  return the Rust origin so `new WebSocket` reaches Rust directly
  (`:55,164`); do not try to forward an Upgrade through the HTTP forwarder.
  Both tests are win32-skipped (`:11`). In B the process gate is **off**, so the
  official green is the upstream TS server; run with `RUST_SHIM_PROCESS=1` when
  the goal is Rust evidence.
- **`space` needs SSE lifecycle, not just a streaming body.** It reads
  `/api/event` frames manually (`:26`), closes streams, unsubscribes, and
  reconnects (`:330-428`). v14 must abort/destroy the upstream request on client
  close; otherwise Rust keeps the stream and the reconnect races
  `stream_not_found`.
- **`fetch` is 11 forwarding tests + 3 bun OAuth tests.** The OAuth trio
  (`:446-488`) uses in-process `node:http` occupiers of 1455/1457 and a
  `CallbackBindRetryDelay` service (`:175`) that Rust cannot receive. Gate the
  v6b stub on `RUST_SHIM_OAUTH=1`; A must not set it. The Basic-auth test
  (`:211-229`) needs authenticated readiness; the custom-CORS test
  (`:277-301`) needs CORS materialization.
- **`generate` test 1 is a fake-service leg, test 2 is real HTTP.** The override
  at `:60` builds `Generate.Service` from `Config.Service` (`deps:[Config.node]`,
  `:16-39`), so v8a must recognize the shape and answer the legacy text paths;
  otherwise the first test 404/503s. Test 2 (`:81-118`) is plain Rust error
  shapes.
- **`usage` and `session-diff` are not Rust evidence when green.** `usage`
  injects a closed `deps:[]` `UsageLimits` (`:27-32`); v6a answers in bun.
  `session-diff` injects `SessionExecution` with `deps:[Bus.node]` (`:65-67`);
  v8b builds the group in bun and inserts the assistant row. They still must be
  green operationally.
- **`job` must complete a `Deferred` in bun.** The fake `Job` layer is built from
  `Database.node` (`job.test.ts:33-37`) and `Deferred.await(captured)` at `:48`
  only resolves if the layer is actually built by the shim. A forward-only shim
  hangs. v12 then serves job list/selection from the captured service.
- **`artifact` needs a non-empty service context and a plugin host.**
  `serveRoutes` must expose `LocationServiceMap` for
  `Context.get(server.context, ...)` at `:237`, and v11a must load the plugin from
  `enabled/opencode.json` (`:78-84`), run
  `ctx.experimental.artifact.transform` (`:44-72`), and serve provider/list/CRUD
  routes. An empty `Context.empty()` throws before HTTP.
- **`codemode-api` and `integration-policy` never call `SF`/`SR`/`SS`.** They
  build `createRoutes` directly (`codemode:27`; integration:13) and take
  `HttpRouter` from the context. v13 must patch `src/routes.ts` and provide
  `CodeModeApi.fetch` for `opencode:///api/...` (`codemode:56-83`). A fixture-only
  patch cannot reach them.
- **`session-shell` must produce the 503 from Rust, not bun.** Detect the two
  replacements (`:13-14`) and pass `noExecutionPlane=true`/`OPENCODE_RUST_NO_EXECUTION_PLANE=1`
  to the child. Rust's gate is the asserted behaviour (`:43-45,77-84`).
- **`vcs` is mostly Rust plus two fake-provider tests.** Tests 4/7 register
  `SdkPlugins` fakes (`:125-151,288-313`); v10 must capture descriptors from both
  `SR` and `SF`, then answer only the fake provider ids (`501` no initializer,
  `503` failing base). Builtin git/hg stays Rust. The Hg test is conditional on
  `Bun.which("hg")` (`:169-172`).
- **`worktree` is 4 Rust tests + 2 JS-plugin tests.** Tests at `:158` and `:240`
  read `plugins` from the project `opencode.json` (`:180-182,257-260`) and expect
  `strategy:"test-copy"`/`"target-copy"` rows and delegated creation. v10's
  worktree half must import/run those fixture packages with fake
  `ctx.worktree`/`ctx.storage`; a plain forward predicts 4/6, not 6/6.
- **`video-generate` test 1 is bun-served.** The fake video provider is a closed
  `Generate` replacement (`:51`); v9 must intercept start/status/result and blob
  content/Range/ETag/304/delete cascade, and keep the job registry keyed by
  `(dbPath, directory)` so the restart at `:112` sees the completed job. Test 2's
  blob CRUD is Rust-shaped but runs through the same `serve` helper.
- **`voice` returns a `wss://` URL but opens no socket.** The asserted catalog,
  SDP answer, and token come entirely from the closed `Voice` fake (`:87`);
  v11c must answer in bun (`:89-168`). Do not add a WS proxy for it.
- **`remote-access` mixes Rust HTTP and an upstream process leg.** Tests 1–2
  build `createRoutes` inside the test and reach Rust through the v15
  peer/host headers; test 3 calls `ServerProcess.start`, and C leaves
  `RUST_SHIM_PROCESS` unset, so it reports the policy from the upstream TS
  server. Do not cite the 3/3 as three Rust HTTP tests.
- **`cors` and `request-site` test 2 are in-process/vacuous.** `cors` imports the
  unit directly (`:2`); `request-site:75` calls `RequestSite.rejected` directly.
  Their green says nothing about Rust. `request-site` test 1 is the real
  `startServer` HTTP leg (`:15`).
- **`media` is forwarding plus raw DB seeding.** `bun:sqlite` inserts into the
  same `database` file (`:324-329`) and depends on Rust's `blob`/
  `session_message` compat views/triggers. The shim must pass `B` through
  unchanged and materialize `content` when a directory is also set (`:67-71`);
  otherwise the first test's refs/inline assertions fail.

## 8. Missing-layer triage matrix

Use this to map the first failure to the layer that is absent. "Expected when
layer present" is the per-file `T` count in §3-§5.

| Missing layer | Files affected | First failure / symptom |
|---|---|---|
| `v1` forwarding | all | request never reaches Rust, or body/query dropped |
| `v2` dedicated spawn/Scope | every `D` row; especially `skill`, `model`, `config`, `space`, `media` | shared-server fallback; 10 s probes; state leaks between files |
| `v3` `startServer` | `config`, `fs`, `mcp-route`, `request-site`, `vcs` (`SS` tests), `worktree`, `automation` test 2 | `SS` boots upstream TS or wrong directory; no Basic headers |
| `v4` password/version/DB | `heap-dump`, `push-routes`, `shell-machine-cwd`, `space`, `pty-transport`, `fetch` auth, `automation`, `media`, `video`, `artifact`, `job` | 401 vs 200, `/api/info.version`, lost restarts, 10 s fallback |
| `v5` flags/CORS | `flag`; `fetch` CORS case | `flag` 4/1 `full_codemode`; fetch preflight/headers wrong |
| `v6a` UsageLimits | `usage` | 1/2 or 2/1 (fake `get` ignored) |
| `v6b` OAuth | `fetch` OAuth trio (`:446-488`) | `fetch` 12/2; OAuth poll timeout |
| `v7` content/media/cwd | interactions (`delete`, `move`), `shell-machine-cwd`, `media`, `space`, `fetch` pending/CORS, `integration` | permission poll timeout (`delete`/`move`), inline-vs-refs, default Location mismatch |
| `v8a` Generate | `generate` | 1/1: first test 404/503 instead of fake config answer |
| `v8b` SessionExecution | `session-diff` | 0/1: no assistant row/wake |
| `v9` video | `video-generate` | 1/1: first test stays `running` or blob legs 404 |
| `v10` SdkPlugins/VCS/worktree | `vcs`, `worktree` | `vcs` 4/2; `worktree` 4/2 (plugin strategies missing) |
| `v11a` artifact | `artifact` | 0/1: `Context.get` throws / no `s3` provider |
| `v11b` session-shell | `session-shell` | 0/2: 204/200 instead of 503 |
| `v11c` voice | `voice` | 0/1: empty `data` catalog |
| `v12` Job | `job` | timeout at `Deferred.await(captured)` (`:48`) |
| `v13` `createRoutes` forwarder | `integration-policy`, `codemode-api` | 0/1 each: TS `createRoutes` is the SUT / `opencode://` self-route missing |
| `v14` SSE destroy-on-close | `space` | 1/1: reconnect race `stream_not_found` |
| `v15` peer/host forwarder | `remote-access` | 2/1 or 0/3: spoofed peer stays loopback / original `Host` missing; set `RUST_SHIM_TRUST_PEER=1` (child `OPENCODE_RUST_TRUST_PEER_HEADER=1`) |
| `P3` process gate | `automation` test 3, `push-routes`, `pty-transport` (when Rust-evidence desired) | automation 2/1; push/pty run TS and are vacuous |
| `FD` fd proxy | `fs` test 4 | 3/2 at `fs.test.ts:405` (`Expected: 1, Received: 0`) |
| `SR` fake context / plugin wrapper | `artifact`, `vcs` | `Context.get` throws or fake provider ids unregistered |
| `SS` fixture password/version | `config`, `fs`, `mcp-route`, `request-site`, `vcs`, `worktree` | unauthenticated requests / wrong `/api/info` |
| `cors`/`request-site` direct units | `cors`, `request-site` test 2 | green is vacuous; never attribute it to Rust |

## 9. Rebuild acceptance checks

1. Per-layer targeted runs are in `docs/r19-harness-restore.md` §4.15. Run them
   sequentially from `packages/server`; never from the upstream root.
2. A full run must match the §1 totals: A `44/0`, B `42/0`, C `23/0`
   (or `24/0` when `hg` is installed), with zero harness errors.
3. With `RUST_SHIM_DEBUG=1`, every directory/password file must show a dedicated
   spawn line and **no** `falling back to` line. A green file reached through the
   shared server is not evidence for that file's isolation-sensitive asserts.
4. `RUST_SHIM_PROCESS=1` must be set for the Rust-evidence variants of
   `automation`, `push-routes`, and `pty-transport`; B's default green for
   `pty-transport` is the TS fallback and is intentionally vacuous.
5. `RUST_SHIM_OAUTH=0 scripts/upstream-b.sh fetch` should fail only the three OAuth
   tests; the other 11 stay green. `RUST_SHIM=0` should restore upstream TS
   behaviour and is a diagnostic, not an acceptance gate.
6. Check for leaked dedicated children/listeners after each run:
   `ss -ltn | grep -E ':1[45][0-9]{3}'` and `pgrep -af opencode-rust`; the
   Scope finalizer, not the exit handler, is what cleans up under `bun test`.
7. After green, do not rewrite the strict C ledger from runner counts. Bun-served
   files (`usage`, OAuth legs, `generate` fake leg, `session-diff`, `video`,
   `artifact`, `voice`, `job`) remain operational passes, not Rust parity
   evidence.

## 10. Source anchors

- Runner lists/env: `scripts/upstream-a.sh:56,74-94,234-250,502`;
  `scripts/upstream-b.sh:60-67,80-94,236-251,527`;
  `scripts/upstream-c.sh:74,84,95-105,247-256,523`.
- Upstream harness: `packages/server/src/fetch.ts:22-29,91-93,334-336`;
  `packages/server/src/process.ts:56-64`;
  `packages/server/src/routes.ts:177-187`;
  `packages/server/test/fixture/server.ts:5-20`;
  `packages/server/test/fixture/routes.ts:13-37`;
  `packages/server/test/fixture/interactions.ts:3-9,24-67`.
- Scope/runner isolation: `packages/core/test/lib/effect.ts:31-47,59-60`;
  `packages/core/script/test.ts:20-41`.
- Companion implementation contract: `docs/r19-harness-restore.md` §2-§4 and
  §6.4.
- Prior measured evidence used only for cross-checks: `docs/upstream-shim.md`
  (v1/v2/v3/v5), `docs/r10-fetch-notes.md` (v5/fetch), `docs/r11-structural.md`
  (v6-v8, fd, automation, C tally), `docs/r12-cclass-run.md` (video/worktree
  ceilings), `docs/r17-remaining.md` (v12/artifact/voice ledger),
  `docs/r18-createroutes.md` (v13).

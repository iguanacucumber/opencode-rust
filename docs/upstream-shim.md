# Upstream shim: real upstream tests against the Rust server

Round 2 subagent 1/12. Upstream: `/tmp/opencode/upstream` @ `d98c6c1 release: v2.5.1`,
sparse-checkout originally `packages` only. Task brief said 74 test files; actual checkout has
**69** `packages/server/test/*.test.ts` (75 files total in that dir incl. fixtures).

No files edited under repo `src/`. Patches are upstream-only (`/tmp/opencode/upstream/**`) plus this doc.

## Headline

- Install: **ok** (after one sparse-checkout fix, see below).
- Tests run: **yes** — 2 files, 3 tests. Result: **0 pass / 3 fail**.
- Shim transport proven: requests reach Rust, Rust responses decode against upstream schemas in
  `session-create` (failure is after decode, at assertion level — i.e. real Rust parity gaps, not plumbing).

## Patches applied (upstream only, 3 files, +56/-33)

`git -C /tmp/opencode/upstream diff --stat` at end of run:

```
 packages/server/src/fetch.ts           | 27 +++++++++++++++++++---
 packages/server/test/fixture/routes.ts | 42 ++++++++++++++++++++--------------
 packages/server/test/fixture/server.ts | 20 ++++++----------
 3 files changed, 56 insertions(+), 33 deletions(-)
```

### 1. `packages/server/src/fetch.ts` — `makeWithContext` (hence `make`)

- Added `rustTestURL()` = `process.env.RUST_TEST_URL ?? "http://127.0.0.1:14301"` (trailing `/` stripped).
- Added `rustForward(request)`: rewrites any origin (tests use `http://opencode.local`) to
  `RUST_TEST_URL + pathname + search`, copies headers minus `host`/`content-length`, buffers the
  request body via `arrayBuffer()` (GET/HEAD: no body), `fetch(..., {redirect:"manual"})`, returns the Response as-is.
- `makeWithContext` now returns `{handler: rustForward, context: Context.empty()}` and does **not**
  build the TS route layer (`options`/`boot` voided). `make` delegates to `makeWithContext`, so it is patched via that path.
- Consequence: callers reading services from `context` break (empty context) — see classification C.

### 2. `packages/server/test/fixture/routes.ts` — `serveRoutes` + `pluginsLoaded`

- Standalone `pluginsLoaded(ctx, dir)` → `Effect.succeed(undefined)` no-op.
- `serveRoutes(options, overrides)`: same forwarding handler (local copy of `rustForward`),
  returns `{context: Context.empty(), handler, fetch: (input, init) => rustForward(new Request(input, init)),
  pluginsLoaded: () => Effect.succeed(undefined)}`. `fetch(URL)` use (model.test) works via `new Request(URL)`.

### 3. `packages/server/test/fixture/server.ts` — `startServer`

- No longer spawns `ServerProcess`. Returns `{base: RUST_TEST_URL ?? "http://127.0.0.1:14301", headers: {}}`.
- Password/database/config options of the original are gone (Rust server is the shared fixture: one DB, one config).

## Rust server

```bash
rm -f /tmp/opencode/shim.db
OPENCODE_RUST_PORT=14301 OPENCODE_RUST_DB=/tmp/opencode/shim.db \
  timeout 1800 ./target/debug/opencode-rust > /tmp/opencode/rust-shim.log 2>&1   # background
```

Existing `target/debug/opencode-rust` used as-is (no rebuild). Log line: `opencode-rust listening on
http://127.0.0.1:14301 db=/tmp/opencode/shim.db`. Verified with curl at start:
`GET /api/session` → 200 `{"cursor":{...},"data":[]}`; `GET /api/model` → 200 (global catalog).
Server was left running after the test runs, then self-terminated via the 1800s `timeout`
(SIGTERM, exit 143, confirmed 14301 unreachable afterwards). Restart with the command above to re-run.

## Install

1st attempt (`nice -n 10 bun install --ignore-scripts` in upstream root) **failed**:

```
error: patch file not found: 'patches/@ai-sdk%2Fgoogle@3.0.73.patch'
To recreate it ... run: bun patch --commit @ai-sdk/google@3.0.73
```

Root cause: sparse-checkout contained only `packages`; root `package.json:160+` `patchedDependencies`
references 22 files under `patches/`. Fix (upstream-only, no source change):
`git sparse-checkout add patches` → sparse list now `packages`, `patches` (22 patch files present).

Retry (600s budget, `nice -n 10`): **ok — 1382 packages installed in 14.09s, exit 0**
(only unsupported-platform skip warnings). Side effect: install rewrote `bun.lock` in the sparse tree
(908 lines changed); restored with `git checkout -- bun.lock` after tests so the patch set stays at 3 files.
Note a future `bun install` in this sparse tree will re-mutate `bun.lock` and needs `patches` in sparse-checkout.

## Running tests (invocation deviation, forced by upstream)

The brief's `bun test packages/server/test/<file>` from repo root fails immediately:

```
Failed to scan non-existent root directory for tests: "/tmp/opencode/upstream/do-not-run-tests-from-root"
```

Upstream root `bunfig.toml` sets `[test] root = "./do-not-run-tests-from-root"` precisely to block root runs.
Correct upstream invocation is from `packages/server` via its own runner (`packages/server/package.json`
`"test": "bun run ../core/script/test.ts"`), which isolates HOME/XDG per invocation and spawns
`bun test --only-failures --timeout=30000 <args>`:

```bash
cd /tmp/opencode/upstream/packages/server
RUST_TEST_URL=http://127.0.0.1:14301 nice -n 10 bun run ../core/script/test.ts test/session-create.test.ts
RUST_TEST_URL=http://127.0.0.1:14301 nice -n 10 bun run ../core/script/test.ts test/model.test.ts
```

Logs: `/tmp/opencode/test-session-create.log`, `/tmp/opencode/test-model.log`,
`/tmp/opencode/bun-install.log`, `/tmp/opencode/rust-shim.log`.

## Per-file results

### `session-create.test.ts` — 0 pass / 2 fail (5 expect() calls, 342ms)

Failure 1 — `creates a child at its parent's location and lists it under the parent` (:37):

```
expect(child).toMatchObject({ parentID: parent.id, location: parent.location })
Received child has no "parentID" (Rust created it with agent/model/projectID/time/title "Child",
location=/home/user/projects/opencode-rust). Schema decode of create + list responses passed.
```

Failure 2 — `returns not found when creating a child of a missing session` (:59):

```
expect(response.status).toBe(404) — Expected: 404, Received: 200
```

### `model.test.ts` — 0 pass / 1 fail (2 expect() calls, 101ms)

Failure 1 — `lists configured models filtered by type` (:42):

```
expect(body["data"].some(m => m.providerID === "custom" && m.id === "chat")).toBeTrue()
Received: false   (status 200 and data-array shape passed at :37-39)
```

The test writes `opencode.json` with provider `custom`/model `chat` into a fresh tmp config dir and passes
`location[directory]=<tmp>` + `serveRoutes({config:{directory: tmp}, models:{fetch:false}})`. The shim
discards all options; the shared Rust server serves its startup directory/global catalog, so `custom` is absent.

## Classification list

- **A — RUST-GAP (real parity bugs, fix in Rust):**
  - `session-create` #1: `POST /api/session` ignores `parentID` (child not linked, parent's location not inherited).
  - `session-create` #2: missing `parentID` must yield `404 {_tag:"SessionNotFoundError", sessionID}`; Rust returns 200.
- **B — SHIM-ISOLATION (harness limit, not necessarily Rust bugs):**
  - `model.test.ts`: per-test tmp config dir / `location[directory]` never reaches Rust (single shared server,
    options voided). Any test relying on `:memory:` DB, per-test config files, password, or `models:{fetch:false}`
    isolation will misbehave similarly; shared `/tmp/opencode/shim.db` also carries state across runs (delete it for a clean slate).
- **C — SHIM-CONTEXT (empty placeholder context):** tests calling `Context.get(server.context, …)` /
  `Effect.provide(...context)` / `makeWithContext(...).context` will fail before/at service lookup.
  Grep at run time found 6 such files: `artifact`, `client-mcp`, `defect-response`, `machine-iroh`,
  `machine-workspace-routes`, `workerd-machine-link`. (2 files use `makeWithContext` directly: `session-shell`, `workerd-machine-link`.)
- **D — SHIM-TRANSPORT (forwarding handler limits):** request body is buffered (`arrayBuffer`), responses are
  plain fetch passthrough. WebSocket/PTY socket tests, streaming/duplex uploads, and SSE long-poll behaviors
  cannot work through `fetch` upgrade-less forwarding; expect failures unrelated to route parity.
- **E — NOT RUN:** the other 67 `*.test.ts` files. Fixture usage counts (grep, run time):
  `ServerFetch.make` 27 files, `serveRoutes` 8, `startServer` 7
  (`automation, config, fs, mcp-route, request-site, vcs, worktree`), `pluginsLoaded` 6.
  `startServer` files get `{base, headers:{}}` — tests expecting the upstream `authorization: Basic opencode:secret`
  header or fresh per-test server state need the Rust server to be unauthenticated and disposable per test (restart with fresh DB).

## Re-running two files

Restart Rust with a fresh DB (command above), then the two `bun run ../core/script/test.ts …` commands above.
Expected until Rust fixes land: session-create 0/2 (A), model 0/1 (B).

## Round 3 A-class run — 2026-12-12 20:30 +04

Script: `scripts/upstream-a.sh` (bash only, `nice -n 10`, sequential). Builds nothing by
default (assumes `target/debug/opencode-rust` exists); `--build` optionally runs
`CARGO_BUILD_JOBS=2 nice -n 10 cargo build` first. This run used the existing binary as-is
(no `--build`): `/home/user/projects/opencode-rust/target/debug/opencode-rust`.

How: starts the Rust server on `${RUST_TEST_PORT:-14301}` (14301 used) with a temp DB
(`/tmp/tmp.fr6M0QbFGt/opencode-rust.db`), waits on `/api/info`, then from
`/tmp/opencode/upstream/packages/server` runs each file as
`RUST_TEST_URL=http://127.0.0.1:14301 nice -n 10 bun run ../core/script/test.ts test/<f>.test.ts`,
parses the bun pass/fail summary per file, and kills the server via trap + `fuser -k 14301/tcp`
(port verified free afterwards). Logs retained at `/tmp/tmp.fr6M0QbFGt/logs/` (+ `server.log`);
full run log `/tmp/opencode/upstream-a-run.log`. Script exit code 1 (test failures present,
no harness errors).

| File | Pass | Fail | Result |
|---|---:|---:|---|
| automation.test.ts | 0 | 3 | FAIL |
| config.test.ts | 0 | 9 | FAIL |
| env-secret.test.ts | 0 | 1 | FAIL |
| heap-dump.test.ts | 0 | 2 | FAIL |
| mcp-route.test.ts | 0 | 2 | FAIL |
| message.test.ts | 0 | 2 | FAIL |
| permission-duplicate-id.test.ts | 1 | 0 | PASS |
| permission-saved.test.ts | 1 | 0 | PASS |
| push-routes.test.ts | 2 | 0 | PASS |
| session-create.test.ts | 2 | 0 | PASS |
| session-delete-interactions.test.ts | 0 | 1 | FAIL |
| session-form.test.ts | 0 | 1 | FAIL |
| session-import.test.ts | 0 | 7 | FAIL |
| session-move-interactions.test.ts | 0 | 1 | FAIL |
| session-unarchive.test.ts | 3 | 0 | PASS |
| session-update.test.ts | 2 | 0 | PASS |
| shell-machine-cwd.test.ts | 0 | 2 | FAIL |
| skill.test.ts | 0 | 1 | FAIL |
| model.test.ts | 1 | 0 | PASS |
| **Total** | **12** | **32** | no harness errors |

Totals: 19 files, 44 tests — **12 pass / 32 fail**, 0 ERR; 7/19 files fully pass,
12/19 files have failures. Versus Round 2 above: `session-create` now 2/0 (was 0/2, class A)
and `model` now 1/0 (was 0/1, class B).

## Round 4 shim v2 — per-config-directory dedicated Rust processes — 2026-12-12

Upstream-only patches (repo `src/` untouched, no cargo build; existing
`target/debug/opencode-rust` used as-is). On top of the v1 shim, 2 files changed:
`packages/server/src/fetch.ts` and `packages/server/test/fixture/routes.ts`
(`fixture/server.ts` unchanged from v1). Runs: shared Rust on 14301 (temp DB) for
fallback/no-config paths, `nice -n 10`, sequential, via `/tmp/opencode/r4-run.sh`;
logs `/tmp/opencode/r4-before.log`, `/tmp/opencode/r4-after.log`, `/tmp/opencode/r4-fallback.log`.

### Mechanism

- `fetch.ts` exports `spawnDedicatedRust(directory)`: spawns
  `$RUST_BIN ?? /home/user/projects/opencode-rust/target/debug/opencode-rust` with
  `OPENCODE_RUST_DIRECTORY=<directory>`, `OPENCODE_RUST_DB=<mkdtemp opencode-rust-shim-*/opencode-rust.db>`,
  `OPENCODE_RUST_PORT=<probed free port, rotating hint 14601..15600 + in-process reserved set>`,
  `OPENCODE_RUST_HOST=127.0.0.1`; stdout/stderr drained; readiness = poll `GET /api/info`
  every 50ms up to 10s. `stop()` = SIGTERM (3s) → SIGKILL (1s), then temp DB dir removed.
  Node builtins are dynamically imported so workerd embedders never load `node:child_process`.
- Trigger is exactly `options.config?.directory` (per brief). `makeWithContext` (hence `make`)
  spawns via `Effect.promise` and registers `stop` with `Effect.addFinalizer`;
  `serveRoutes` (which imports the shared helper from `src/fetch.ts`, so both paths share one
  port registry) acquires via `Effect.acquireRelease`. Both register on the caller's Scope.
  Guard deviation: if no `Scope` is in context, the dedicated process is stopped immediately
  and the shared server is used (preserves shim v1 unscoped tolerance instead of failing).
- Any spawn failure (binary missing, no free port, early exit, readiness timeout) silently
  falls back to shared `RUST_TEST_URL` (one diagnostic line with `RUST_SHIM_DEBUG=1`).
  No-`config.directory` callers keep v1 behavior byte-for-byte — including `config.content`-only
  callers, which is why move/delete below are unchanged (see discrepancy note).

### Before / after (same binary, same shared-server setup)

| File | Before | After | Note |
|---|---:|---:|---|
| skill.test.ts | 0/1 | **1/0** | was 404 at `skill.test.ts:44` (file route, shared dir); dedicated dir serves `body\n`, other/missing/traversal cases all pass (11 expects) |
| session-move-interactions.test.ts | 0/1 | 0/1 | unchanged: 5s `TimeoutError` in `waitForAskPermission` — never reaches move (see below) |
| session-delete-interactions.test.ts | 0/1 | 0/1 | unchanged: same 5s timeout before delete |
| config.test.ts | 2/7 | 2/7 | unchanged; first test still fails at `:44` (`document` undefined) — see below |
| model.test.ts (extra regression) | 1/0 (Round 3) | 1/0 | `serveRoutes` directory path still passes with dedicated spawn |
| session-create.test.ts (extra regression) | 2/0 (Round 3) | 2/0 | `make` without `config.directory` → shared path unchanged |

Totals for the 4 brief files: before **2 pass / 10 fail** → after **3 pass / 9 fail**.

### Discrepancies / remaining blockers (measured, not assumed)

- **Move/delete never reach the move/delete routes.** Their fixture `options`
  (`test/fixture/interactions.ts`) sets `config.content` (shell-ask permission), not
  `config.directory`, so shim v2 does not spawn for them — identical to before by design.
  Failure is `waitForAskPermission` ← `GET /api/agent`: Rust's builtin `build` agent has only
  `{"*","*","allow"}` (verified by direct probe), so the shell-ask rule never appears → 5s timeout.
  Direct probe of the move route on a dedicated instance: `POST /api/session/{id}/move` → **405**
  (no such route), confirming the brief's expectation for *after* the permission blocker is fixed
  (Rust-side: honor config permissions in `discover_agents`, or shim-side decision to materialize
  `config.content` — both out of this brief's stated trigger).
- **config.test.ts shows no progress — by scope, not regression.** It uses `startServer`
  (`fixture/server.ts`, untouched per brief), which still points at the shared server whose
  directory is the runner temp dir. First test fails identically before/after at `:44`
  (no document entry with `path == <project>/opencode.json`): Rust `get_config` ignores
  `location[directory]` and returns one path-less document for its startup directory.
  (Round 3 recorded config 0/9 on an older binary; this run measured 2/7 both before and after.)
- **Fallback proven:** `RUST_BIN=/nonexistent/opencode-rust` + skill → debug line
  `binary not found … falling back to http://127.0.0.1:14301`, then the exact baseline
  failure (404 at `:44`, 0/1).
- **make(directory) spot-check:** `fetch.test.ts` after-only (no before count taken):
  3 pass / 11 fail in 11.12s, no hang; its first two tests use `make({config:{directory}})`.
  Failures are Rust parity assertions (e.g. `LocationNotFoundError` semantics), not spawn errors.
- **Leaks/cost:** no listeners on 146xx after any run (`ss` checked; Scope-close kill works).
  Dedicated spawn adds ~0.8s startup per server (skill file: 1244ms vs 104ms baseline);
  readiness timeout is 10s, inside the 30s runner test timeout. Direct-manual-probe of a
  dedicated instance also matched test expectations: skill file 200 `body\n`, missing file
  404 `FileNotFoundError`, missing skill 404 `SkillNotFoundError`, `%ZZ` 404, `..%2Fsecret` 404.

## Round 4 final A-class run (2026-12-12, fresh DB per file, dedicated per-make servers)

`scripts/upstream-a.sh` against rebuilt binary: **42 pass / 2 fail of 44 tests (19 files), 17/19 files fully pass.**

Remaining failures are shim-structural, not Rust HTTP parity:
- `automation.test.ts` test 3: seeds automations via shim (Rust in-memory), then boots two real TS `ServerProcess` servers sharing a sqlite file and expects them to see the automation. TS servers never see Rust state.
- `heap-dump.test.ts` test 2: pre-request `fs.rm(log)` throws ENOENT because the TS Global layer that would create the log dir in-process is discarded by the shim.

Everything else passes, including session-move/delete-interactions (per-make dedicated servers + config.content materialization + config permission overlay) and message pagination (fresh DB per make).

## Round 6 shim v3 — `startServer` dedicated spawn + opt-in dev flag channel (subagent 8/24, 2026-12-12)

Upstream-only patches (repo `src/` untouched, no cargo build; existing
`target/debug/opencode-rust` used as-is). Two files touched this round:
`packages/server/test/fixture/server.ts` (rewritten as shim v3) and
`packages/server/src/fetch.ts` (small additions: `pid` on `RustDedicatedServer`, channel gate).
Runner: `/tmp/opencode/r6-8/run-fs.sh` — shared Rust on 14301 (temp DB) started for every run
(fallback target), `nice -n 10`, sequential, from `packages/server` via
`bun run ../core/script/test.ts test/fs.test.ts`. Logs under `/tmp/opencode/r6-8/<label>-*/logs/fs.log`.

### Patches

- **`fixture/server.ts` — `startServer(directory)` now spawns dedicated.** Creates the
  directory if needed (`mkdirSync(directory, {recursive:true})`, best-effort — upstream
  `ServerProcess.start` accepts a not-yet-created config dir; fs tests pass `<tmp>/config`,
  which they never create), then `spawnDedicatedRust(directory)` from `src/fetch.ts` and
  returns `{base: dedicated.base, headers: {}}`. Spawn failure falls back to the shared server
  (`{base: rustTestURL(), headers: {}}`) — proven below. This covers all `startServer` files
  (automation, config, fs, mcp-route, request-site, vcs, worktree), not just fs.
- **Lifecycle (deviation from brief, measured):** brief assumed `startServer` has no Scope.
  It does when called from `it.live`/`it.effect`: bodies run under `Effect.scoped`
  (`packages/core/test/lib/effect.ts:35`), and every current `startServer` caller uses
  `it.live`. So, mirroring `makeWithContext` (`src/fetch.ts`) / `serveRoutes`
  (`fixture/routes.ts`): if `Scope` is in context, stop is registered with
  `Effect.addFinalizer` (runs at test end). As fallback for unscoped callers, servers are also
  collected in a module-level set stopped from a single `process.on("exit", …)` handler
  registered once (leak-until-exit acceptable per brief; bun exits after the run). Why both:
  measured under `bun test`, the exit handler does **not** fire on normal completion — both an
  async-only variant and an async+`spawnSync("kill","-TERM",pid)` variant left all 5 fs servers
  alive (PPID 1, still answering on 14601–14605). In a plain bun script with explicit
  `process.exit(0)` the handler does fire and the synchronous kill works. The Scope finalizer
  is therefore the load-bearing cleanup; exit handler is belt-and-braces.
- **`src/fetch.ts` — `pid`:** `RustDedicatedServer` gains optional `pid` (child pid), returned
  by `spawnDedicatedRust`, so the fixture's exit handler can SIGTERM synchronously.
- **`src/fetch.ts` — flag channel, opt-in only:** spawn env adds
  `OPENCODE_RUST_CHANNEL=dev` **only** when harness env `RUST_SHIM_CHANNEL=dev`
  (`...(process.env.RUST_SHIM_CHANNEL === "dev" ? {OPENCODE_RUST_CHANNEL: "dev"} : {})`).
  Rationale: upstream fixture boots with app version `test-version` (dev-like flag defaults
  upstream), but Rust reads `OPENCODE_RUST_CHANNEL` with unset ⇒ `latest` ⇒ flags default off
  (`src/config.rs` `flag_channel`/`flag_on_by_default`). Setting dev unconditionally would flip
  flag defaults for every shim run, so it stays opt-in. Note an explicitly inherited
  `OPENCODE_RUST_CHANNEL` still passes through via `...process.env`. **Not flag-run this round**
  (subagent 9): plumbing only, verified by spawning dedicated servers from a probe script
  (`/tmp/opencode/r6-8/channel-probe.ts`) and reading `/proc/<pid>/environ` — unset ⇒ no
  `OPENCODE_RUST_CHANNEL` line; `RUST_SHIM_CHANNEL=dev` ⇒ `OPENCODE_RUST_CHANNEL=dev`.

### fs.test.ts before / after (same binary, same shared-server setup)

| Run | Pass | Fail | Expects | Note |
|---|---:|---:|---:|---|
| Before (v1 shared fixture) | 0 | 5 | 8 | test 1 fails `:45` location = shared dir; tests 2–5 fail 404 / 503-expected-404 |
| After v3, exit-handler only, no mkdir | 0 | 5 | 7 | test 1 fails earlier, `:43` status 404 (startup `<tmp>/config` did not exist); 5 servers leaked |
| After v3 final (mkdir + Scope finalizer) | 0 | 5 | 8 | test 1 fails `:45` location = `<tmp>/config` (startup dir) vs expected `…/root/current`; tests 2–5 identical 404s; **no leaked servers** (14601–14606 all down after) |
| Fallback (`RUST_BIN=/nonexistent`, `RUST_SHIM_DEBUG=1`) | 0 | 5 | 8 | debug `binary not found … falling back to http://127.0.0.1:14301`; identical to Before |

**No fs improvement — by Rust location handling, not shim isolation.** Direct probe of a
dedicated instance (startup dir `…/config`, sibling `…/project/file.txt` created):
`GET /api/fs/read/file.txt?location[directory]=…/project` → 404 `FileNotFoundError`;
`GET /api/fs/list?path=.&location[directory]=…/project` → 200 with
`location.directory = …/config` and empty data. Rust fs routes ignore `location[directory]`
and serve the startup directory; upstream loads the requested location per request.
`startServer(<tmp>/config)` is upstream's *config* directory, so dedicated spawn faithfully
reproduces the TS boot but cannot make `…/project` the served location. Classification:
**A — Rust gap** (fs read/list/watch must honor `location[directory]` / dynamic Location
loading; also blocks test 1's MCP-reuse/`/api/debug/location` expectations). Shim-side there is
nothing left to fix for fs here; config/mcp-route/vcs/worktree/request-site files, whose
startup directory *is* the test directory, should benefit from v3 even though fs does not.

### Round 6 usage notes for later subagents

- Flag runs (subagent 9): prefix the harness with `RUST_SHIM_CHANNEL=dev` to get dev-channel
  flag defaults on **dedicated** spawns (`make`, `serveRoutes`, `startServer` all share
  `spawnDedicatedRust`). The shared 14301 server is unaffected (spawned outside the shim) —
  start it with `OPENCODE_RUST_CHANNEL=dev` yourself if a fallback/shared path must match.
- Without `RUST_SHIM_CHANNEL=dev`, behavior is byte-identical to shim v2 for `make`/`serveRoutes`.
- Leak check after the final fs run: `ss`/curl on 14601–14606 all down, no `opencode-rust`
  processes with shim-owned ports (other concurrent subagents' 14809/14810 servers untouched).

## Round 9 shim v5 — flag overrides, CORS materialization, auth readiness (subagent 1/24, 2026-12-12)

Upstream-only patches (repo `src/` untouched, no cargo build; existing
`target/debug/opencode-rust` used as-is). Files touched this round:
`packages/server/src/fetch.ts`, `packages/server/test/fixture/routes.ts` (flag forwarding),
`packages/server/test/fixture/server.ts` (comment only). Overall upstream diff vs HEAD
(incl. prior rounds): 3 files, +380/-35. Runner: `/tmp/opencode/r9-1/run.sh` — shared Rust
fallback on 17431 (temp DB), `nice -n 10`, sequential, from `packages/server` via
`bun run ../core/script/test.ts test/<f>.test.ts` with `OPENCODE_FLAGS` /
`OPENCODE_RUST_CHANNEL` / `RUST_SHIM_CHANNEL` unset; logs
`/tmp/opencode/r9-1/logs/{before,after,regression}-<file>.log`.

### (a) Flag overrides — boot param is opaque; `Flag.Overrides` service is the translatable channel

- `BootOptions.overrides` (`fetch.ts:19`) is `LayerNode.Replacements`: `ReplacementValue`
  objects whose only payload is `{source, target}` behind `Symbol(LayerNode.Replacement)`
  (`packages/util/src/effect/layer-node.ts:181-188`), target being an arbitrary Effect
  `Layer`/node. Probe (synthetic `Flag.node.replace(Layer.succeed(Flag.Service, …))`):
  `Object.keys` = [], own symbols = `[Symbol(LayerNode.Replacement)]`,
  `JSON.stringify` = `{}`, source/target name `@opencode/Flag`, target definition
  `{kind:"layer", implIsLayer:true}`. There is no enumerable flag string to translate —
  extracting one would require building arbitrary replacement layers (dependencies,
  acquisition, side-effects), so boot overrides remain untranslated (debug line via
  `RUST_SHIM_DEBUG` when non-empty). This matches actual usage: no server test passes flags
  via boot/serveRoutes `overrides` (they carry `Global`/`Generate`/`Job`/`Voice`/… nodes).
- The recognizable channel flag.test.ts actually uses is
  `ServerFetch.make({...}).pipe(Effect.provideService(Flag.Overrides, input.overrides))`
  (`flag.test.ts:26`), where `Flag.Overrides` is a `Context.Reference<string|undefined>`
  defaulting to `process.env.OPENCODE_FLAGS` (`packages/core/src/flag/resolve.ts:17-19`;
  probe verified `serviceOption` = `Some("full_codemode")` when provided, `Some(undefined)`
  when provided-undefined or unset). `makeWithContext` now reads it via
  `Effect.serviceOption(Flag.Overrides)`: string → child `OPENCODE_FLAGS` verbatim
  (`key`/`-key`/`all`/lists; Rust `parse_flag_overrides` mirrors upstream), explicit
  `undefined` → `""` (clears inherited harness env, upstream `resolve` semantics), `None`
  → inherit. `spawnDedicatedRust` gained a 5th positional `flags?: string` set after
  `...process.env`. `serveRoutes` (fixture/routes.ts) forwards the same way; `startServer`
  has no options surface (inherits).
- Options-level equivalents already forwarded pre-v5 and unchanged: `options.app.channel`
  → `OPENCODE_RUST_CHANNEL` (dev/latest defaults in Rust `flag_channel`), and
  `experimental.*` via config.content / per-request project `opencode.json` (Rust reads
  per location). No `ServerOptions` flag field exists to translate.

### (b) CORS — `options.cors` merged only on the materialize-from-content branch

- `options.cors` exists: `HttpListenerOptions.cors?` (`src/options.ts:64`), spread into
  `ServerOptions` (:67-72). Rust side reads its extra allowlist from the top-level `cors`
  array of the startup directory's merged `opencode.json` (`src/main.rs`
  `cors_and_site_middleware`: `config.load(raw).get("cors")`).
- `materializeConfigContent(content, cors)` now merges a non-empty `options.cors` into the
  written JSON (union+dedupe with any existing `cors` array; absent content →
  `{"cors":[…]}`; non-object/unparseable content written unchanged with a debug line).
  This branch runs only when `config.directory` is absent — fetch.test's custom-CORS case
  (`fetch.test.ts:277-281`, `password:"secret"`, `cors:["http://192.168.1.10:3001"]`, no
  directory) depends on exactly this. With `config.directory` the shim writes nothing into
  the caller's directory (per brief; a caller/test wanting CORS there writes `cors` into
  its own `opencode.json`). `cors.test.ts` is a pure unit test of `isAllowedCorsOrigin` —
  never spawns, unaffected. `serveRoutes` only spawns for `config.directory`, so no CORS
  materialization there either.
- Direct Rust probe (temp dir with `{"cors":["http://192.168.1.10:3001"]}`, password set):
  allowed-origin preflight → `access-control-allow-origin: http://192.168.1.10:3001`;
  untrusted origin → no ACAO; allowed-origin GET → ACAO present. Remaining fetch.test
  failures inside that case are Rust parity, not shim: preflight status 200 vs upstream 204
  (`fetch.test.ts:299`), fixed allow-headers list vs echoed `authorization` (:301),
  untrusted preflight 405 vs 204-without-ACAO.

### (c) Password verification + collateral readiness fix

Password forwarding itself (r8) works, but the dedicated-spawn readiness probe did not:
with a password, unauthenticated `GET /api/info` always returns 401, so `response.ok`
never passed, every password spawn burned the 10s budget, and silently fell back to the
shared unauthenticated server. Probe now sends `Basic opencode:<password>` and treats a
bare 401 as ready. Measured on fetch.test (below): auth case 10041ms → 55ms, custom-CORS
case 10040ms → 54ms, file 27.18s → 7.21s. This also un-breaks `startServer`'s fixed
`"secret"` spawns (fixture/server.ts, comment updated).

### Before / after counts

| File | Before | After | Note |
|---|---:|---:|---|
| flag.test.ts | 4 pass / 1 fail | **5 pass / 0 fail** | only failure was "lets OPENCODE_FLAGS override config" (`:68` `full_codemode` false vs true); now passes both `full_codemode` and `-full_codemode` subcases. Expects 7 → 8. |
| fetch.test.ts | 5 pass / 9 fail | 5 pass / 9 fail | same 9 tests fail, but auth/CORS cases now run against dedicated servers (see below). Expects 584 → 587, 27.18s → 7.21s. |

fetch.test deltas by case:

- **Auth** ("enforces Basic auth", `fetch.test.ts:209`): before — denied request got 200
  from shared fallback, failed `:214` (401 expected) after 10041ms. After — denied 401 ✓,
  authorized 200 ✓, `ServerInfo` decode ✓, fails only `:227` `body.version`:
  expected `"test-version"`, Rust `"0.1.0"` (Rust gap, out of this brief). **Password
  forwarding verified working.**
- **Custom CORS** (`fetch.test.ts:275`): before — 10040ms shared fallback, preflight 405
  vs 204 at `:299`. After — dedicated with materialized `cors`, preflight 200 vs 204 at
  `:299` (ACAO itself verified by direct probe above).
- Other 7 fetch failures unchanged (LocationNotFound/deleted-dir semantics, OpenAI OAuth
  ports 1455/1457 timeouts, session view/pending parity) — identical assertions before/after.

Regression spot-checks after (not run before this round; known-passing since Round 4/6):
`skill.test.ts` 1/0, `model.test.ts` 1/0 (both `serveRoutes`), `session-create.test.ts`
2/0 (`make` shared/dedicated path with explicit `OPENCODE_FLAGS=""`). No leaked listeners
on 146xx/17431 after any run (`ss` checked).

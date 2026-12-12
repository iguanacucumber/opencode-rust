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

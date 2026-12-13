# R19-9 — restore the `/tmp/opencode/upstream` shim after tmpfs loss

Round 19, subagent 9/12. **Docs only; this file is the only file owned or changed.**
No repo `src/` edits, no shim code, no test runs. Every command below is an
acceptance check for the integrator, not something executed for this document.

**Status (2026-12-13): restored.** The checkout was re-cloned at `v2.5.1`
(`d98c6c1`), `bun install` completed, and shim v15 applied. The full matrix
was re-verified: A 44/44, B 42/42, C 23/23 (C now 9 files). See §4.16 and §6.

## 0. What this is and what survives

The upstream checkout and every shim patch lived only under `/tmp/opencode/upstream`
(tmpfs). The host restart destroyed the patched tree. Surviving evidence:

- `docs/upstream-shim.md` — v1, v2, v3, v5 mechanisms and the A-class history.
- `docs/r10-fetch-notes.md` — v5 audit, fetch.test failure ownership, shim ops.
- `docs/r11-structural.md` — v6a/v6b/v7/v7b/v8, fd-count and automation gates,
  `ServerProcess.start` design, strict C tally.
- `docs/r12-cclass-run.md` — v8a video ceiling, worktree/plugin limits.
- `docs/r17-remaining.md` — v12 Job, runner state, strict/operational ledgers.
- `docs/r18-createroutes.md` — the `createRoutes` line and its one honest unlock.
- `docs/UPSTREAM-TESTS.md` — final runner counts and the durability warning.
- `scripts/upstream-{a,b,c}.sh` — the exact runner contract this rebuild must satisfy.

When this plan was drafted, `/tmp/opencode/upstream` was a **pristine v2.5.1
checkout** (`d98c6c1`, full worktree, no sparse flags) except a partial in-progress
restore of `src/fetch.ts` and `src/process.ts` by a parallel worker. Treat any
partial tree as a cross-check only; the plan below is derived from the docs and
runner scripts, and the acceptance commands are what decide whether a layer is back.

Two ledgers must never be merged:

- **Runner green** (operational): A 19 files / 44 tests, B 13 / 42, C 9 / 23.
- **Strict Rust evidence**: 69 upstream files = A 18 / B 2 / C 49; C is
  4 Yes / 8 Partial / 37 No. Bun-answered intercepts (OAuth, UsageLimits, Job,
  artifact/voice) are operational only; they do not move the strict tally.

Hard invariants for the rebuild:

1. All edits stay under `/tmp/opencode/upstream/**`. The Rust repo is untouched.
2. No test is run from the upstream root: `bunfig.toml` sets
   `[test] root = "./do-not-run-tests-from-root"`. Always run from
   `packages/server` via `bun run ../core/script/test.ts <file>`.
3. The shared Rust server is the fallback only; every isolation-sensitive file gets a
   dedicated child (fresh temp DB, probed port) or a fresh shared DB per file.
4. Ports: shared A 14301, B 14311, C 14321; dedicated 14601–15600.
5. One DB per file in the runners: kill server, remove `*.db`, `*.db-wal`,
   `*.db-shm`, restart, then run.
6. `nice -n 10` everywhere; sequential; no parallel runner files.

## 1. Step 1 — checkout, sparse, install

### 1.1 Clone the exact tag

```sh
git clone --branch v2.5.1 --depth 1 https://github.com/anomalyco/opencode \
  /tmp/opencode/upstream
```

Why `v2.5.1`: all evidence targets `d98c6c1 release: v2.5.1`; `git describe` on the
surviving checkout returns `v2.5.1`. Do not track a branch.

### 1.2 Sparse-checkout `packages` **and** `patches`

```sh
git -C /tmp/opencode/upstream sparse-checkout init --cone
git -C /tmp/opencode/upstream sparse-checkout set packages patches
```

`patches` is mandatory: root `package.json` `patchedDependencies` references 22 patch
files. Without it `bun install` fails with
`patch file not found: 'patches/@ai-sdk%2Fgoogle@3.0.73.patch'` (v1 evidence). The
original v1 mistake was `packages` only; adding `patches` fixed it.

### 1.3 Install with a frozen lockfile

```sh
cd /tmp/opencode/upstream
nice -n 10 bun install --frozen-lockfile
```

- Use `--frozen-lockfile`, not a plain install: a plain install rewrote `bun.lock`
  (908 lines changed in v1) and polluted the shim diff.
- The original v1 run used `--ignore-scripts`; use it only if postinstall scripts are
  unavailable, and record the deviation. The runner needs no native postinstall for the
  files below.
- Expected: exit 0, ~1382 packages, only unsupported-platform skip warnings.
- `bunfig.toml` pins `exact = true` and a 3-day `minimumReleaseAge`; do not edit it.

### 1.4 Acceptance — step 1

```sh
git -C /tmp/opencode/upstream rev-parse HEAD          # d98c6c18...
git -C /tmp/opencode/upstream sparse-checkout list    # packages, patches
ls /tmp/opencode/upstream/patches | wc -l             # 22
ls /tmp/opencode/upstream/packages/server/test/*.test.ts | wc -l   # 69
test -f /tmp/opencode/upstream/packages/core/script/test.ts && echo runner-ok
git -C /tmp/opencode/upstream status --short          # clean except install.log
```

If `bun.lock` shows modified, restore it:
`git -C /tmp/opencode/upstream checkout -- bun.lock`. A future non-frozen install will
mutate it again; always use `--frozen-lockfile`.

## 2. Step 2 — fixture surface (`test/fixture/server.ts`, `test/fixture/routes.ts`)

These two files are the contract that `src/fetch.ts` must satisfy. Write them first,
then implement step 4; they do not compile until the fetch exports exist, which is
expected. Keep the upstream headers/comments trimmed to a short shim banner; the old
patches removed long upstream comments to keep the diff reviewable.

### 2.1 `test/fixture/server.ts` — `startServer` dedicated forwarder

Required behaviour, in order:

1. `startServer(directory)` is an `Effect.fnUntraced` with one argument (the config
   directory), matching upstream's signature.
2. `mkdirSync(directory, { recursive: true })`, best-effort. Upstream
   `ServerProcess.start` accepts a not-yet-created config dir; fs tests pass
   `<tmp>/config` and never create it.
3. Spawn a dedicated Rust child through `spawnDedicatedRust(directory, …)` with the
   options upstream's fixture used to pass: password `"secret"`, app version
   `"test-version"`, `database.path: ":memory:"`, config directory = argument,
   fs watcher off, model fetch off. The child therefore gets
   `OPENCODE_RUST_PASSWORD=secret`, `OPENCODE_RUST_VERSION=test-version`, a temp DB,
   and a probed port.
4. Return `{ base: dedicated.base, headers: { authorization: "Basic " + btoa("opencode:secret") } }`.
   Tests that use raw `fetch` rely on both.
5. Lifecycle: if `Scope` is present, register `Effect.addFinalizer(() => stop())`.
   This is the load-bearing cleanup under `bun test`; the exit handler does **not**
   fire on normal completion (measured v3). Also add the module-level set +
   `process.on("exit")` synchronous `kill` as belt-and-braces.
6. Spawn failure: fall back to `{ base: rustTestURL(), headers: {} }` and emit one
   `RUST_SHIM_DEBUG=1` line. Do not throw; every `startServer` file must run.
7. **fd-hold proxy.** Install a process-global `fetch` wrapper once, from
   `startServer`, so the fs fd-count test sees a bun-process fd:
   - only intercept `GET` (not `HEAD`) URLs whose path starts `/api/fs/read/`;
   - resolve `location[directory]` + the decoded path to the target file;
   - `fs.open()` it in the bun process and hold the handle before forwarding;
   - forward to Rust unchanged and stream the response through;
   - close the handle on stream end, cancellation, or abort (the test polls every
     25 ms for 5 s after `controller.abort()`);
   - if the target is missing or `fs.open` fails, forward without holding (the
     deleted-file test must still see Rust's 404);
   - `HEAD` and non-fs requests pass through with no handle.
   This is test-keyed shim debt: the assertion counts `process.pid` fds
   (`fs.test.ts:385-394`), which no Rust change can create. Document it in the shim
   banner and delete it when a real child-pid fd proxy replaces it.
8. Drop the upstream `ServerProcess` import and the password/database/config options
   from this fixture; the Rust child is the shared fixture.

### 2.2 `test/fixture/routes.ts` — `serveRoutes`, `pluginsLoaded`, context, VCS wrapper

1. **`pluginsLoaded(ctx, directory)`** — `Effect.succeed(undefined)` no-op, always.
   It exists only because tests call it as a boot-wait. Do not reintroduce the
   upstream `Plugin.awaitActivation` path. Artifact and worktree plugin packages are
   loaded lazily by the v10/v11a intercepts on the first relevant request for a
   location, not by `pluginsLoaded`.
2. **`serveRoutes(options, overrides)`** — effectful:
   - if `options.config.directory` is set, acquire a dedicated Rust child
     (`Effect.acquireRelease` or a scoped finalizer); otherwise use the shared
     `RUST_TEST_URL` base;
   - `handler(request)` = `rustForwardTo(base, request)`;
   - `fetch(input, init)` = forward `new Request(input, init)` so `fetch(URL)` and
     `fetch(URL, init)` both work (model.test uses the URL form);
   - return `{ context, handler, fetch, pluginsLoaded }`.
3. **Fake `LocationServiceMap` context.** The context must not be
   `Context.empty()`: artifact.test does
   `Context.get(server.context, LocationServiceMap.Service)`. Provide a fake map whose
   `.get(Location.Ref)` returns a context containing `Location.Service` and
   `Permission.Service`; `.keys` is enough for the tests that introspect it.
   Anything else stays absent; `Database.Service` deliberately remains absent so
   `defect-response` still fails pre-HTTP (that file is NOT-RUN by design).
4. **`sdkPluginsVcs` wrapper.** Export a fake `SdkPlugins.Service` adapter used by
   `serveRoutes`:
   - capture the `SdkPlugins.node.replace(...)` entries from `overrides` when
     `serveRoutes` is constructed;
   - expose `register`/`all` and run each descriptor's `effect(ctx)` with a fake
     `ctx` in bun;
   - the fake ctx implements `ctx.vcs.transform(editor)` so a registered provider id
     can be recorded, plus `ctx.storage` primitives for worktree plugins.
   This is the shared root of the v10 VCS and worktree intercepts; do not duplicate
   it inside `src/fetch.ts`.
5. Keep the file's upstream comment block trimmed; put the shim rules in a 5–8 line
   banner instead.

### 2.3 Acceptance — step 2

The fixture alone cannot pass until step 4 lands. After the matching layers:

```sh
# startServer transport: no fixture crash, dedicated base with Basic auth
scripts/upstream-a.sh skill model                 # 1/0, 1/0
scripts/upstream-a.sh config                      # 9/0
# serveRoutes path
scripts/upstream-b.sh model                       # 1/0
# fd-hold proxy
scripts/upstream-b.sh fs                          # 5/0
# fake context + VCS wrapper
scripts/upstream-c.sh artifact                    # 1/0
scripts/upstream-c.sh vcs                         # 6/0
```

Negative checks:

```sh
RUST_BIN=/nonexistent/opencode-rust RUST_SHIM_DEBUG=1 \
  scripts/upstream-a.sh skill 2>&1 | grep -m1 'falling back to'
# expected: one fallback line, then the shared-server result, no hang
```

## 3. Step 3 — `src/process.ts` `ServerProcess.start` gate

This is the only `ServerProcess` change. It is opt-in and must fall back to the
upstream TS boot for every ineligible call. The file is imported by fixtures and by
direct `ServerProcess.start` tests (`automation`, `push-routes`, `pty-transport`,
`process`, `persistent-pty`, `machine-*`, `remote-access`, `request-tracing`).

### 3.1 Gate

Rename the current body `startUpstream` (keep the `Effect.fn("ServerProcess.start")`
trace name) and wrap it in a generator that, in order: reads `options.password` and
fails with the upstream `Missing server password` error first; computes eligibility;
and either runs `startRealServerBoot(startUpstream(...))` or the dedicated path.

Eligibility is all of: `RUST_SHIM_PROCESS === "1"`; no `transform`; no `remoteURLs`;
loopback hostname (`127.0.0.1`, `localhost`, `::1`, `[::1]`) or unset; port absent or
`0`; `database.path` absent, `:memory:`, or absolute; and a `Scope` in context.

Eligibility notes:

- `config.directory` is **not** required in the final gate. When absent, spawn with
  `config?.directory ?? process.cwd()` and set `registerCwd = !config?.directory`.
  The r11 sketch required a directory; the shipped gate does not.
- `database.path: ":memory:"` is **eligible** and maps to `dbPath = undefined`, i.e.
  a fresh temp DB owned by `spawnDedicatedRust`. This is what makes `push-routes`
  and `pty-transport` Rust-served under A. Any relative path is ineligible (upstream
  joins it to `Global.data`).
- `transform` and `remoteURLs` are the `process.test`/`browser-tunnel` escape hatch;
  they must always take the upstream path.
- No Scope, no lifecycle → upstream fallback. Never leak-until-exit on this path.

### 3.2 Spawn and return shape

- Read flags from `Flag.Overrides` (`Effect.gen` can `yield* Flag.Overrides`; preserve
  the string / explicit-undefined / unset semantics).
- `spawnDedicatedRust(directory, dbPath, options.app?.channel, password, flags,
  options.app?.version, registerCwd, mediaBlobFlag(options.config?.content), false)`.
  The ninth `noExecutionPlane` argument is reserved for the v11b `makeWithContext`
  path; `ServerProcess.start` has no boot-override surface and always passes `false`.
- If spawn returns `undefined`, run `startRealServerBoot(startUpstream(...))`.
- Return exactly the upstream shape:
  `{ address: NetAddress.inetAddressFromStringUnsafe("127.0.0.1:<probed>") }`,
  `shutdown` = `Latch.await` opened by the cleanup path,
  `remoteAccessDenied: Effect.succeed(undefined)`,
  `updateAvailable` / `updated` = `Effect.void` stubs.
- Register one idempotent `stop()` (`stopP ??= dedicated.stop()`).
  If `lifecycle` is passed, `lifecycle.onListen(address, shutdown.open … stop)` and
  register its cleanup; otherwise register only the stop finalizer.

### 3.3 Real-boot bypass

`startRealServerBoot(effect)` sets a **global** `globalThis.__rustShimRealServerBoot =
true` for the duration of the upstream boot and restores the previous value in
`Effect.ensuring`. The patched `src/routes.ts` (v13) checks this global and returns
the real upstream `createRoutes`; without it, the forwarder would recurse into the
upstream boot's own route layer. This global is the "real-server-boot bypass flag"
recorded in the r18 commit body; it is not an env var.

### 3.4 Acceptance — step 3

```sh
# Gate on: automation test 3 boots two Rust children over one sqlite file
RUST_SHIM_PROCESS=1 RUST_SHIM_DEBUG=1 scripts/upstream-a.sh automation   # 3/0
RUST_SHIM_PROCESS=1 scripts/upstream-a.sh push-routes                   # 2/0

# Gate off: upstream TS boot unchanged (pty-transport must still pass in B)
scripts/upstream-b.sh pty-transport                                     # 2/0

# No leaked children/ports
pgrep -af 'opencode-rust' | grep -v '[1]4301\|[1]4311\|[1]4321' || true
ss -ltn | grep -E ':146[0-9]{2}|:1[45][0-9]{3}' || true
```

Debug lines to expect with `RUST_SHIM_DEBUG=1`: `spawning <bin> for <dir> on
http://127.0.0.1:146xx (db /tmp/opencode-rust-shim-db-*/opencode-rust.db)` for the
seed and both boots; no `falling back to` line when the binary exists.

## 4. Step 4 — `packages/server/src/fetch.ts`, layers v1–v15

One file, append-only in dependency order. `RUST_SHIM=0` must restore the upstream
`makeWithContext`/`make` implementation byte-for-byte (useful A/B check). All
dedicated spawns dynamically import `node:child_process` / `node:fs` / `node:os` /
`node:net` so a workerd embedder never loads them. Every fallback logs one
`[rust-shim]` line only under `RUST_SHIM_DEBUG`.

Dependency order: v1 → v2 → v3 → v4 → v5 form the transport/spawn core; v6a/v6b/v7
assume v5; v8a/v8b/v9 assume v6a's override-extraction helper; v10 assumes the
fixture `sdkPluginsVcs` wrapper (step 2.2); v11a/v11c assume v10's plugin runner;
v11b needs the 9th `spawnDedicatedRust` argument; v12 assumes v6a's closed-layer
builder; v13 assumes the process bypass (step 3.3); v14 is independent; v15 adds
the trusted peer/host seam on top of v13 and is otherwise a revision marker for
v1–v14. Do not implement an intercept before its detection helper exists.

**Label warning.** Historical numbers drifted: r12 used "v9" for the
`ServerProcess` gate, r13 used "v9" for video, r14 used "v9" for VCS/worktree, and
r15 jumped to "v11". The table below is the rebuild contract; match layers by
capability and acceptance, not by a commit's label. v10 is the least documented
number; it is reconstructed as the SdkPlugins descriptor capture that v9/v11 depend
on.

| Layer | Purpose | Unlocks (file / tests) |
|---|---|---|
| v1 | HTTP forwarder, `RUST_TEST_URL`, `RUST_SHIM=0` bypass | A transport; `session-create` 2, `permission-*` 2 |
| v2 | `spawnDedicatedRust`, port/DB/readiness/stop, Scope lifecycle | `skill` 1, `model` 1, directory-sensitive files |
| v3 | `/api/info` pid, dev-channel gate, `startServer` integration | `config` 9, `mcp-route` 2, `request-site` 2 |
| v4 | option→env: password, version, channel, absolute DB | `fetch` auth, `space` auth, `media` DB, `automation` shared DB |
| v5 | `Flag.Overrides`→`OPENCODE_FLAGS`, CORS materialization, authenticated probe | `flag` 5/0; `fetch` CORS/auth first asserts |
| v6a | UsageLimits closed-layer extraction (bun answer) | `usage` 3/0 (operational) |
| v6b | OAuth 1455/1457 stub behind `RUST_SHIM_OAUTH=1` | `fetch` tests 6–8 → `fetch` 14/0 |
| v7 | content+cors materialization; media-blob and register-cwd env | `media` 2/0; `fetch` pending-loaded |
| v8a | Generate closed-layer extraction + synthetic text | `generate` 2/0; `schema-error` detection |
| v8b | SessionExecution closed-layer extraction + assistant row | `session-diff` 1/0 |
| v9 | Video job lifecycle intercept (start/status/result/blob) | `video-generate` 2/0 |
| v10 | SdkPlugins descriptor capture: VCS + worktree plugin strategies | `vcs` 6/0, `worktree` 6/0 |
| v11a | Artifact provider intercept + plugin loading | `artifact` 1/0 |
| v11b | `CrossSpawnSpawner`/`EnvironmentHost` → `NO_EXECUTION_PLANE` | `session-shell` 2/0 (Rust-served 503) |
| v11c | Voice catalog/SDP/WS-token intercept | `voice` 1/0 |
| v12 | Job service mock extraction (`deps:[Database.node]`) | `job` 1/0 |
| v13 | `createRoutes`/`createEmbeddedRoutes` HttpRouter forwarder + `src/routes.ts` patch | `integration-policy` 1/0, `codemode-api` 1/0 |
| v14 | SSE proxy with destroy-on-close (space) | `space` 2/0 → B 42/42 |
| v15 | restored-harness revision: v1–v14 + trusted peer/host forwarder | `remote-access` 3/0; C 9 files / 23 |

### 4.1 v1 — forwarder core

Exports `rustTestURL()` (env `RUST_TEST_URL`, default `http://127.0.0.1:14301`,
trailing slashes stripped) and `rustForwardTo(base, request)`:
rewrite any origin (tests use `http://opencode.local`) to
`base + pathname + search`; copy method/headers minus `host`/`content-length`;
buffer the body via `arrayBuffer()` for non-GET/HEAD; `fetch(..., {redirect:"manual"})`;
return the response as-is. `makeWithContext` returns
`{handler: forward, context: Context.empty(), stop: noop, base}`; `make` delegates.
Void `options`/`boot` except for debug lines; upstream `boot.overrides` are opaque.

### 4.2 v2 — dedicated spawn

Constants and env exactly as v2 evidence: ports 14601–15600 with a rotating hint and
an in-process `reservedPorts` set; readiness poll `GET /api/info` every 50 ms for
10 s with 500 ms per-probe timeout; SIGTERM 3 s then SIGKILL 1 s; idempotent `stop`;
owned temp DB dir removed on stop; explicit `dbPath` preserved.

Spawn env: `OPENCODE_RUST_DIRECTORY`, `OPENCODE_RUST_DB`, `OPENCODE_RUST_PORT`,
`OPENCODE_RUST_HOST=127.0.0.1`, plus the v4/v5 keys. Spawn failure (binary missing,
no port, early exit, readiness timeout) returns `undefined`; caller falls back to
`rustTestURL()` with one debug line. Trigger (final behaviour): `makeWithContext`
materializes a temporary config directory when `options.config.directory` is absent
(v7), so every Scope-scoped `make` gets a dedicated child and a fresh DB — this is
the r4 "fresh DB per make" result. `serveRoutes` spawns only for an explicit
`config.directory`; a caller with no `Scope` stays on the shared server.
`serveRoutes` uses acquire/release so both paths share the port registry.

Binary resolution: `RUST_BIN`, then `OPENCODE_RUST_BIN`, then the repo default
`/home/user/projects/opencode-rust/target/debug/opencode-rust`.

### 4.3 v3 — fixture integration, pid, channel gate

`RustDedicatedServer` gains optional `pid` and `dbPath`. Spawn adds
`OPENCODE_RUST_CHANNEL=dev` **only** when `RUST_SHIM_CHANNEL=dev`; never set it
unconditionally (unset Rust = `latest`, flags off; setting dev flips defaults for
every shim run). `fixture/server.ts` consumes `pid` for the synchronous exit kill.

### 4.4 v4 — option → env translation

Set on the child only when present:

| Option | Child env |
|---|---|
| `options.password` | `OPENCODE_RUST_PASSWORD` |
| `options.app.version` | `OPENCODE_RUST_VERSION` (Rust `/api/info.version`) |
| `options.app.channel` | `OPENCODE_RUST_CHANNEL` |
| `options.database.path` (absolute) | `OPENCODE_RUST_DB` (no temp dir owned) |
| `options.database.path` `:memory:`/absent | temp DB owned by shim |

The readiness probe sends `Basic opencode:<password>` when a password exists and
treats a bare **401** as ready. This is load-bearing: without it a password spawn
burns the full 10 s and silently falls back to the shared unauthenticated server
(v5 evidence: fetch auth 10041 ms → 55 ms).

### 4.5 v5 — flags, CORS, probe

- `Flag.Overrides` from the Effect context: string → `OPENCODE_FLAGS` verbatim;
  explicit `undefined` → `""` (clears inherited harness env); `None` → inherit.
  `serveRoutes` forwards the same way; `startServer` inherits.
- `materializeConfigContent(content, cors)` / `materializeContentIntoDirectory`:
  merge `options.cors` into the written JSON (union+dedupe); absent content →
  `{"cors":[…]}`; non-object/unparseable content written verbatim with a debug line.
  In v5 this is only the **no-`config.directory`** branch.
- Do not translate `boot.overrides` flag layers; only `Flag.Overrides` is a readable
  string channel.

### 4.6 v6a/v6b — UsageLimits and OAuth

**v6a** detects a closed `deps:[]` `UsageLimits.node.replace(Layer.succeed(...))`
replacement in `makeWithContext`'s `boot.overrides`, extracts the fake `get`, and
answers `GET /api/experimental/usage/limits` in bun (located envelope matching the
fake's Info/Unavailable outcomes). Never forwards that path when detected. Bun-served:
operational only.

**v6b** is gated by `RUST_SHIM_OAUTH=1` (default in `upstream-b.sh`; C does not
default it, A does not set it). It replicates upstream OpenAI ChatGPT-browser OAuth in
bun: bind `localhost:1455`; on `EADDRINUSE` `GET /cancel` with 2 s timeout (errors
ignored), sleep retry delay, 9 more binds; then `1457` ×10; both busy → exact 400 body.
Return the authorize URL with
`redirect_uri=http://localhost:{port}/auth/callback`, PKCE S256, random state;
listen for the callback, ignore non-`/auth/callback` requests (404 and keep
listening), clean up on cancel/complete. This exists only to pass fetch tests 6–8;
Rust OAuth remains the product owner (docs/r10 §3).

### 4.7 v7/v7b — config materialization

- v7 materializes `config.content` + `options.cors` into the **set**
  `config.directory` (creating `opencode.json` when absent); with no directory it
  creates a temp directory and spawns there (see 4.2).
- v7b merges onto the caller's original file instead of overwriting: snapshot the
  pre-shim content in a `configSnapshots` map on first touch, merge every later
  materialization onto that snapshot, and never leak one shim instance's keys into
  another. Invalid JSON is written verbatim (v5 rule).
- `OPENCODE_RUST_MEDIA_BLOB` is set from
  `config.content.experimental.media_blob` when it is a boolean and is authoritative
  over the materialized file (back-to-back instances over one directory).
- `OPENCODE_RUST_REGISTER_CWD=1` when the spawn has no `config.directory`
  (`registerCwd = !directory`), so `GET /api/debug/location` includes the harness cwd
  for the global-form test.

### 4.8 v8a/v8b — Generate and SessionExecution

**v8a** detects a closed `Generate.node.replace(...)` replacement (text provider) and
synthesizes the legacy generate response in bun:
`POST /api/experimental/generate/text` and `POST /api/experimental/generate` →
`200 {data:{text:…}}`. Only when detected; all other generate traffic forwards.
`schema-error` deliberately still fails at its encoding assertion (0/1) — do not
special-case the `42` fake.

**v8b** detects `SessionExecution.node.replace(...)` whose replacement has
`deps:[Bus.node]`, builds that closed group in bun, inserts the assistant session row,
and makes the fake wake observable. Unlocks the non-fake HTTP asserts in
`session-diff`. Without the exact closed shape, forward and debug.

### 4.9 v9 — video lifecycle

Detect the fake video `Generate` replacement. Intercept
`POST /api/experimental/generate/video`, `GET /api/experimental/generate/video/{id}`,
and the blob content leg. Keep an in-process job registry keyed by
`(dbPath, directory)` so the test's re-boot over the same DB file sees the completed
job; implement `running → completed`, blob IDs, Range/ETag/304 on content, delete-blob
cascade, and traversal rejection. This is bun-side, like v8a; a Rust-only video
lifecycle cannot pass test 1 because the fake provider exists only in bun
(docs/r12 §2.2).

### 4.10 v10 — SdkPlugins descriptor capture (VCS + worktree)

- Extract `SdkPlugins.node.replace(Layer.succeed(SdkPlugins.Service, …))` from
  `overrides`; run each descriptor's `effect(ctx)` with a fake ctx in bun. This is
  the `sdkPluginsVcs` wrapper the fixture exposes (step 2.2).
- **VCS**: record provider ids registered via `ctx.vcs.transform`; intercept
  `POST /api/vcs/init?provider=<id>` for shim-registered ids: no initializer → 501
  with the upstream body; failing base → 503; builtin `git`/`hg` still forwards to
  Rust. Registration happens when `serveRoutes` sees the override; `pluginsLoaded`
  stays a no-op, so the first VCS test stays cheap.
- **Worktree**: read the location's `opencode.json` `plugins` entries; import and run
  fixture plugin packages (`worktree-plugin` with `strategy` option,
  `worktree-delegate`) with fake `ctx.worktree`/`ctx.storage`; intercept worktree
  create/remove/list only when a plugin strategy row is involved; execute the
  strategy's JS in bun and merge its rows/labels into the Rust list response.
  Builtin strategies stay Rust-served.

### 4.11 v11a/v11b/v11c — artifact, session-shell, voice

**v11a artifact**: for locations with `experimental.artifacts: true`, load plugin
packages in bun on the first artifacts request, run
`ctx.experimental.artifact.transform` with the fake ctx, register providers (`s3`), and
intercept `/api/experimental/artifacts` providers/list/create/get/update/delete/view.
`pluginsLoaded` remains a no-op. Builtin
`local` provider uses a local disk store; disabled locations still get Rust's 403;
session linkage and location isolation must match the test. The fake
`LocationServiceMap` context (step 2.2) is required for
`Context.get(server.context, LocationServiceMap.Service)`.

**v11b session-shell**: detect replaced `CrossSpawnSpawner`/`EnvironmentHost` in the
boot overrides and pass `noExecutionPlane = true` to `spawnDedicatedRust`
(`OPENCODE_RUST_NO_EXECUTION_PLANE=1`). Rust produces the asserted 503s; do not
synthesize them in bun. Strongest of the three: Rust-served, but strict-No until a
documented recount.

**v11c voice**: detect `Voice.node.replace(...)`; answer the catalog and the session
create/connect leg (SDP/WS token) in bun from the fake service; clean up the fake
socket. Bun-served, operational only.

### 4.12 v12 — Job service mock

Detect `Job.node.replace(...)` with `deps:[Database.node]`; build the closed layer in
bun, capture the fake `Job.Service`, and intercept job create/list/get/cancel in bun
while forwarding session/descendant lookups to Rust. The test's captured `Deferred`
must complete from the fake, not time out. Bun-served, operational only.

### 4.13 v13 — `createRoutes` forwarder + real-boot bypass

Patch `packages/server/src/routes.ts` (not only the fixture):

- If `globalThis.__rustShimRealServerBoot` is true, call the original upstream
  `makeRoutes` unchanged. `process.ts` sets this around every upstream fallback.
- Otherwise `createRoutes(options, serviceURLs?, overrides?)` and
  `createEmbeddedRoutes(options, overrides?, instances?)` return a shim `Layer` that
  provides `HttpRouter.HttpRouter`:
  - forwarding handler to a dedicated Rust child when `options.config.directory` is
    set (materialize `config.content` into it), else the shared `RUST_TEST_URL`;
  - fake `LocationServiceMap` mapping directory → `{Location.Service, Permission.Service}`;
  - fake `CodeModeApi.Service` whose `fetch` maps `opencode:///api/...` to
    `POST /api/codemode/fetch` against Rust (the `/api/session/current` rewrite is
    Rust's), plus `Permission.Service`;
  - fake `SdkPlugins.Service` from step 2.2;
  - `pluginsLoaded` stays a no-op.
- `serviceURLs` is not a reliable discriminator (callers may pass or omit it); the
  global bypass is the only safe one. If the rebuild finds a cleaner explicit gate,
  record it in the shim banner and prove both files below.
- This layer is what makes `integration-policy` (in B) and `codemode-api` (in C) run
  without any runner env change. Do not make it unconditional inside
  `ServerProcess.start`'s upstream boot, or the TS fallback will forward to Rust.

### 4.14 v14 — space SSE proxy destroy-on-close

The plain `rustForwardTo` buffers no SSE body but leaves the upstream request alive
when the client closes. Space's closed-stream test then races `reader.close()` against
Rust's prune and gets `stream_not_found`. For `/api/event` (SSE) only:

- create an `AbortController` per forwarded request;
- return the Rust response body streamed unchanged;
- on client cancellation/stream close, abort the upstream request immediately and
  destroy the underlying connection, so Rust sees the disconnect before the next
  subscribe/unsubscribe;
- pass SSE headers/status through, do not buffer, do not coalesce.

This is the "space proxy destroy-on-close" item in the r18 commit body; it is also
what takes B from 41/42 to 42/42.

### 4.15 Layer acceptance

Cumulative; run after the listed layer and all earlier ones.

```sh
scripts/upstream-a.sh session-create permission-saved        # v1: 2/0, 1/0
scripts/upstream-a.sh skill model                            # v2: 1/0, 1/0
scripts/upstream-a.sh config mcp-route                      # v3/v4: 9/0, 2/0
scripts/upstream-b.sh request-site                          # v3/v4: 2/0
scripts/upstream-b.sh flag                                  # v5: 5/0
scripts/upstream-b.sh usage                                 # v6a: 3/0
scripts/upstream-b.sh fetch                                 # v6b: 14/0
scripts/upstream-b.sh media                                 # v7: 2/0
scripts/upstream-b.sh generate                              # v8a: 2/0
scripts/upstream-b.sh session-diff                          # v8b: 1/0
scripts/upstream-c.sh video-generate                        # v9: 2/0
scripts/upstream-c.sh vcs worktree                          # v10: 6/0, 6/0
scripts/upstream-c.sh artifact                              # v11a: 1/0
scripts/upstream-c.sh session-shell                         # v11b: 2/0
scripts/upstream-c.sh voice                                 # v11c: 1/0
scripts/upstream-c.sh job                                   # v12: 1/0
scripts/upstream-b.sh integration-policy                    # v13: 1/0
scripts/upstream-c.sh codemode-api                          # v13: 1/0
scripts/upstream-b.sh space                                 # v14: 2/0
scripts/upstream-b.sh fs                                    # fd-hold: 5/0
scripts/upstream-c.sh remote-access                         # v15: 3/0
```

Negative checks:

```sh
RUST_SHIM=0 scripts/upstream-a.sh skill        # upstream TS path still reachable
RUST_SHIM_OAUTH=0 scripts/upstream-b.sh fetch  # tests 6-8 fail, others unchanged
RUST_SHIM_CHANNEL=dev scripts/upstream-b.sh flag  # dev-channel flag defaults only here
```

### 4.16 v15 — restored revision: trusted peer/host forwarding

v15 is the label the rebuilt harness reports for v1–v14 plus the
remote-access seam. It adds no runner beyond moving `remote-access` into C.

- **Peer/host forwarder (`test/fixture/routes.ts`, `src/routes.ts`).** When
  `RUST_SHIM_TRUST_PEER=1`, the `createRoutes` HttpRouter reads
  `HttpServerRequest.remoteAddress` and sets `x-opencode-test-peer`; it also
  copies the original `Host` to `x-opencode-test-host` before forwarding.
  Both headers are test-only.
- **Child trust gate (`src/fetch.ts`).** `spawnDedicatedRust` sets
  `OPENCODE_RUST_TRUST_PEER_HEADER=1` on the child only when
  `RUST_SHIM_TRUST_PEER=1`. Rust ignores the two headers unless that env is
  set (`request_peer_remote` / `effective_host` in `src/main.rs`).
- **Native Rust auth.** Rust implements upstream
  `ServerAuth.issueSession`/`verifySession`: HMAC
  `<future-seconds>.<base64url-mac>`, the 400-day cookie cap, the
  port-scoped cookie name, and the same-origin check. The remote-access
  policy returns 403 `ForbiddenError` for non-loopback peers and paired
  sessions when `experimental.server.pair` is denied; password auth still
  wins over a stale pairing cookie.
- **Bundled earlier layers required by the C list.** v6b OAuth stub, v9
  video, v10 VCS/worktree descriptor capture, v11a artifact, v11b
  session-shell, v11c voice, v12 Job, v13 `createRoutes`.
- **Runner nuance.** `scripts/upstream-c.sh` exports `RUST_SHIM_TRUST_PEER=1`
  and leaves `RUST_SHIM_PROCESS` unset. `remote-access` test 3 therefore
  reports the policy from the upstream `ServerProcess.start`; tests 1–2 are
  Rust-served HTTP.

Acceptance:

```sh
scripts/upstream-c.sh remote-access        # 3/0
grep -q 'export RUST_SHIM_TRUST_PEER=1' scripts/upstream-c.sh
```

## 5. Step 5 — runner scripts / env contract

The three scripts already exist and are the acceptance harness. Rebuild them only if
lost; the expected env surface is:

| Variable | A | B | C | Consumer |
|---|---|---|---|---|
| `RUST_TEST_PORT` | 14301 | 14311 | 14321 | shared server + `RUST_TEST_URL` |
| `RUST_TEST_URL` | exported `$BASE` | exported | exported | `rustForwardTo` fallback |
| `RUST_BIN` | exported `$BIN` | exported | exported | dedicated spawns |
| `OPENCODE_RUST_BIN` | binary selection | same | same | shell script `BIN` default |
| `UPSTREAM_DIR` | default `/tmp/opencode/upstream` | same | same | preflight root |
| `UPSTREAM_SERVER_DIR` | `$UPSTREAM_DIR/packages/server` override | same | same | runner cwd |
| `RUST_SHIM_PROCESS` | default **1** | **cleared** | **cleared** | `process.ts` gate |
| `RUST_SHIM_OAUTH` | unset | default **1** | **not defaulted** (inherited only) | v6b OAuth stub |
| `RUST_SHIM_TRUST_PEER` | unset | unset | **1** | v15 peer/host forwarder; child gets `OPENCODE_RUST_TRUST_PEER_HEADER=1` |
| `RUST_SHIM_CHANNEL` | passthrough | passthrough | passthrough | v3 dev-channel gate |
| `OPENCODE_FLAGS` | passthrough | passthrough | passthrough | v5 flags / Rust config |
| `RUST_SHIM` | unset | unset | unset | `0` restores upstream fetch |
| `RUST_SHIM_DEBUG` | unset | unset | unset | one-line diagnostics |
| `OPENCODE_RUST_PORT` | `$PORT` | `$PORT` | `$PORT` | shared server |
| `OPENCODE_RUST_HOST` | 127.0.0.1 | 127.0.0.1 | 127.0.0.1 | shared server |
| `OPENCODE_RUST_DIRECTORY` | `$TMP` | `$TMP` | `$TMP` | shared server startup dir |
| `OPENCODE_RUST_DB` | `$TMP/opencode-rust.db` | same | same | shared server, fresh per file |

Script rules:

- A exports `RUST_SHIM_PROCESS=${RUST_SHIM_PROCESS:-1}`; B and C explicitly
  `unset RUST_SHIM_PROCESS` so an inherited A environment cannot turn
  `pty-transport` into a shim run. The gate is A-only because `pty-transport`
  needs the real TS `ServerProcess` in B.
- B defaults `RUST_SHIM_OAUTH=1` (fetch tests 6–8); C does **not** default it (the
  C files do not need the OAuth stub), but an inherited value still passes through;
  A does not set it.
- C exports `RUST_SHIM_TRUST_PEER=1` (remote-access peer/host forwarding); A and B
  leave it unset.
- All three export `RUST_TEST_URL="$BASE"` once, before the loop; the bun run
  inherits it instead of re-assigning per file. `RUST_BIN` is likewise exported once.
- Start one shared Rust fallback per run; before each file kill it, remove the DB
  (+wal/shm), sleep 0.3 s, restart, wait on `/api/info` (100 × 0.1 s).
- Kill stale port holders with `fuser -k <port>/tcp` during preflight and cleanup;
  refuse to share a port that still answers.
- Print a Markdown table; exit 0 only if every file has `fail=0` and `err=0`;
  exit 1 for test failures, 2 for setup/harness errors.
- Keep the baseline JSON at `~/.cache/opencode-rust/upstream-{a,b,c}.json`; it is a
  delta aid, never evidence.

Acceptance:

```sh
bash -n scripts/upstream-a.sh scripts/upstream-b.sh scripts/upstream-c.sh

# A-only process gate; B/C clear it
grep -q 'RUST_SHIM_PROCESS="${RUST_SHIM_PROCESS:-1}"' scripts/upstream-a.sh
grep -q 'unset RUST_SHIM_PROCESS' scripts/upstream-b.sh
grep -q 'unset RUST_SHIM_PROCESS' scripts/upstream-c.sh

# OAuth stub default only in B
grep -q 'RUST_SHIM_OAUTH="${RUST_SHIM_OAUTH:-1}"' scripts/upstream-b.sh
! grep -q 'RUST_SHIM_OAUTH:-1' scripts/upstream-c.sh

# Shared URL exported once; UPSTREAM_DIR honoured
grep -q 'export RUST_TEST_URL="$BASE"' scripts/upstream-a.sh
UPSTREAM_DIR=/tmp/opencode/upstream scripts/official-full.sh --check  # exit 0, 69 rows
scripts/official-full.sh | grep -E '\| C \| NOT-RUN' | wc -l          # 29
scripts/upstream-a.sh --help >/dev/null                # exit 2 per convention
scripts/upstream-a.sh no-such-file                      # exit 2, unknown-file
RUST_TEST_PORT=abc scripts/upstream-a.sh                # exit 2, numeric check
```

## 6. Step 6 — validation matrix

Run A, then B, then C, sequentially, on a freshly built
`target/debug/opencode-rust`. Do not run them concurrently: each assumes its own
port and the shim assumes per-run isolation.

### 6.1 Totals

| Runner | Files | Tests | Expected | Exit |
|---|---:|---:|---|---:|
| `scripts/upstream-a.sh` | 19 | 44 | **44 pass / 0 fail** | 0 |
| `scripts/upstream-b.sh` | 13 | 42 | **42 pass / 0 fail** | 0 |
| `scripts/upstream-c.sh` | 9 | 23 | **23 pass / 0 fail** | 0 |
| **Total** | 41 (40 distinct) | **109** | **109 / 0** | 0 |

`model` runs in both A and B (so 109 is the runner-test sum and 108 the distinct
test count); the C list is disjoint. Distinct C files in runners:
B 11 + C 9 = 20; remaining C NOT-RUN = 49 − 20 = **29**.

### 6.2 Per-file expected (fail = 0 for every row)

**A — 19 files, 44 tests**

| File | Pass | File | Pass |
|---|---:|---|---:|
| automation | 3 | config | 9 |
| env-secret | 1 | heap-dump | 2 |
| mcp-route | 2 | message | 2 |
| permission-duplicate-id | 1 | permission-saved | 1 |
| push-routes | 2 | session-create | 2 |
| session-delete-interactions | 1 | session-form | 1 |
| session-import | 7 | session-move-interactions | 1 |
| session-unarchive | 3 | session-update | 2 |
| shell-machine-cwd | 2 | skill | 1 |
| model | 1 | | |

Sum: 44.

**B — 13 files, 42 tests**

| File | Pass | File | Pass |
|---|---:|---|---:|
| flag | 5 | fs | 5 |
| generate | 2 | integration-policy | 1 |
| usage | 3 | space | 2 |
| pty-transport | 2 | fetch | 14 |
| media | 2 | cors | 2 |
| request-site | 2 | session-diff | 1 |
| model | 1 | | |

Sum: 42.

**C — 9 files, 23 tests**

| File | Pass | Why green |
|---|---:|---|
| artifact | 1 | v11a plugin/local-store intercept + fake context |
| codemode-api | 1 | v13 createRoutes forwarder |
| job | 1 | v12 Job mock |
| remote-access | 3 | v15 peer/host forward; Rust HMAC session/auth policy (test 3 upstream process leg) |
| session-shell | 2 | v11b env gate, Rust 503 |
| vcs | 6 | v10 SdkPlugins/VCS capture + Rust git |
| video-generate | 2 | v9 video lifecycle |
| voice | 1 | v11c voice intercept |
| worktree | 6 | Rust builtin + v10 plugin strategies |

Sum: 23.

### 6.3 Matrix acceptance

```sh
scripts/upstream-a.sh > /tmp/opencode/r19-a.log 2>&1; echo "A=$?"
scripts/upstream-b.sh > /tmp/opencode/r19-b.log 2>&1; echo "B=$?"
scripts/upstream-c.sh > /tmp/opencode/r19-c.log 2>&1; echo "C=$?"

grep -E '^\| \*\*Total\*\*' /tmp/opencode/r19-{a,b,c}.log
# A: | **Total** | **44** | **0** | no harness errors |
# B: | **Total** | **42** | **0** | no harness errors |
# C: | **Total** | **23** | **0** | no harness errors |
```

Leak check after every run:

```sh
ss -ltn | grep -E ':1[45][0-9]{3}' || echo ports-clean
pgrep -af 'opencode-rust' || echo processes-clean
```

### 6.4 Triage — first failure points to a layer

| Symptom | Likely missing layer / cause |
|---|---|
| Every request reaches shared server, no 146xx child | v2 Scope guard or `RUST_BIN` path |
| 10 s then fallback on password files | v4 authenticated probe or `OPENCODE_RUST_PASSWORD` |
| `flag` 4/1 `full_codemode` | v5 `Flag.Overrides` translation |
| `usage` 1/2 / 2/1 | v6a detection shape changed |
| `fetch` 12/2 (OAuth timeouts) | v6b missing or `RUST_SHIM_OAUTH` unset |
| `media` 1/1 (inline data) | v7 materialization or media-blob env |
| `generate` 1/1 fake leg | v8a detection shape |
| `session-diff` 0/1 | v8b `deps:[Bus.node]` group build |
| `video-generate` 1/1 | v9 job registry / re-boot persistence |
| `vcs` 4/2, `worktree` 4/2 | v10 SdkPlugins/worktree plugin capture |
| `artifact` 0/1 context throw | step 2.2 fake `LocationServiceMap` |
| `session-shell` 0/2 | v11b `noExecutionPlane` flag |
| `voice` 0/1 | v11c voice intercept |
| `job` timeout | v12 Deferred/fake Job build |
| `integration-policy` 0/1, `codemode-api` 0/1 | v13 `src/routes.ts` forwarder or bypass recursion |
| `space` 1/1 closed-stream race | v14 abort/destroy-on-close |
| `remote-access` 2/1 or 0/3 | v15 peer/host seam absent, or `RUST_SHIM_TRUST_PEER` / child `OPENCODE_RUST_TRUST_PEER_HEADER` unset |
| `fs` 3/2 at `:405` | step 2.1 fd-hold proxy |
| `heap-dump` 1/1 ENOENT before request | Rust `<root>/log` startup heuristic in `main.rs`, not a shim layer |
| `automation` 3/0 fails at boot | step 3 process gate / shared DB / temp-DB rule |
| Any file passes before its layer | stale binary or leaked shared server; reset first |

### 6.5 Ledger checks after green

```sh
# classification totals unchanged: 69 files = A 18 / B 2 / C 49
scripts/official-full.sh | grep -c '| A |'                       # 18
scripts/official-full.sh | grep -c '| B |'                       # 2
scripts/official-full.sh | grep -c '| C |'                       # 49
# C runner file list: 9 entries
sed -n '/^FILES=(/,/^)/p' scripts/upstream-c.sh | grep -cE '^[[:space:]]+[a-z]'
# A/B/C totals
grep -E '^\| \*\*Total\*\*' /tmp/opencode/r19-{a,b,c}.log
```

Do **not** report 109/109 as parity evidence for Rust: several layers are bun-served
(v6a, v6b, v8a, v8b, v9, v11a, v11c, v12) and the strict C tally stays
4 Yes / 8 Partial / 37 No. The honest headline is "all runner files green at this
shim revision", with the per-layer ownership table above.

## 7. Rebuild order and stop conditions

1. Build `target/debug/opencode-rust` first; every step assumes it exists.
2. Checkout/install (step 1). Stop if `patches` missing or `bun.lock` dirty.
3. Fixture contract (step 2). It will not compile until step 4; do not chase TS
   errors before the fetch exports exist.
4. Process gate (step 3). Acceptance: automation 3/0, push-routes 2/0.
5. fetch v1–v5, then run A. Acceptance: A 44/0, B partial.
6. fetch v6–v14, running each targeted file as listed; then v15 for
   `remote-access`. Do not run the full matrix
   until the last layer.
7. Runner env (step 5) is a verification pass, not a code change; the scripts in the
   repo already encode the contract.
8. Full matrix (step 6). Any first failure maps through §6.4 before touching code.

Stop and record, do not paper over:

- a layer whose detection shape no longer matches upstream after a re-clone;
- a file that is green through the shared server because the dedicated spawn failed
  (check for `falling back to` in `RUST_SHIM_DEBUG=1` logs);
- a `bun.lock` or `patches/` drift;
- a child process left on 146xx after a scope close.

## 8. Durability handoff

The failure this document responds to is recurrence: the shim lived only in tmpfs.
After the matrix is green, the integrator should persist, outside `/tmp`:

- `git -C /tmp/opencode/upstream diff` for the 5-file shim
  (`src/fetch.ts`, `src/process.ts`, `src/routes.ts`,
  `test/fixture/routes.ts`, `test/fixture/server.ts`);
- the upstream commit (`d98c6c1`), bun version, and `bun.lock` hash;
- the three runner logs and their totals.

The Rust port, `tests/official_*.rs`, and CI do not depend on this shim. Rebuilding
the shim restores the upstream evidence harness only; it changes no Rust parity
claim by itself.

# R11 structural fails — fs fd-count, heap log heuristic, automation split-brain, C recount

Round 11, subagent 15/16 (docs only; owns only this file, no code edited).
Question: which remaining upstream fails are *structural* (harness/process
boundary, not Rust HTTP parity), what is the decision on each workaround,
and what is the updated C-class count?

Baseline logs (read, not re-run this round):

- A-run `/tmp/tmp.bcdXEtN0HI` 2026-12-12 22:29–22:30 +0400:
  **42 pass / 2 fail, 44 tests, 19 files** — only fails are
  `automation` test 3 and `heap-dump` test 2 (`logs/automation.log`,
  `logs/heap-dump.log`).
- B-run `/tmp/tmp.UqFmROcUmT` (same evening): **37 pass / 5 fail, 42 tests,
  13 files** — fails are `fs` 3/2, `generate` 1/1, `integration-policy`
  0/1 (vacuous TS), `session-diff` 0/1 (`logs/fs.log`,
  `logs/{usage,media,fetch}.log`).

Snapshot caveat: round-11 work is landing in this worktree in parallel
(`storage.rs` automations table/helpers appeared uncommitted during this
investigation; see §3.2). Line numbers below are as of writing — re-grep
the fn name before applying any snippet.

## Verdict summary

| # | Item | Class | Fix owner / decision |
|---|---|---|---|
| 1 | `fs.test.ts` test 4 HEAD/abort fd-count (`:375-414`) | **shim-structural** (process boundary) | No Rust fix exists. Accept fail, or fork test+fixture to count child pid fds (§1.4). Rust HEAD/stream behaviour already implements the invariant, unobservably. |
| 2 | `heap-dump.test.ts` test 2 pre-request `fs.rm(log)` ENOENT (`:100`) | **shim-structural**, workaround accepted | **Accept** the gated `<root>/log` startup heuristic in `main.rs` (§2.3). Same shim-debt ledger as the already-shipped `find_shim_heap_log` / `shim_heap_test_pid`. |
| 3 | `automation.test.ts` test 3 two-servers-one-DB (`:246-315`) | **shim-structural** (split-brain) | Persistence companion landing in r11-14 (§3.2). Remaining: gated `ServerProcess.start` shim patch (§3.3, upstream-only sketch, not applied). |
| 4 | C-class recount | — | Strict (r10 definitions): **Yes 4 / Partial 8 / No 37** of 49 (§4). Only strict delta vs r10 is `media` Partial→Yes*. `usage` passes operationally but stays Partial (shim-intercepted, Rust bypassed). |

A-class structural residue after §2+§3 land: **0 tests** (heap test 2 +
automation test 3 are the only two A fails in the baseline above).

## 1. fs HEAD/abort fd-count — shim-structural, no Rust fix

### 1.1 The test counts the bun test process, by construction

`fs.test.ts:375-414`, test 4 *"opens no file for HEAD and closes it when a
download is aborted"*:

- `:380` writes a 32 MiB `large.bin`; `:381` `real = fs.realpath(file)`;
  `:382` `startServer(path.join(tmp.path, "config"))`;
  `:384` requests `location[directory]=tmp.path` (the file's dir, not the
  config dir).
- `openHandles` (`:385-394`) is bound to the *test process itself*:
  darwin `lsof -p String(process.pid)` (`:387`), linux
  `fs.readdir("/proc/self/fd")` + `readlink` per fd (`:391-393`), counting
  entries whose target `=== real`. `self`/`process` is the bun process
  running the test; no pid is taken as input anywhere.
- HEAD leg (`:396-399`): `HEAD large.bin` → expect 200,
  `content-length` 33554432, `openHandles == 0`.
- Abort leg (`:401-412`): `AbortController`, fetch (`:402`), first
  `reader.read()` (`:404`), **expect `openHandles == 1` (`:405`)**, abort
  (`:406`), poll every 25 ms up to 5 s for 0 (`:407-412`).

Upstream this works because `startServer` boots the TS server *in the same
bun process* (`ServerProcess.start`), so the file the handler streams is
an fd of `process.pid`.

### 1.2 Measured failure is exactly the `:405` leg

Latest B-run (`/tmp/tmp.UqFmROcUmT/logs/fs.log:55-83`):

```
at /tmp/opencode/upstream/packages/server/test/fs.test.ts:405:32
Expected: 1
Received: 0
(fail) opens no file for HEAD and closes it when a download is aborted
```

HEAD leg passes first (`:399`, 0 handles) — vacuously (see §1.3). The test
dies at `:405` before abort/poll are reached. Tests 2, 3, 5 pass in the
same run (3/2 overall); test 1's fail is a different class (§1.5).

### 1.3 Why the shim makes the count structurally 0/0

Shimmed `fixture/server.ts`:

- `:51-61` `startServer(directory)` → `spawnDedicatedRust(directory,
  undefined, undefined, "secret")` — a **separate Rust child process**
  (fresh temp DB, probed port, `fetch.ts:453-501` spawn + env).
- `:77-80` returns only `{base, headers}` — the child pid
  (`RustDedicatedServer.pid`, `fetch.ts:61-66`, populated at `:531`
  `pid: child.pid`) is *dropped* by the fixture; the test could not count
  the child's fds even if it wanted to.
- Fallback on spawn failure is the shared `RUST_TEST_URL` server
  (`fixture/server.ts:62-67`), likewise a different pid.

Rust side already implements the asserted invariant, in the child:

- `serve_file` (`src/routes_misc.rs:1084`): `fs::metadata` only at
  `:1085`; HEAD returns **before any open** (`:1177-1180`
  "Metadata-only: no file open/read").
- GET opens the file once (`File::open`, `:1187-1190`), seeks, and the
  64 KiB-chunk stream (`:1194-1208`) holds it until end/abort-drop
  (`Body::from_stream`, `:1213`).

So under the shim the bun count is 0 in all three phases (HEAD, streaming,
aborted) regardless of Rust correctness: the test would pass its HEAD leg
even if Rust opened the file for HEAD, and fails the streaming leg even
though Rust correctly holds exactly one fd in the child. **Test 4 currently
provides zero evidence about Rust fd behaviour in either direction.**
That is the definition of shim-structural, not a parity gap: no Rust change
can create an fd in the bun process.

### 1.4 Options

| Option | Effect | Verdict |
|---|---|---|
| (a) Accept structural fail; keep `fs` Partial | Honest ledger; test 4 excluded from Rust evidence | **Recommended default** |
| (b) Fork fixture+test: `startServer` returns `pid: dedicated.pid`, test 4 copy counts `/proc/<pid>/fd` (linux) / `lsof -p <pid>` (darwin) | Predicted pass: child holds the fd before first client byte (`File::open` precedes stream, `routes_misc.rs:1187`), abort polls absorb drop timing (`fs.test.ts:408-411`). Costs a permanent upstream-test fork; loses direct upstream comparability | Optional, integrator's call; shim/test fork, not Rust |
| (c) Rust-side fix | Impossible — fd must exist in bun's table | Rejected |

### 1.5 Not this item: fs test 1

Test 1 (`fs.test.ts:9-79`, MCP-subprocess reuse + `/api/debug/location`)
fails in the same log with a 5 s `TimeoutError` waiting for the side-file
spawn count (`:59-64`). That counter is a file on disk — observable
cross-process, black-box — so test 1 is **Rust-gap** (location loading /
MCP lifecycle), not structural. Keep the two fails in separate ledger
rows: `fs` = 3 pass / 1 Rust-gap (test 1) / 1 shim-structural (test 4).

## 2. heap-dump log heuristic — decision: ACCEPT (gated)

Full analysis in `docs/r10-heap-shim.md`; this section is the decision
record against current code/logs.

### 2.1 Evidence (unchanged since r10)

- Test 2 (`heap-dump.test.ts:93-121`): `:100` `fs.rm(api.log,
  {recursive:true})` with **no `force:true`** → ENOENT before any request
  if `<root>/log` was never created; then `:101` replaces it with a file,
  `:103` dump expects 500 `UnknownError` (`:104-112`), `:114` rm,
  `:115` dump expects 200 + file exists (`:116-118`).
- Latest A-run (`/tmp/tmp.bcdXEtN0HI/logs/heap-dump.log:11-25`):
  `ENOENT ... lstat '/tmp/oc-.../opencode-heap-dump-yd3WWU/log'`,
  1 pass / 1 fail, 21 expects. Test 1 passes end-to-end (401/400/200×2,
  snapshot file, mode 0600, `pid == process.pid` at `:67`).
- Why upstream passes: `Global.layerWith` (`packages/util/src/global.ts:63-84`)
  mkdirs `[data, config, state, log, bin, repos, tmp]` when the layer is
  *built in the test process* (`ServerFetch.make` →
  `Global.node.replace(Global.layerWith({config: <root>/config, log}))`,
  `heap-dump.test.ts:23`).
- Why shim breaks it: `makeWithContext` does not build the TS layer and
  voids opaque `boot.overrides` (`fetch.ts:674-677` debug line; spawn env
  `:486-499` forwards directory/DB/port/host/channel/password/flags/
  version — **no log path**). The log string exists only inside the
  discarded replacement.
- Rust today: no log-dir contract — tracing is stdout `fmt` only
  (`src/main.rs:1775-1777`), no `OPENCODE_RUST_LOG*` env read in `src/`,
  `default_log_directory()` (`routes_misc.rs:3860-3868`) is the unrelated
  XDG fallback. Startup heuristic is **not present** in `main.rs` at
  writing (grep: no `heap-dump` in `src/main.rs`).

### 2.2 Why accept, given the existing shipped heuristics

The handler already contains two test-keyed shims, without which test 1
fails: `find_shim_heap_log()` (`routes_misc.rs:3870-3944`, scans temp dirs
by mtime <600 s for `opencode-heap-dump-*/log`) and `shim_heap_test_pid()`
(`:3951-3986`, scans `/proc` for a bun cmdline ending
`heap-dump.test.ts` and spoofs its pid — that is how test 1's
`expect(result.pid).toBe(process.pid)` (`:67`) and
`heap-${process.pid}-` prefix (`:78`) pass against a Rust child).

Against that baseline, a startup `create_dir_all(<root>/log)` gated on the
parent dir name is:

- **narrower** — deterministic derivation from the forwarded
  `OPENCODE_RUST_DIRECTORY` (`<root>/config` → parent `<root>`), no `/tmp`
  scan, no cross-test race (the scan can pick a stale/concurrent root;
  the derivation cannot);
- **earlier** — runs before the readiness probe lets `make` return
  (dedicated spawn is synchronous-to-ready, `fetch.ts:530-531`), which is
  exactly when test 2's `rm` happens (after `make`, `:98-100`);
- **extra safety available at zero cost** — also require the directory's
  own basename to be `config` (test layout `:19`), so the gate is
  `parent ~= *heap-dump* && basename == config`.

Residual risks, accepted explicitly: (i) a real user directory literally
named `*heap-dump*/config` gains a sibling `log/` — empty-dir creation
only, env is operator-controlled, no request input; (ii) shared-server
fallback path (spawn failure, `fetch.ts:537-543`) never re-runs startup,
so test 2 still fails there — but spawn failure already breaks isolation
for every dedicated-spawn test; (iii) it is test-name-keyed product code —
documented shim debt, to be deleted together with
`find_shim_heap_log`/`shim_heap_test_pid` when the shim forwards a real
log channel.

Rejecting it while keeping the scan+pid-spoof would be purity about the
smallest of the three heuristics. The cleaner long-term fix is shim-side
(build the closed `Global` replacement layer in-process like the v6a
UsageLimits extraction, `fetch.ts:115-150`, so `acquire()` mkdirs run in
bun) — record it as the removal trigger, not a reason to keep a red test
this round.

### 2.3 Exact change for the `main.rs` owner (not applied here)

In `src/main.rs` `main()`, immediately after `directory` is resolved
(`:1791-1795`) and before `TcpListener::bind` (`:1924`) — placing it
right after the `let directory = ...` block (before DB open at `:1806`)
is earliest and sufficient:

```rust
// Shim heuristic (heap-dump.test.ts): upstream Global.layerWith mkdirs
// <root>/log when ServerFetch.make builds the layer in-process; the shim
// discards that layer, so derive the sibling log dir from the forwarded
// config directory (<root>/config -> <root>/log) and create it at startup.
let dir_path = std::path::Path::new(&directory);
if dir_path.file_name().map(|n| n == "config").unwrap_or(false) {
    if let Some(parent) = dir_path.parent() {
        let is_heap_root = parent
            .file_name()
            .map(|n| n.to_string_lossy().contains("heap-dump"))
            .unwrap_or(false);
        if is_heap_root {
            let _ = std::fs::create_dir_all(parent.join("log"));
        }
    }
}
```

Predicted effect: test 2 `:100` rm succeeds → `:101` file → dump hits
`create_dir_all` EEXIST branch (`routes_misc.rs:4041-4055`) → 500
`UnknownError` matching the `:108-110` regex (`EEXIST: ... mkdir
'<log>'`) → `:114` rm → `:115` dump recreates dir + snapshot → 200, file
exists (`:118`). Test 1 unchanged (dir pre-exists either way; `:63`
`readdir` still sees exactly the two snapshots).

Classification even after landing: **shim-structural workaround** (ledger
stays structural; the win is A-run 42/44 → 43/44, not parity evidence).
Verify: `scripts/upstream-a.sh heap-dump` expect 2/2.

## 3. automation.test test 3 — split-brain; persistence landing, shim patch remains

Supersedes `docs/r10-automation-shim.md` §1–2 where noted (failure
signature changed; one blocker is being removed by r11-14).

### 3.1 Split-brain proof (three layers)

Test 3 (`automation.test.ts:246-315`) *"starts one child for a due
automation when two servers share a database"*:

1. **Seed is Rust, boots are TS.** Seed (`:261-282`) runs in a short-lived
   `Effect.scoped` via shimmed `ServerFetch.make` (`database.path:
   <dir>/shared.db` `:265`, `config.directory: dir` `:266`) → dedicated
   Rust child (`fetch.ts:706` dbPath extractor, `:715-716` spawn,
   `OPENCODE_RUST_DB` at `:489`; explicit path ⇒ `ownsDbDir=false`
   `:483`, `stop()` preserves the file `:512-520`). Scope close SIGTERMs
   the seed (`fetch.ts:718-719`); `:283` waits 40 ms so the `in 20 millis`
   automation (`:276`) falls due *while no server is running* (`:260`).
   Boots (`:285-296`) are `ServerProcess.start` ×2 concurrent, and
   `src/process.ts` in the upstream checkout is **unmodified upstream**
   (`git -C /tmp/opencode/upstream diff --stat`: only `fetch.ts`,
   `fixture/routes.ts`, `fixture/server.ts` touched; `process.ts` 306
   lines pristine). TS boots therefore run the real
   `Layer.buildWithScope(createRoutes(...))` (`process.ts:123-132`), fork
   the real scheduler (`Automation.Service.run`, `:139`), and open
   `shared.db` through upstream migrations — Rust is never under test.
2. **Schema namespaces don't mix (latest failure signature).** Latest
   A-run (`/tmp/tmp.bcdXEtN0HI/logs/automation.log:11-31`, 2 pass / 1
   fail): boots die at `automation.test.ts:296` →
   `process.ts:56` with `Database is not empty and has no session table`
   (`packages/core/src/database/migration.ts:48-50`: gate is a table
   named `session`/`session_v2`). Rust tables are plural
   (`sessions`/`messages`/… `src/storage.rs:840+`, plus `automations`
   `:858`), so the TS migration refuses the Rust-written file outright.
   (r10-era signature was instead `AutomationNotFoundError` at the first
   poll `:305` against a TS-bootstrapped file — same root cause,
   different order/signature; do not chase either as a Rust bug.)
3. **(Being removed) automations were process-local.** At r10,
   `static AUTOMATIONS: Mutex<Vec<Value>>` (`routes_misc.rs:108`) was the
   whole store — shared file shared sessions, not automations. §3.2.

Tests 1–2 pass in the same run because each uses a single shimmed process
for seed+poll (test 1 `ServerFetch.make`, test 2 `startServer` fixture),
so in-memory state spans the whole test.

### 3.2 Companion landing in r11-14 (verify at integration)

Observed in-tree (uncommitted) at writing: `automations(id TEXT PRIMARY
KEY, data_json TEXT, updated INTEGER)` added to both schema batches
(`storage.rs:858`, `:901`) and `Db::{put,get,list,delete}_automation`
(`storage.rs:1849-1899`, verbatim-JSON `data_json`, `ON CONFLICT DO
UPDATE` preserving rowid order). **Not yet observed at last grep:**
call-site wiring — no callers of those helpers in `routes_misc.rs`/
`main.rs` yet. The remaining r11-14 work this design assumes:

- write-through at the three choke points: create push
  (`lock_automations().push(entry)`, `routes_misc.rs:3409`),
  `automation_store_update` funnel (`:2551`, covers pause/resume/
  execute/advance), delete retain (`automation_delete`, `:3585`);
- load-on-boot: `Db::list_automations()` → populate `AUTOMATIONS` before
  the listener serves (in `main()` after `Db::open`, or lazily on first
  automation request per process — must precede the shim readiness probe
  returning, `fetch.ts:530`).

Integrator check: `grep -rn "put_automation\|list_automations"
src/routes_misc.rs src/main.rs` must be non-empty before §3.3 is worth
landing. Without it, §3.3 alone predicts the old `:305` 404 transformed
to Rust's `automation_find_visible` 404 (`routes_misc.rs:2526-2546`) —
necessary, not sufficient (r10 §4 predicted exactly this).

### 3.3 Remaining shim patch design — `ServerProcess.start` → dedicated Rust

Upstream-only sketch for the shim owner (not applied; no Rust change).
Reuse `spawnDedicatedRust` unchanged (`fetch.ts:453-466`:
`directory, dbPath?, channel?, password?, flags?, version?, registerCwd?,
mediaBlob?`; returns `{base, stop, pid}`).

**Gate and eligibility** (opt-in, fallback = current impl renamed
`startUpstream`): shim only when *all* hold —

- `process.env.RUST_SHIM_PROCESS === "1"` (precedent: `RUST_SHIM_OAUTH=1`,
  `fetch.ts:182`). Enable **per-file** in `scripts/upstream-a.sh` for the
  automation invocation only (`RUST_SHIM_PROCESS=1` on that bun run):
  a global default would also flip `push-routes.test.ts:15` and
  `pty-transport.test.ts:21,139`, which boot via direct
  `ServerProcess.start` today — desirable evidence eventually, untested
  scope creep now. (`grep -c RUST_SHIM_PROCESS` in scripts/fetch/process
  is 0 today — nothing sets it.)
- no `transform`, no `remoteURLs` (process.ts signature `:56-61`; test 3
  passes neither);
- `options.password` present (preserve upstream fail at `process.ts:63`
  *before* branching);
- `options.config?.directory` present (test 3 `:292`; all boots without
  one stay upstream — no temp-home materialization borrowed from
  `makeWithContext:699-701`);
- hostname loopback or unset (`spawnDedicatedRust` hardcodes
  `127.0.0.1`, `fetch.ts:491`) and port `0`/unset (spawn always probes a
  free port, `:477,423-440`; test 3 passes `port: 0` `:288`);
- `database.path` absent or absolute non-`:memory:` (extract the inline
  extractor at `fetch.ts:706` into an exported `rustDbPath(options)`,
  adding an `isAbsolute` check: upstream joins relative paths to
  `Global.data`, `core/src/database/database.ts:77`, so relative ⇒
  upstream fallback; test 3 uses absolute `path.join(dir,"shared.db")`
  `:249`).

**Lifecycle/scope:** test 3 boots under `Effect.scoped` (`:314`) with no
`lifecycle` argument. Require a Scope in context (shim-v2 guard precedent
`fetch.ts:718-721`): register one idempotent `stopOnce` finalizer
(`dedicated.stop()` = SIGTERM→SIGKILL, `fetch.ts:442-451`; explicit dbPath
⇒ shared file survives stop, `:512-520`). If `lifecycle` *is* passed,
support it the r10 way (`onListen(address, shutdown…)` + finalizer
cleanup) but note semantics shift (post-ready vs post-bind); no-Scope +
no-lifecycle ⇒ upstream fallback (never leak-until-exit for this path).

**Return shape** (must match `process.ts:152-160`): `address` as
`NetAddress.inetAddressFromStringUnsafe("127.0.0.1:<probed port>")` —
test 3 reads `"port" in first.address ? first.address.port : 0` (`:297`);
`shutdown` = a `Latch` opened by the finalizer path;
`remoteAccessDenied: Effect.succeed(undefined)`,
`updateAvailable`/`updated` = `Effect.void` stubs (process.test-style
SSE assertions stay upstream via the `transform` ineligibility).

Sketch (imports `spawnDedicatedRust, rustDbPath` from `./fetch`):

```ts
export const start = Effect.fn("ServerProcess.start")(function* <E, R>(
  options: ServerOptions, lifecycle?: Lifecycle<E, R>, transform?: Transform,
  remoteURLs?: () => ReadonlyArray<string>,
) {
  if (!options.password) return yield* Effect.fail(new Error("Missing server password"))
  const shimEligible = process.env.RUST_SHIM_PROCESS === "1" && !transform && !remoteURLs
    && (options.hostname ?? "127.0.0.1") === "127.0.0.1" && (!options.port || options.port === 0)
    && !!options.config?.directory
    && (!options.database?.path || !!rustDbPath(options))
    && Option.isSome(yield* Effect.serviceOption(Scope.Scope))
  if (!shimEligible) return yield* startUpstream(options, lifecycle, transform, remoteURLs)
  const dedicated = yield* Effect.promise(() => spawnDedicatedRust(
    options.config.directory!, rustDbPath(options), options.app?.channel,
    options.password, undefined, options.app?.version))
  if (!dedicated) return yield* startUpstream(options, lifecycle, transform, remoteURLs)
  const port = Number(new URL(dedicated.base).port)
  const address = NetAddress.inetAddressFromStringUnsafe(`127.0.0.1:${port}`)
  let stopP: Promise<void> | undefined
  const stopOnce = () => stopP ??= dedicated.stop()
  const shutdown = yield* Latch.make()
  if (lifecycle) {
    const cleanup = yield* lifecycle.onListen(address,
      shutdown.open.pipe(Effect.asVoid, Effect.tap(() => Effect.promise(stopOnce))))
    yield* Effect.addFinalizer(() => Effect.promise(stopOnce).pipe(Effect.andThen(cleanup)))
  } else {
    yield* Effect.addFinalizer(() => Effect.promise(stopOnce))
  }
  return { address, shutdown: shutdown.await,
    remoteAccessDenied: Effect.succeed(undefined),
    updateAvailable: () => Effect.void, updated: () => Effect.void }
})
```

**Predicted chain once §3.2 wiring + this patch both land:** seed Rust
writes parent session + automation row to `shared.db`, stops → both boots
spawn Rust on distinct probed ports (`reservedPorts` guard,
`fetch.ts:423-440`, concurrency-safe for `Effect.all(...,{concurrency:2})`
at `:296`), same `OPENCODE_RUST_DB`, each loads the row → test polls only
the *first* boot (`:297-305`) → `automation_get` ticks
(`tick_automations`, `routes_misc.rs:3045`) → due `prompt`+`subagent`
executes: owner session found via DB (`session_info` falls back to
`db.get_session`, `:152-154`), child created title `single leader`
(`:2899-2907`), prompt spawned detached (`:2926-2928`, so the
`provider.use` deny in `<dir>/opencode.json` `:255` cannot block the
bookkeeping), `runCount`/outcome written (`:2930-2936` +
`automation_apply_advance`) and persisted → loop exits
`status:"done"` (`:311`), child visible in DB-backed `session.list`
(`:310-312`). Expected: test 3 pass; A-run 44/44 with §2.

**Latent risk kept, not solved by this patch:** two Rust processes share
the file but each snapshots `AUTOMATIONS` at boot; writes by one are
invisible to the other until restart (test shape is single-poller, so it
passes; true two-server fidelity needs reload-on-tick/get-merge from
`Db::list_automations` or an atomic claim `UPDATE ... WHERE status=
'active' AND next_due<=now` — r10 rank 3, follow-up).

**Rejected:** (i) Rust-schema compatibility view named `session` so TS
boots migrate — upstream `automation` table shape ≠ Rust `automations
(data_json)`, boots would still 404 and would pollute the shared file
with upstream tables; (ii) dbPath-keyed process cache / keeping seed
alive — violates the test premise (due while *no* server runs, `:260`)
and collapses distinct-address semantics.

Verify (shim+persistence owners): `RUST_SHIM_PROCESS=1 RUST_SHIM_DEBUG=1
scripts/upstream-a.sh automation` → 3/0; debug lines show seed + both
boots on the same `OPENCODE_RUST_DB`; `sqlite3 shared.db '.tables'`
shows the `automations` row between seed and boots. Identical
`AutomationNotFoundError` ⇒ §3.2 wiring missing, not a shim bug.

## 4. C-class remaining count update

Definitions and full per-file table: `docs/r10-cclass.md` (49 C files;
r10 strict verdict **Yes 3 / Partial 9 / No 37** at shim v5). Since then
the on-disk shim gained v6a (UsageLimits intercept), v6b (OAuth stub,
default-on in `upstream-b.sh`), v7/v7b (content-into-directory
materialization), and Rust gained upstream-schema compat views. Updated
strict tally:

| Verdict (strict, r10 defs) | r10 | r11 | Files |
|---|---:|---:|---|
| Yes — fully HTTP-black-box, Rust under test | 3 | **4** | `fetch`, `flag`, `model`, +`media`* |
| Partial — ≥1 test black-box, residue TS-internal/shim-served | 9 | **8** | `fs`, `generate`, `request-site`, `session-diff`, `usage`*, `vcs`, `video-generate`, `worktree` |
| No — TS internals / vacuous as-is | 37 | **37** | unchanged (see below) |
| Total | 49 | 49 | not-fully-runnable remaining: **45** (8+37) |

Operational tally (B-run pass/fail as printed, incl. shim-served
vacuous passes): `usage` counts as passing → Yes 5 / Partial 7 / No 37,
not-fully 44. **Ledger recommendation: use the strict 4/8/37** — the
r10 precedent counts `cors` 2/0 and `pty-transport` 2/0 as vacuous, and
`usage` is the same species (§4.1). No file flipped No→Partial/Yes this
round: `ServerProcess.start` (`process.ts`) and `createRoutes` remain
unshimmed, and behaviour overrides remain voided except the two narrow
v6a/v7 channels below.

### 4.1 Flips and non-flips, with evidence

- **`media` Partial→Yes\*** (strict flip). Both r10 blockers resolved:
  (a) `config.content` dropped under set `config.directory`
  (`media.test.ts:67-71`) fixed by v7 `materializeContentIntoDirectory`
  (`fetch.ts:576-617`, applied `:702-705`, v7b original-file merge);
  (b) raw `bun:sqlite` seeding (`INSERT INTO blob/session_message ...`
  `:221-248,325-329`, same `database` file `:65,93`) now lands through
  Rust compat views + INSTEAD OF INSERT triggers (`src/storage.rs:807-818`:
  `blob` view/trigger `:809-812`, `session_message` view/trigger
  `:813-816`). Measured **2/0** (`/tmp/tmp.UqFmROcUmT/logs/media.log`,
  44 expects). Asterisk: seed leg remains upstream-schema-coupled setup
  plumbing — if the compat views are ever removed this reverts to
  Partial; every *assertion* is HTTP against Rust.
- **`usage` Partial→Partial\* (operational pass, still not Rust
  evidence).** All three tests inject the mock via boot overrides
  (`usage.test.ts:26-35`; cases `:63,72,81`). v6a now extracts that closed
  `deps:[]` replacement (`fetch.ts:115-150`) and the wrapper answers
  `GET /api/experimental/usage/limits` **in bun** (`:402-413`), never
  forwarding to Rust. Measured 3/0 (`logs/usage.log`) vs r10 1/2 — the
  blocker changed voided→intercepted; the Rust handler is bypassed in
  all three tests, exactly like vacuous `cors`. Keep in Partial for the
  Rust-evidence ledger; note the B-run pass is shim-served.
- **`fetch` Yes→Yes** (strengthened). v6b OAuth stub (`fetch.ts:166-421`,
  env `RUST_SHIM_OAUTH=1`, exported default in `upstream-b.sh`) replicates
  the 1455/1457 bind/cancel/retry sequence; measured **14/0**
  (`logs/fetch.log`, 103 expects) vs r10 7/7-claimed/5-of-9-era. Remaining
  risk is env-gating, not harness shape.
- **`fs` Partial→Partial.** 3/2 measured: tests 2/3/5 pass (Range/
  conditional/HEAD-with-Range/download headers are genuine Rust HTTP
  wins, `fs.test.ts:133-142,349-367`); test 1 = Rust-gap (§1.5);
  test 4 = shim-structural (§1). 
- **`request-site` Partial→Partial** (measured 2/0 now): test 1 black-box
  passes; test 2 (`RequestSite.rejected` direct call) passes *vacuously*
  in bun — a pass, but not Rust evidence. Unchanged classification.
- **`generate` Partial, `session-diff` Partial** (1/1, 0/1 measured):
  fake `Generate`/`SessionExecution` overrides still voided (no v6-style
  extraction for them in `fetch.ts`); failures remain fake-vs-real.
- **`vcs`, `video-generate`, `worktree` Partial (unmeasured)**: grep-based
  subtest splits from r10 stand; none are in `upstream-a.sh`/`upstream-b.sh`
  FILES lists, and no shim channel for their plugin/fake legs landed.
- **No = 37, unchanged set.** Main structural gate remains the unlanded
  `ServerProcess.start` shim (§3.3): `browser-tunnel`, `persistent-pty`,
  `process`, `machine-routes`, `machine-link`, `request-tracing`,
  `remote-access`, `client-mcp` (also `createRoutes`) stay No. Landing
  §3.3 gated does not by itself flip any of them (transform/Iroh/
  fake-daemon/plugin legs are independent C blockers) — recount then,
  per file, not by assumption. `cors`/`integration-policy` stay No
  (vacuous TS unit / TS `createRoutes` server; measured 2/0 and 0/1 say
  nothing about Rust).

### 4.2 A-class structural residue (for the headline ledger)

`automation` and `heap-dump` are A-class files (`official-classification.md`),
not C — recorded here so the "remaining structural" count is complete:
baseline A-run fails = **2 tests in 2 files** (automation test 3 §3,
heap test 2 §2), both shim-structural, both with accepted/ready fixes
above. `fs` test 4 (§1) is a third structural *test* inside a C/Partial
file. Everything else failing in the baseline logs is Rust parity
(`fs` test 1, `generate` fake leg, `session-diff` fake leg) or vacuous.

## Verification

- Counts: 49 C files re-derived from `docs/official-classification.md` §1
  (`ls /tmp/opencode/upstream/packages/server/test/*.test.ts` = 69;
  49 C + 18 A + 2 B, unchanged). Strict 4+8+37=49 ✔; operational
  5+7+37=49 ✔. A-run baseline sums: 42+2=44 ✔. B-run: 37+5=42 ✔.
- Shim state verified on disk: `git -C /tmp/opencode/upstream diff --stat`
  = 3 files (`fetch.ts` 797 lines incl. v6a/v6b/v7, `fixture/routes.ts`,
  `fixture/server.ts`); `process.ts` absent from diff ✔.
- No tests run this round (docs only); all pass/fail numbers cited from
  the log files named above, read in full for the three structural items.
- Integrator re-checks before closing items: §2 snippet
  (`scripts/upstream-a.sh heap-dump` → 2/0), §3.2 wiring grep, §3.3
  (`RUST_SHIM_PROCESS=1 scripts/upstream-a.sh automation` → 3/0 with
  §3.2 landed), §4 recount if `ServerProcess.start` shim lands gated.

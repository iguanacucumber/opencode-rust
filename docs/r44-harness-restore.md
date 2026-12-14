# R44 — upstream harness restore after tmpfs wipe (shim v16)

Round 44 harness-restore subagent. Owns only `/tmp/opencode/upstream`
(shim patches) and this doc. No repo `src/`/`scripts/` edits. Procedure
followed: `docs/r19-harness-restore.md` (read first), then
`docs/UPSTREAM-TESTS.md` r18/r19/r42 sections and the
`scripts/upstream-{a,b,c}.sh` env contracts. `bun` always `nice -n 10`;
no cargo run (binary `target/debug/opencode-rust` dated 2026-12-14 16:48
was newer than every `src/*.rs`).

## State found on entry

- `/tmp/opencode/upstream` present: `v2.5.1` (`d98c6c1`), restored by the
  probe agent. Only `packages/server/src/routes.ts` modified (+284,
  r44 iroh probe). `src/fetch.ts`, `src/process.ts`,
  `test/fixture/{routes,server}.ts` pristine (0 shim markers).
- Probe diff saved before any edit to `/tmp/opencode/r44-probe-routes.patch`
  (309 lines) so the probe region could be verified after merging.
- Repo HEAD `e57e80a` + parallel r44 uncommitted work (untouched).

Final upstream diff: 5 files, +3747/−29
(`src/fetch.ts` 2858 lines, `src/routes.ts` 945, `src/process.ts` 410,
`test/fixture/server.ts` 184, `test/fixture/routes.ts` 64). Full diff
snapshotted to `/tmp/opencode/r44-shim.diff` (3908 lines) — still tmpfs;
persist it outside `/tmp` per r19 §8 before relying on it long-term.

## Patches restored (validation counts)

Smoke (required): `upstream-a.sh config` **9/9**, `upstream-b.sh flag`
**5/5**. Full matrix re-run afterwards, sequentially, exit 0 each:

| Runner | Result |
|---|---|
| A (22 files) | **57/57 pass, 0 fail** |
| B (13 files) | **42/42 pass, 0 fail** |
| C (15 files) | **36/36 pass, 0 fail** |

Counts match the r42 ledgers in `docs/UPSTREAM-TESTS.md` exactly.

| File | Restored layers |
|---|---|
| `src/fetch.ts` | v1 forwarder (`rustTestURL`/`rustForwardTo`, SSE destroy-on-close v14); v2 `spawnDedicatedRust` (ports 14601–15600 rotating+reserved, readiness 50 ms/10 s/500 ms, auth-aware probe treating 401 ready, SIGTERM 3 s→SIGKILL 1 s, owned temp DB `opencode-rust-shim-db-*`); v3/v4 option→env (`OPENCODE_RUST_PASSWORD/VERSION/CHANNEL/DB`, explicit `OPENCODE_RUST_MEDIA_BLOB`, `OPENCODE_RUST_REGISTER_CWD`, `OPENCODE_RUST_NO_EXECUTION_PLANE`, `OPENCODE_RUST_TRUST_PEER_HEADER` under `RUST_SHIM_TRUST_PEER=1`, pty root/handoff env); v5 `Flag.Overrides` via `Effect.serviceOption` (string→verbatim, explicit `undefined`→`""`, unset→inherit); v7/v7b `materializeContentIntoDirectory` (exported; snapshot-merge onto pre-shim file, cors union+dedupe, non-object verbatim) + `mediaBlobFlag`; replacement extraction (`findReplacement` via `LayerNode` symbol view, node-implementation layer + provided deps, leaked extraction scope); fake contexts (`LocationServiceMap` with `Location.Service`+`Permission.Service`+`Artifact.Service`+MCP fakes, `SdkPlugins` fake with forked plugin effects); v6a usage, v8a generate (+schema-error 500/400 shapes), v8b session-execution (forward prompt, run fake `wake` on extracted Bus, insert assistant row by `Step.Started` id into Rust DB via `session_message` compat view), v9 video (global `(dbPath,directory)` job/blob registry, Range/ETag/304/416, delete cascade, traversal 400), v6b OAuth loopback (1455 `/cancel`+retry→1457×10→exact 400 body, gated `RUST_SHIM_OAUTH=1`, retry delay from `CallbackBindRetryDelay` Reference), v11c voice, v12 job (eager extraction on memory Database, Rust session/descendant lookups), v10 VCS capture (editor `add`/`default.set`, init 501, base 503), v11a artifact (promise-plugin packages, local disk-memory store + `s3` impl, view 308/CSP, cross-location 404, provider-removed 404), worktree plugin engine (see fixture server), machine-workspace (registry extraction, memory-driver materialization to temp tree + Rust registration, tilde rewrite, broken 503, list path rewrite), provider pending-window (drop config providers while plugin pending; pending get → 404), RPC dispatch (schema decode + handler defects → exact 500 `RpcInternalError`), Session fake (`create`/`inbox` proxied to Rust). |
| `src/process.ts` | `ServerProcess.start` gate (`startUpstream` renamed only): opt-in `RUST_SHIM_PROCESS=1`, no transform/remoteURLs, loopback or unset host, port unset/0, DB absent/`:memory:`/absolute, `Scope` present; r42 config materialization (`materializeContentIntoDirectory(directory, content, cors)`) before spawn; exact upstream return shape (`inetAddressFromStringUnsafe`, latch `shutdown`, void update stubs); `startRealServerBoot` global `__rustShimRealServerBoot` bypass. |
| `src/routes.ts` | v13 `createRoutes`/`createEmbeddedRoutes` forwarder layer (inst layer via `acquireRelease`, `HttpRouter` catch-all converting `HttpServerRequest`→web `Request`, trust-peer/host headers under `RUST_SHIM_TRUST_PEER`, fake `LocationServiceMap`/`SdkPlugins`/`CodeModeApi` services; CodeMode fake POSTs `{url:"opencode://"+path, method, headers, body}` to Rust `/api/codemode/fetch` and unwraps `{status,body}`); client-MCP WS bridge (upstream-dial-first ordering, verbatim query + header allowlist, close-code propagation parsed from `SocketError` message, TCP-close poll wait + scoped-finalizer session close — see deviations); **probe region preserved** (see merge note). |
| `test/fixture/server.ts` | `startServer` dedicated spawn (`secret`/`test-version`, temp DB, mkdir best-effort, Scope finalizer + module set + synchronous exit-kill, fallback `{base: rustTestURL(), headers: {}}`); fd-hold proxy (process-global `fetch`, once: only `GET /api/fs/read/*`, holds bun-process fd via `fs.openSync` until stream end/cancel/abort, forwards unheld on miss); worktree/session interception for plugin projects (below). `RUST_SHIM=0` → upstream `ServerProcess.start` branch. |
| `test/fixture/routes.ts` | `serveRoutes` (dedicated only with `config.directory`, else shared `RUST_TEST_URL`; flags+OAuth-delay read from context; Scope finalizer); `pluginsLoaded` no-op. `RUST_SHIM=0` → upstream branch. |

Worktree plugin engine (in `fetch.ts`, driven from the fixture-server
fetch wrapper because `startServer` tests dial Rust directly): reads
`plugins` from global + project config (ancestor walk to git root),
imports promise-style packages in bun, runs `setup(ctx)` with fake
`worktree`/`storage`/`experimental.artifact` domains, records
`tree:<dir>→source` storage on Rust-forwarded creates, labels rows with
the plugin strategy id on list (plugin `list()` rows merged, removed
dirs filtered), executes plugin `remove` (force-required → exact 400
`WorktreeError` body), loads canonical strategies on refresh (delegate
plugin `ctx.worktree.create` forwards to Rust with auth), and merges
plugin-loaded locations into `GET /api/debug/location`. First session's
project mapping wins (canonical clone root).

## Probe merge (routes.ts)

The probe agent's +284 region is preserved verbatim except the gate:
`r44Gate` changed from `!!process.env.RUST_BIN` to
`process.env.RUST_SHIM_IROH === "1"` (comment added). Reason: every
runner exports `RUST_BIN`, so the original gate would hijack all
`createRoutes` calls and break the v13 forwarder/C files. Reproduce the
probe with `RUST_SHIM_IROH=1 RUST_BIN=<bin>` (per `docs/r44-iroh-probe.md`);
without it the restored v13 shim serves `createRoutes`. Verified by
diff: probe symbols (`R44_SEED`, `r44Spawn`, `r44Layer`, both
`r44Gate()` call sites) intact. Known probe caveat carried over
unchanged: embedded-password spawn divergence (`docs/r41-machine-link.md`)
is not addressed here.

## Deviations from the r19 doc (reconstruction decisions)

r19 is a behavioural spec, not code; the following were reconstructed
from runner contracts, later-round docs (r21/r23/r24/r27/r32/r41/r42)
and test failures, iterated file-by-file:

1. **Unified shim core.** Prior shim duplicated intercept logic in
   `fetch.ts` and `routes.ts` (r27 cites identical flag code in both).
   Restored design implements interception once in `fetch.ts`
   (`handleShimRequest` + `shimInterceptors`) and delegates from
   `makeWithContext`, `serveRoutes` and `createRoutes`. Behavioural
   contract identical; internal layout differs.
2. **Channel default.** Forced `OPENCODE_RUST_CHANNEL=channel ??
   RUST_SHIM_CHANNEL ?? "unknown"` (r41-browser-tunnel:275 evidence:
   fallback `"unknown"` forced at old `fetch.ts:337`). This supersedes
   r19 §4.3's "set dev only" wording, which predates Rust's
   unset-means-dev channel default.
3. **Gate predicates.** `fetch`/`serveRoutes`/`createRoutes` shims are
   disabled by `RUST_SHIM=0` (upstream branches kept); `createRoutes`
   additionally requires `RUST_BIN` or `NODE_ENV=test` (r41) and the
   real-boot bypass global. Fixture `startServer` honors `RUST_SHIM=0`
   via the upstream `ServerProcess.start` branch.
4. **Extraction via node-implementation layer.** Building the compiled
   node would wire its real deps (e.g. Config from `HOME`) over shim
   provides; extraction therefore builds the target node's own
   implementation layer with provided fake deps (Config-for-directory,
   memory Database, shared Bus). Leaked extraction scope by design.
5. **Request body in routes handler** uses `req.text` instead of
   `Stream.runCollect(req.stream)`, which defects on
   web-handler-created requests in this Effect version (observed
   400-empty on POST `/api/pair`). Trade-off: non-UTF8 bodies through
   `createRoutes` are decoded as text.
6. **Client-MCP bridge specifics** (r24 §4 adapted): downstream
   `reader.pull` can hang past client close and ignores
   timeout/interruption in Bun's NodeWS adapter, and `Effect.raceFirst`
   blocks on the uninterruptible loser. Restored bridge forks both
   loops detached, waits by polling TCP-close/upstream-end flags, and
   closes the session from a scoped finalizer (connection close
   interrupts the request fiber at the poll boundary). Close codes are
   parsed from the `SocketError` message (`"1012: service restart"`).
   A 250 ms pull-timeout ping probe remains in the down loop (harmless
   JSON-RPC notification; liveness actually comes from the TCP watcher).
7. **Session fake + stateful lifecycle in `makeShimContext`.**
   `LocationServiceMap.keys` returns only seen refs (admit-location
   expects `[]`); `has()` is lifecycle-aware. Prior shim's exact fake
   surface is not documented beyond r23 §6.1; this matches the tests.
8. **Worktree interception point.** r19 §4.10 describes handler-side
   interception; `startServer` tests bypass `serveRoutes`, so the
   engine also runs in the fixture-server global-fetch wrapper
   (the only bun-side point on that path). Handler path shares the
   same `handleWorktreePluginRequest`.

Not restored (by design, unchanged from r19): `machine-link`,
`machine-iroh` (probe-gated only), `workerd*`, `defect-response`
(Database deliberately absent from fixture context), `flag-channel`,
`session-instances`, `fetch-option` — all remain NOT-RUN in
`scripts/official-full.sh` terms.

## Validation record

```sh
# builds (all 5 touched files, transpile-only)
nice -n 10 bun build src/fetch.ts --target=bun        # ok
nice -n 10 bun build src/process.ts --target=bun      # ok
nice -n 10 bun build src/routes.ts --target=bun       # ok
nice -n 10 bun build test/fixture/routes.ts --target=bun  # ok
nice -n 10 bun build test/fixture/server.ts --target=bun  # ok

# smoke (required)
nice -n 10 ./scripts/upstream-a.sh config   # 9/9 PASS
nice -n 10 ./scripts/upstream-b.sh flag     # 5/5 PASS

# full matrix (sequential, exit 0 each)
nice -n 10 ./scripts/upstream-a.sh          # 57/57, 22 files
nice -n 10 ./scripts/upstream-b.sh          # 42/42, 13 files
nice -n 10 ./scripts/upstream-c.sh          # 36/36, 15 files
```

Logs: `/tmp/opencode/r44-full-{a2,b,c}.log`. Runner baseline JSONs
under `~/.cache/opencode-rust/` were overwritten by these runs
(filtered runs replace baselines by design).

Cleanup done: stray `__pty-daemon` children from the persistent-pty
run killed; no `opencode-rust` processes remain; ports
14301/14311/14321/1455/1457 verified free; dedicated 146xx ports free
after each runner (runner-internal cleanup + final check).

## Matrix-ready verdict

**Matrix-ready.** The tmpfs-wiped harness is restored to the exact
r42 ledgers (A 57/57, B 42/42, C 36/36), smoke gates config 9/9 and
flag 5/5 pass, and the probe shim coexists behind its explicit gate.
Durability warning unchanged from r19 §8: the shim still lives only in
`/tmp/opencode/upstream` (+ snapshot at `/tmp/opencode/r44-shim.diff`);
persist the 5-file diff outside tmpfs before the next restart, or
re-apply from this doc + the r19 procedure. Bun-served intercepts
(usage, generate, video, job, voice, artifact, OAuth, workspace/RPC/
provider-pending windows, worktree strategy execution) remain
operational-only evidence; the strict Rust tally is not moved by
this restore.

# R10 automation.test.ts test 3 — shared-DB shim: verdict, patch sketch, ranks

Subagent 25/32, docs only. Owns only this file; upstream patch in §4 is a
sketch for the owning subagent, not applied.

Sources: log `/tmp/tmp.7Pr4CTZxx4/logs/automation.log` (mtime
2026-12-12 20:47:43 +0400, 72 lines: **1 pass / 2 fail, 21 expects**);
test `/tmp/opencode/upstream/packages/server/test/automation.test.ts`
(315 lines); shim `packages/server/src/fetch.ts` (v5, 356 lines);
unshimmed `packages/server/src/process.ts` (306 lines).

## 1. Verdict

1. **Shim honors explicit `database.path` for `ServerFetch.make` — yes.**
   `makeWithContext`: `dbPath = options.database?.path && !== ":memory:"
   ? path : undefined` (`fetch.ts:278`) → `spawnDedicatedRust(directory,
   dbPath, …)` (`:281`) → `OPENCODE_RUST_DB: dbPath ??
   path.join(dbDir, "opencode-rust.db")` (`:136-143`); explicit path ⇒
   `ownsDbDir=false`, `stop()` does not delete it (`:164-172`). Rust side:
   `main.rs:1208-1212` opens that env path (`storage::Db::open`).
   Two `ServerFetch.make` calls with same absolute path ⇒ two dedicated
   Rust processes (distinct probed ports, `:79-95,131`), same SQLite file
   (WAL, `busy_timeout=5000`, `storage.rs:822-823`).
2. **Test 3's two boots never touch that path.** Boot = `ServerProcess.start`
   ×2 (`automation.test.ts:285-296`), and `process.ts` is real upstream TS:
   no shim branch (contrast `fixture/server.ts:61` and `fetch.ts`).
   TS boots open `shared.db` themselves (`routes.ts:196`
   `Database.configured(options.database)`; absolute path verbatim,
   `core/database/database.ts:77`) and fork the real scheduler
   (`process.ts:139` `Automation.Service.run`). Seed server is shimmed
   Rust; boots are TS — split-brain by construction.
3. **Deeper blocker: Rust automations are process-local, never persisted.**
   `static AUTOMATIONS: Mutex<Vec<Value>>` (`src/routes_misc.rs:93`),
   create = `lock_automations().push(entry)` (`:3244`), no `automation`
   table in Rust schema (`storage.rs:824-841`: sessions/messages/
   inbox/events/blobs only — cf. upstream `core/automation/sql.ts:11-43`).
   Shared file therefore shares sessions, **not** automations. Even
   perfect forwarding (or Rust boots) still loses seed on seed-process
   stop. §5.

## 2. Log: test 3 first failing assertion

Log `:40-67` (165.89 ms):

```
AutomationNotFoundError: Automation not found: aut_n1h1Zd1bjQfrCgLAv1h1Zd
  at declared (…/client/src/promise/generated/client.ts:3461)
(fail) starts one child for a due automation when two servers share a database
```

Maps to first poll call, before any `expect`:

```ts
// automation.test.ts:303-312
let current = await api.experimental.automation.get({ automationID: createdID }) // :305 ← throws
while (current.status === "active" && …) { … }
expect(current).toMatchObject({ status: "done", runCount: 1 })                    // :311 unreached
expect(started).toHaveLength(1)                                                    // :312 unreached
```

`createdID` = `:272-279` seed (`ServerFetch.make` scope, `in 20 millis`
trigger, `to:{subagent:"general"}`, name `"single leader"`), 40 ms wait
`:283` so due "while no server is running" (`:260`).

Why 404: seed Rust wrote automation only in its own vec, then scope-close
finalizer SIGTERMs it (`fetch.ts:283-284`). TS boots open same file,
migrations create empty upstream `automation` table, handler maps
`Automation.NotFoundError` → `AutomationNotFoundError`
(`handlers/automation.ts:47,55-65`) — declared-status throw at client.
Seed *session* survives (DB table); automation row never existed in file.

Contrast (same log, 1 pass = test 2): `startServer` fixture spawns one
dedicated Rust for whole test (`fixture/server.ts:61`); seed + due +
poll-get share one process memory ⇒ lazy tick executes it. Test 1 fail
(`UnexpectedStatus: 200`, log `:4-39`) is separate Rust-validation class,
out of scope here.

## 3. Workaround check: many `ServerFetch.make`, same `database.path`

| Aspect | Result |
|---|---|
| Explicit absolute path (test: `path.join(dir,"shared.db")` `:249`) | forwarded verbatim to `OPENCODE_RUST_DB` (`fetch.ts:143`) |
| `:memory:` | shim drops it (`:278`) → fresh tmp file per spawn (`:143`); sharing impossible — matches upstream per-process memory |
| Relative path | shim passes verbatim (child cwd = harness cwd); TS joins `Global.data` (`database.ts:77`) — divergence; test uses absolute, moot |
| Spawn failure | silent fallback to shared `RUST_TEST_URL` (`fetch.ts:288-290`) — `RUST_SHIM_DEBUG` only; breaks sharing/isolation silently |
| Concurrent same-file Rust processes | distinct ports; sessions/messages shared via SQLite; automations **not** (§1.3) |

So workaround is real for DB-backed state, insufficient for test 3.

## 4. Shim patch sketch — `ServerProcess.start` → dedicated Rust (upstream only, NOT applied)

Reuse existing `spawnDedicatedRust` signature unchanged — test 3's boot
options map 1:1 (`config.directory`, `database.path`, `password`,
`app.version`, `port:0`→probed, host `127.0.0.1` hardcoded `:145`;
v5 auth-aware probe `:177-183` makes `secret` work). Extract dbPath
helper to avoid drift with `makeWithContext:278`; gate `RUST_SHIM_PROCESS=1`,
upstream fallback for `transform`/`remoteURLs`/non-loopback/nonzero-port/
relative-dbPath/spawn-failure (rename current impl `startUpstream`).

```ts
// fetch.ts: export the :278 extractor (needs `import { isAbsolute } from "node:path"`)
export const rustDbPath = (options: ServerOptions) =>
  options.database?.path && options.database.path !== ":memory:" && isAbsolute(options.database.path)
    ? options.database.path : undefined   // relative ⇒ caller falls back upstream (TS joins Global.data)

// process.ts (sketch; imports: spawnDedicatedRust/rustDbPath from ./fetch — already Latch/Ref/Scope/Option/NetAddress)
export const start = Effect.fn("ServerProcess.start")(function* <E,R>(
  options: ServerOptions, lifecycle?: Lifecycle<E,R>, transform?: Transform,
  remoteURLs?: () => ReadonlyArray<string>,
) {
  const shimEligible = process.env.RUST_SHIM_PROCESS === "1" && !transform && !remoteURLs
    && (options.hostname ?? "127.0.0.1") === "127.0.0.1" && (!options.port || options.port === 0)
  if (!options.password) return yield* Effect.fail(new Error("Missing server password")) // upstream :63
  if (!shimEligible || !options.config?.directory || (options.database?.path && !rustDbPath(options)))
    return yield* startUpstream(options, lifecycle, transform, remoteURLs)
  const dedicated = yield* Effect.promise(() => spawnDedicatedRust(
    options.config.directory, rustDbPath(options), options.app?.channel,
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
  } else if (Option.isSome(yield* Effect.serviceOption(Scope.Scope))) {
    yield* Effect.addFinalizer(() => Effect.promise(stopOnce))
  } // else: leak-until-exit like fixture/server.ts (register pid kill handler)
  return { address, shutdown: shutdown.await,
    remoteAccessDenied: Effect.succeed(undefined),
    updateAvailable: () => Effect.void, updated: () => Effect.void }  // stubs: caveats below
})
```

Caveats (from r9 §3, still apply): `updateAvailable`/`updated` SSE and
`remoteAccessDenied` policy string are stubbed — process/remote-access
tests relying on them need upstream path or real Rust endpoints; `onListen`
fires post-ready vs upstream post-bind (stricter, safe); nonzero port
needs spawn-opts extension (current spawn always probes `:131`).

**Predicted effect alone:** test 3 boots become Rust↔Rust on `shared.db`,
but fails at same `:305` — now Rust's `automation_find_visible` 404
(`routes_misc.rs:2369-2377`, same tag). Shim is necessary, not sufficient.

Rejected hack: dbPath-keyed process cache / keeping seed server alive in
shim. Violates test premise (due while *no* server running, `:260`),
collapses two servers into one (breaks distinct-address/bind semantics
other `process` tests assert), and shim has no channel to inject the
seeded automation JSON into boot processes anyway.

## 5. Required companion (Rust, other owner): persist automations

Minimal, at existing choke points in `src/routes_misc.rs` + `storage.rs`:

- `Db::open`/`in_memory`: add `automations(id TEXT PRIMARY KEY, entry_json TEXT)`
  to schema batches (`storage.rs:824-841,871-881`); `Db::{upsert,delete,load}_automation`.
- Write-through: `automation_store_update` (`:2386-2393`, already the
  mutation funnel for pause/resume/execute/advance) persists after mutator;
  create (`:3244`) upserts; delete (`:3420-3424`) deletes row.
- Load-on-boot: populate `AUTOMATIONS` from table when `AppState` built →
  seed writes row, stops, both boots load it. Poll-get on first boot ticks
  it (`automation_get:3304` → `tick_automations:2880`), executes subagent
  child titled with automation name (`:2734-2742`, title=`"single leader"`
  matches `:310` filter), sets `runCount/lastOutcome` (`:2764-2771`) →
  `:311-312` satisfiable via first server. Child session is DB-backed,
  visible in `session.list` (`:310`).

## 6. Ranked fixability

| Rank | Fix | Owner | Size | Effect on test 3 |
|---|---|---|---|---|
| 1 | `ServerProcess.start` shim (§4): forward `database.path`→`OPENCODE_RUST_DB` per boot | upstream `process.ts`/`fetch.ts` | S (~40 lines) | Boots become Rust; still 404 at `:305`. Also unmasks all `ServerProcess` tests (r9 §3 list) |
| 2 | Persist automations: `entry_json` table + write-through at `automation_store_update`/create/delete + load-on-boot (§5) | Rust `storage.rs`, `routes_misc.rs` | M | **Gating fix.** 1+2 ⇒ predicted pass (§5 chain); verify `provider.use`-deny config (`:253-256`) doesn't block child creation before `runCount` write — re-measure |
| 3 | Cross-process claim/leader lease: atomic `UPDATE…WHERE status='active' AND next_due<=now` in `BEGIN IMMEDIATE`, or `kv` lease mirroring `core/kv/lease.ts:28-43` | Rust | M–L | Not exercised by this test's single-poller shape (only first server gets poll traffic; no background tick in Rust, `:2129-2130`) — latent duplicate-child risk only; required for true two-server fidelity |
| 4 | Upstream-shaped `automation`+`kv` tables (§1.3 refs) | Rust | L | Only needed if unshimmed TS boots must read Rust-seeded rows (mixed mode); defer while shim is the harness path |

Verification for patch owners: ranks 1+2 in, `RUST_SHIM_PROCESS=1 RUST_SHIM_DEBUG=1` rerun
→ test 3 should pass `:305` (spawn debug lines show both boots + seed on
same `OPENCODE_RUST_DB`); `sqlite3 shared.db '.tables'` shows `automations`
row between seed and boots. Without rank 2, expect identical
`AutomationNotFoundError` — that is the predicted signature, not a shim bug.

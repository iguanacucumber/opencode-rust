# Round 27-5 — `defect-response.test.ts` assessment

Verdict: **No — not honestly runnable. File stays `NOT-RUN` (C).**
Probe confirms prior static call (`docs/r26-remaining.md:134`, defer/L):
injecting `SQLITE_FULL` into Rust's own connection from the shim is not
possible, and Rust today does not map storage failures to the upstream
500 shapes on the routes this file exercises — it logs and returns 200,
or (under `ulimit -f`) dies by `SIGXFSZ` with no response at all.
Making the upstream file pass would require shim-manufactured fault
responses (rejected as evidence) or a Rust parity change first (§5).

No builds run. No `src/`/shim edits. Probes used the existing
`target/debug/opencode-rust` on port 14386 with temp DBs under
`/tmp/opencode/r27-defect-probe{,3}/`. Optional bun baseline run
skipped: crash point is statically conclusive (§2) and the harness
is shared with parallel agents.

## 1. Which routes / assertions

Upstream: `/tmp/opencode/upstream/packages/server/test/defect-response.test.ts`
(105 lines). Mechanism under test is upstream middleware, not any
handler: `packages/server/src/middleware/defect-response.ts:12-40`
(global) replaces Effect's empty-500 body with
`{_tag:"UnknownError", message, ref}` where
`message = StorageFailure.message(cause) ?? "Server failed to handle
the request. Check server logs for details."`, `ref = err_<uuid[0:8]>`,
and logs `request failed` annotated with `ref` + redacted route.
`packages/core/src/database/storage-failure.ts` maps SQLite primary
codes: 5/6 → "Storage is in use by another process", 8 → "Storage is
read-only", 10 → "Storage couldn't be read or written", 11/26 →
"Storage is damaged", 13 → "Storage is full", 14 → "Storage couldn't
be opened" (extended codes masked with `& 0xff`).

Boot (`:14-47`): `serveRoutes({database:{path:<tmp>/opencode.db},
models:{fetch:false}, ...}, [Global.node.replace(tempGlobalLayer)])`,
then `db = Context.get(server.context, Database.Service).db` (`:25`),
then `session.create` via the in-process client API.

| Leg | Injection | Request | Exact assertion |
|---|---|---|---|
| 1 (`:49-65`) "full disk" | `db.run("PRAGMA max_page_count = 1")` (`:55`, comment: SQLite never lowers limit below current size, so growth fails) | `POST /api/session/{id}/prompt` `{text: "x"×60000}` (`:57`) | 500, body `toEqual` exactly `{_tag:"UnknownError", message:"Storage is full", ref:/^err_[0-9a-f]{8}$/}` (`:58-63`) |
| 2 (`:67-84`) "other defects" | `CREATE TEMP TABLE session_v2 (shadow text)` (`:72`) — per-connection temp schema shadows the real `session_v2` | `GET /api/session/{id}` (`:73`), then `DROP TABLE temp.session_v2` | 500, exactly `{_tag:"UnknownError", message:"Server failed to handle the request. Check server logs for details.", ref:/^err_[0-9a-f]{8}$/}` (`:75-80`); plus `GET /api/does-not-exist` → 404 (`:82`, status only) |
| 3 (`:86-105`) "log redacts credentials" | same TEMP shadow (`:94`) + in-process `Logger.make` capturing `CurrentLogAnnotations.route` (`:91-93`), logger installed via `Context.make(Logger.CurrentLoggers, …)` on `server.handler` (`:95-100`) | `GET /api/session/{id}?ticket=1.secret&auth_token=b3BlbmNvZGU6c2VjcmV0` | 500; captured routes contain exactly ``GET /api/session/{id}?ticket=REDACTED&auth_token=REDACTED`` (`:102-103`) |

Leg 2's 404 is the only assertion Rust already satisfies standalone
(probe §4, and active `tests/official_security.rs:1050-1066`
`unknown_api_route_404`). Legs 1 and 3, and leg 2's 500, do not.

## 2. Injection point — shim side

**`Database.Service` is absent from the shim context → all 3 legs die
pre-HTTP, before any seeding.** Shim `serveRoutes`
(`packages/server/test/fixture/routes.ts:92-117,264`): `fakeContext()`
provides only `Artifact.Service` (per-directory fake),
`LocationServiceMap.Service`, and optionally `Workspace.Service`.
`Context.get(server.context, Database.Service)` at
`defect-response.test.ts:25` therefore throws inside `boot` — no test
body ever runs. (Same conclusion as r4/r10; context gained
Artifact/Workspace fakes since, still no Database.)

Could the shim expose the real Rust DB file instead? Mechanics:

- `serveRoutes` spawns dedicated Rust when `config.directory` + Scope
  (`routes.ts:268-283`) via `spawnDedicatedRust(directory, undefined,…)`
  (`packages/server/src/fetch.ts:266-305`): DB path defaults to
  `mkdtemp(os.tmpdir()/opencode-rust-shim-db-)/opencode-rust.db`,
  passed as `OPENCODE_RUST_DB` (`fetch.ts:330`). The test's
  `options.database.path` (`:19`) is **never forwarded** — shim DB ≠
  the path the test thinks it seeded. `spawnDedicatedRust` does return
  `{base, stop, pid, dbPath}` (`fetch.ts:456`), but `serveRoutes`
  discards everything except `base` (`routes.ts:282`).
- So a shim patch *could* physically expose `dbPath` (e.g. add a fake
  `Database.Service` whose `.db.run(sql)` opens `bun:sqlite` on that
  file). It would still not work, because both injections are
  **connection-affine** and Rust owns a different connection:
  - `PRAGMA max_page_count` is a per-connection setting; it is not
    persisted in the DB file and does not affect other connections.
    Setting it on a bun handle changes nothing for Rust's writes.
  - `CREATE TEMP TABLE session_v2` lives in the temp schema of the
    connection that created it — invisible to Rust's connection.
    Rust also has no `session_v2` table at all: its schema is
    `sessions`, `messages`, `inbox_items`, … (`src/storage.rs:1015ff`)
    behind a single `Mutex<Connection>` (`src/storage.rs:1003-1004`).
  - Persistent seeding via a second connection (drop/rename/corrupt
    `sessions`) also fails to produce a 500: Rust is memory-first —
    `find_info` returns the in-memory session before touching the DB
    (`src/session.rs:767-772`), and DB read failures collapse via
    `.ok().flatten()` / `unwrap_or_default()` to 404/empty, not 500.
    Leg 2/3's session was just created in-process, so it is in RAM.
- Pre-seeding a full-disk condition *before* spawn: read-only DB/dir
  fails startup pre-HTTP (`journal_mode=WAL` verified at open,
  `src/storage.rs:934-941`; cf. `official_security.rs:1023-1024`
  "startup RO DB exits pre-HTTP"). Chmod after startup does not bite —
  Rust holds rw WAL/-shm fds already. A tiny tmpfs would work in
  principle but cannot be mounted in this environment, and the shim
  has no tmpfs machinery.
- Shim-side manufactured 500s (intercept prompt/GET when "armed" by
  translating `db.run(...)` calls) would make the file green but the
  evidence would be the shim's, not Rust's — same rejection class as
  the r26 "invented Rust fault route only (divergent surface); defer".

## 3. Rust today — rusqlite errors do not map to upstream shapes

No `StorageFailure` equivalent exists in Rust (no code-13 → "Storage
is full" mapping anywhere in `src/`). Two patterns instead:

**Swallowed (log-only) — the exact routes this file hits:**

- Session create: `upsert_session` error → `tracing::error!` only,
  session returned anyway (`src/session.rs:751-753`); `record_event`
  same (`:2271-2275`).
- Prompt: `enqueue_with_id` → `insert_inbox` error logged, item
  returned (`src/session.rs:1990-1992`); HTTP handler returns the
  inbox item immediately (`src/main.rs:973-991`), and async
  `run_prompt` errors go to a bus event, not the response
  (`src/main.rs:984-988`). `push_message` → `insert_message` error
  logged, message kept in RAM (`src/session.rs:2277-2285`).

**Propagated raw — wrong message, wrong ref format:**

- Import: `ImportError::Storage(m)` → 500 `UnknownError` with
  `message = m` = rusqlite's string (`src/main.rs:1165-1169`,
  `src/storage.rs:131-133`). Probe: `"database or disk is full"`,
  not `"Storage is full"`.
- `ref` minting bug: generic `UnknownError` paths mint
  `gen_id("err")` = `err_` + 22 alphanumerics
  (`src/routes_misc.rs:28`, `src/types.rs:193-195`), which fails
  upstream `/^err_[0-9a-f]{8}$/`. The correct `error_ref()` (8 hex)
  exists (`src/types.rs:205-218`) but is only used by the
  message-decode path (`src/session.rs:1055`). Active analogue
  `defect_500_unknown_error_shape` (`official_security.rs:1026-1041`)
  only asserts the `"ref":"err_` prefix, so it passes despite this.
- No global defect layer: several sites return bare
  `StatusCode::INTERNAL_SERVER_ERROR` with empty body
  (e.g. `src/main.rs:325,537`), the exact thing upstream's middleware
  exists to replace. No request-route log redaction (`REDACTED`)
  exists in Rust either — leg 3 has no counterpart.

## 4. Probe evidence (port 14386, temp DB, existing binary, no build)

### Leg A — `ulimit -f` (the instructed proxy; replicated twice, identical)

Start Rust (DB 4096 B, WAL 276072 B, shm 32768 B after one session
create, all 200). `prlimit --fsize=65536 --pid=<pid>`, then
`POST /api/session/{id}/prompt` with 60 000-char text:

```
prompt-large → RemoteDisconnected (no HTTP response)
process exit −25 (SIGXFSZ); subsequent requests: connection refused
```

Second run with `SIGXFSZ` pre-set to `SIG_IGN` and
`restore_signals=False`: same death (a separate idle check showed
`SIGXFSZ` present in `/proc/<pid>/status` `SigIgn`, so something on
the write path restores the default — pinpointing that was out of
scope). Caveat: `RLIMIT_FSIZE`≠ENOSPC — a real full filesystem sends
no signal and SQLite returns `SQLITE_FULL` gracefully. Leg A alone
only proves the ulimit probe cannot reach the HTTP mapping layer.

### Leg B — signal-free ENOSPC (LD_PRELOAD `pwrite64`/`write` → `ENOSPC` for DB fds only, toggled by flag file; SQLite then raises a real `SQLITE_FULL`)

Session created normally first (200). Flag on:

| Request | Result |
|---|---|
| `POST /api/session/{id}/prompt` `{text:"x"×60000, resume:false}` | **200** inbox item (upstream leg 1 expects 500 "Storage is full") |
| `POST /api/session` (create) | **200** new session (log: `failed to persist session …: database or disk is full`) |
| `GET /api/session/{id}` | **200** (memory hit) |
| `POST /api/experimental/session/import` (a propagating route) | **500** `{"_tag":"UnknownError","message":"database or disk is full","ref":"err_CcBLFr2bCb4MFaqwPcBLFr"}` — status/tag right, message ≠ "Storage is full", ref = `err_`+22 alnum ≠ `^err_[0-9a-f]{8}$` |
| `GET /api/does-not-exist` | **404** `NotFoundError` (matches leg 2 tail) |

Server log during flag-on:
`failed to persist inbox item …: database or disk is full`,
`failed to persist event session.inbox.enqueued …`,
`failed to persist session …`, `failed to persist event session.created …`
— all `tracing::error!`, zero HTTP-visible effect. Flag off: prompt
200 again, process healthy throughout (terminated by probe, exit −15).

## 5. Recipe if parity is ever wanted (Rust-side, effort L)

Upstream file still cannot be the evidence vehicle (needs
`Database.Service` in-process + `Logger` fiber capture); the honest
path is Rust parity + in-crate/black-box analogues, file stays
`NOT-RUN`:

1. Central storage-failure mapping: rusqlite error → primary code
   (`& 0xff` for extended) → upstream messages (13 "Storage is full",
   8 read-only, 5/6 in-use, 10, 11/26, 14), mirroring
   `storage-failure.ts`. rusqlite exposes `ErrorCode`/`sqlite_error_code`.
2. Propagate storage-class errors from the swallow sites
   (`session.rs:751,1990,2271,2277` and siblings) to a 500
   `UnknownError` with the mapped message instead of log-only —
   behaviour decision needed: memory-first swallow appears deliberate;
   blast radius is every create/prompt/event path.
3. Fix `ref` minting everywhere to `error_ref()` (8 lowercase hex):
   `routes_misc.rs:28`, `types.rs:193-195` auto-ref.
4. Global defect equivalent: axum layer turning panics/unhandled
   errors into 500 `{UnknownError, "Server failed to handle the
   request. Check server logs for details.", ref}` with redacted
   route logging (`ticket`/`auth_token`/… → `REDACTED`), replacing
   bare empty 500s.
5. Black-box analogue test (in `official_security.rs` style): force
   ENOSPC/full via LD_PRELOAD-style preload or a fault-injection env
   honored by `Db` writes, assert leg-1 and leg-2 exact bodies on
   prompt/session routes, leg-3 via captured server log. The
   preload probe in §4 is directly reusable as that recipe.

Existing coverage already landed regardless:
`defect_500_unknown_error_shape` (fs-write defect → 500
`UnknownError`+`err_` prefix, `official_security.rs:1026`) and
`unknown_api_route_404` (`:1051`). Recommend: keep file `NOT-RUN`
in `scripts/official-full.sh:72`; revisit only if §5.1-5.4 land.

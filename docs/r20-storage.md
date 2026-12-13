# R20-11 — storage audit (`src/storage.rs`): schema/migrations, compat views, transactions, indexes, WAL/FK, blob externalization

Scope: docs only (this file). No `src/` edits, no builds (prebuilt
`target/debug/opencode-rust` used as-is). Method: full read of
`src/storage.rs` (3572 lines incl. tests), call-site greps in
`src/session.rs` / `src/main.rs` / `src/routes_misc.rs`, upstream reads in
`/tmp/opencode/upstream` (`packages/core/src/session/{sql,blob}.ts`,
`packages/server/test/{media,session-diff}.test.ts`), and one live probe
(§2): debug binary on a temp DB (`OPENCODE_RUST_DB`, `main.rs:2086-2090`),
session/messages created over HTTP, schema inspected read-only via Python
`sqlite3` (`mode=ro`), upstream-shaped compat-view seeding written from a
second connection while the server was up, then the server restarted twice
on the same DB file.

Headline: **messages survive restart** (probe-verified, §2.5), import is
the one fully transactional multi-write, and the media seeding inserts
land. Everything else ranked below is about the writes *around* that core:
pending inbox state is memory-only, most engine writes swallow DB errors,
session delete is three autocommits with an incomplete cascade, compat
views accept upstream inserts but discard `seq`/`time_updated` and reject
UPDATE/DELETE, and the durable-order indexes the code assumes do not exist.

## 1. Ranked gaps (file:line + recipe)

| # | Sev | Gap | Locus | Recipe |
|---|---|---|---|---|
| G1 | P1 | Pending inbox items never reach the DB: `Db::{insert,list,delete,mark_consumed}_inbox` have **zero production callers** (only `storage.rs:2668-2719,2787` tests). Enqueue/cancel/patch/pop are `Engine.inbox` HashMap only. Probe: synthetic items queued pre-restart → `GET …/inbox` `[]` and `inbox_items` empty post-restart, while the synthetic *messages* persisted. | `storage.rs:1140-1209` (dead API); `session.rs:1859-1873` enqueue, `:1878-1885` list, `:1902-1949` cancel/patch, `:1954-1959` pop — none touch `self.db` | Wire write-through: `enqueue_with_id` → `db.insert_inbox(item.to_wire())` (propagate/log failure); `cancel_inbox` → `db.delete_inbox`; `patch_inbox` → new `Db::set_inbox_delivery` UPDATE; `take_next_user_inbox` → `db.mark_inbox_consumed` in same lock; seed `Engine.inbox` from `db.list_inbox` in `load_or_get` (`session.rs:997`) per session. Add restart test: queue `resume:false` → restart → list non-empty (upstream media second-server case, `media.test.ts:269-278`). |
| G2 | P1 | Engine write failures are swallowed (`.ok()`) while RAM state proceeds, so memory and DB silently diverge until restart loses rows: session create, every message push (streaming updates included), fork copy loop, event recording, revert truncation (documented at `session.rs:3577`), route-layer upserts. `Db` methods themselves return proper `anyhow::Result` — the callers discard it. | `session.rs:698` create; `:2123-2128` `push_message`; `:2119-2121` `record_event`; `:1049-1052` fork (`.ok()` per message, then full copy installed in RAM `:1053-1059`); `:3579-3616` truncate; `session.rs:1741` archived flag; `routes_misc.rs:12357,12862` | Make `push_message`/`record_event` return `anyhow::Result` (or at minimum `tracing::error!` + bus error event) and thread `?` from create/fork paths; fork becomes one `Db` transaction (G3 pattern): `begin; upsert; insert…; commit`. Add fault-injection test (closed/locked DB or read-only file) asserting create/prompt surfaces 500 instead of a phantom session/message. |
| G3 | P1 | `delete_session` is **three separate autocommit statements, session row first**, and the cascade is incomplete: no `blob_refs`, no `events`, no release of now-unreferenced `blobs`. Crash between statements leaves orphan messages (invisible, still occupy the global `messages.id` PK and can block later imports with `MessageConflict`). Orphan `blob_refs` rows keep `blob_referenced(hash)=true` forever, so the media route keeps serving blobs whose only referencing session was deleted (upstream releases by owner/seq: `blob.ts:467-503`). No FKs exist to catch any of this (§5). | `storage.rs:1211-1217`; engine caller `session.rs:785-807` recursion per child (each child its own 3-statement delete). Contrast the correct in-file pattern: `import_session_at` tx `storage.rs:1106-1111`, `delete_catalog` tx `:1725-1741` | Wrap the three DELETEs (+ `DELETE FROM blob_refs WHERE session_id=?`, + `DELETE FROM events WHERE session_id=?`) in one `conn.transaction()` like `delete_catalog`; then release blobs whose refcount hit 0 (reuse the `delete_catalog` remaining-count logic `:1734-1746`, keyed by hash). Longer term add real FKs (needs table-rebuild migration, §5). Test: kill/commit-failure injection mid-delete → all-or-nothing. |
| G4 | P1 | Compat views are INSERT-only and lossy (probe §2.4): no INSTEAD OF UPDATE/DELETE triggers (`cannot modify session_message because it is a view`); `seq` and `time_updated` written by upstream-shaped inserts are **discarded** (`seq` becomes global `rowid`, `time_updated` becomes `time_created`), duplicate `(session_id,seq)` and messages for nonexistent sessions are accepted (upstream: unique index + FK cascade, `session/sql.ts:90-104`). Data-embedded `id`/`type` are silently overwritten by the columns via `json_set`. `blob` view has no `width`/`height` (upstream `blob` columns, `session/sql.ts:190-191`; upstream keep-refs meta query selects them, `blob.ts:177`). No Rust test exercises `compat_views` at all (grep: no hits in `tests/`, none in storage tests). | `storage.rs:807-818` | Add `INSTEAD OF UPDATE`/`DELETE` triggers mapping to `messages`/`blobs` by `OLD.id`/`OLD.hash`. Give `messages` real `seq INTEGER` + `time_updated INTEGER` columns (migration: `ADD COLUMN`, backfill `seq=rowid`, `time_updated=time_created`; `CREATE UNIQUE INDEX … ON messages(session_id,seq)`), triggers store `NEW.seq`/`NEW.time_updated` and `RAISE(ABORT,…)` on duplicate seq / missing session (`SELECT 1 FROM sessions WHERE id=NEW.session_id`). In the insert trigger, only fill missing JSON keys (`json_set` guarded by `json_type(NEW.data,'$.id') IS NULL`) instead of overwriting. Add storage tests seeding the exact `media.test.ts:221-248` statements. |
| G5 | P1 | Orphan-media hydrate leaks bytes: with `keep_refs=false`, `media_transform_message` inlines blob bytes whenever a `blobs` row exists — **without the referenced check** it applies on the `keep_refs` path (`:5721`) and in `media_get` (`:5838`). Probe (§2.4): compat-seeded orphan (blob stored, no ref — exactly `media.test.ts:219-266`) rendered inline `data:"YWJj"` (`abc`) in the plain message list, where upstream expects the `[media unavailable: …]` placeholder for **both** client kinds. Storage side is correct (trigger rightly creates no ref — creating one would *serve* the orphan); the defect is the read path trusting existence over reference. Tool-file path has the same shape (`:5777-5785`). | `routes_misc.rs:5728-5736` (user files), `:5777-5785` (tool files); referenced-check helper `:5633-5650` (note its docstring `:5626-5632` claims a message-scan fallback the code does not implement, and it re-implements instead of calling `Db::blob_referenced`, `storage.rs:1789-1805`) | Gate the inline branch on `media_blob_referenced(s,&hash)` too (fall through to `unavailable_file`), same for tool items; replace the helper body with `s.engine.db.blob_referenced(hash)` (one query, both keyings) and delete the stale docstring clause. Regression test = probe §2.4 recipe. |
| G6 | P2 | `INSERT OR REPLACE` everywhere destroys rowid order and first-write metadata: re-inserting a message deletes+reinserts it, so its `rowid` jumps to the end of durable order (probe: `msg_gone_media` rowid 6→11 on compat re-insert), breaking `list_messages_durable`/`message_seq`/cursor walks (`storage.rs:1247-1328`) around any updated message. Same pattern in `put_blob` (clobbers `mime`/`created`; upstream `save()` is `onConflictDoNothing`, `blob.ts:316-323` — `routes_misc.rs:5338-5341` already works around it with check-then-put, but `session.rs:2064` and import paths call `put_blob` unconditionally) and `put_catalog{,2}` (resets `created`, `:1573,1607`). In-file counter-example exists: automations/pty use `ON CONFLICT DO UPDATE` precisely to keep rowid (`:1860-1861,1930-1931`). | `storage.rs:694` (messages), `:1527` (blobs), `:1571,1605` (catalog); tests enshrine replace for blobs `:2989-2992` | Messages: `INSERT … ON CONFLICT(id) DO UPDATE SET session_id=excluded.session_id, data_json=excluded.data_json, time_created=excluded.time_created` (rowid preserved; the G4 `seq` column likewise preserved unless explicitly updated). Blobs: `ON CONFLICT(hash) DO NOTHING` + fix the `:2989` assert. Catalog: `ON CONFLICT(id) DO UPDATE SET hash/mime/size/…` preserving `created`. |
| G7 | P2 | Blob externalization is multi-write and non-atomic, and flag-gating is inconsistent: `put_blob` → `add_ref` (error ignored, `_ =`) → caller stores the message as a separate call. Blob+ref without message = orphan that the media route will serve (it is “referenced”); message without ref = media 404 for a stored blob. Import externalizes **before** `import_session_at` validates/conflict-checks, so a rejected (409/400) import still leaves blobs+refs behind. Prompt paths externalize **unconditionally** (`main.rs:970`, `session.rs:2338`) while import is flag-gated (`main.rs:995`) and upstream gates every path (`blob.ts:326-335,341-352`); cancelled inbox items and reverted/deleted messages never release refs (upstream `blob.ts:463-503`). | `session.rs:2064-2082,2338`; `main.rs:970-971,994-1023,1081-1113`; `routes_misc.rs:4898-4910,5341-5374` (blob-then-catalog, same split) | Add `Db::put_blob_with_ref(hash,data,mime,session,message)` (one tx; `INSERT … DO NOTHING` per G6) and call `add_ref` inside the message-write transaction (new `Db::insert_message_with_refs` or extend `message_insert_on` callers). Move import externalization inside/after `import_session_at` validation (or delete blobs+refs on rejection). Gate prompt externalization on `config::experimental_media_blob(dir)` for parity with import, or document the deviation; release refs on inbox cancel / revert truncate / session delete (G3). |
| G8 | P2 | Index coverage gaps (probe `EXPLAIN QUERY PLAN`, §2.3): `events` by session = full `SCAN events` (no index; `list_events_for_session`, `storage.rs:1421-1443`); `blob_catalog` by `hash` = `SCAN` (hits `delete_catalog` count `:1734`, `blob_referenced`/`refs_for_hash` subqueries `:1799,1822` — the r8 design already specified this index, `docs/r8-media-notes.md:108-109`, never added); `ORDER BY rowid` durable listings use `idx_messages_session` then `USE TEMP B-TREE FOR ORDER BY` — so `list_messages_durable_page` is **O(transcript), not O(page)** as its docstring claims (`:1278-1290`), because SQLite cannot index `rowid` directly (verified: `CREATE INDEX … (session_id,rowid)` → `no such column: rowid`); `list_messages` needs a temp B-tree for the `id` tiebreak term. Only two indexes exist in the whole DB. | `storage.rs:846,849` (the only `CREATE INDEX`es); queries `:927,1227,1249,1306,1320,1365,1425,1734-1740,1798-1801,1821-1822` | `CREATE INDEX idx_events_session ON events(session_id,seq); CREATE INDEX idx_blob_catalog_hash ON blob_catalog(hash); CREATE INDEX idx_messages_session_time_id ON messages(session_id,time_created,id)` (verified covering, no temp B-tree). For durable order: add the G4 `seq` column and `CREATE INDEX idx_messages_session_seq ON messages(session_id,seq)`, point durable queries at `seq`, and correct the `:1279` docstring. Add both `open()` and `in_memory()` (or unify schema, G9). |
| G9 | P2 | Migrations are idempotent by accident, not by version: every `ALTER TABLE` and the whole `compat_views` batch swallow errors with `let _ =` (duplicate-column is the only expected failure, but disk/lock/type errors vanish too); `CREATE VIEW/TRIGGER IF NOT EXISTS` means a *changed* view/trigger definition never reaches existing DBs; `user_version` is stamped `1` when `0` (`:883-886`) but **never branched on** — a DB from a newer binary (`user_version=2`, test at `:2300-2301` enshrines preservation) is opened with v1 DDL blindly. `in_memory()` hand-duplicates the entire schema string (`:894-904` vs `:840-861`), a drift hazard (currently in sync, incl. both calling `migrate_blob_catalog`+`compat_views`). | `storage.rs:808,822,864-874,877-886,890-917` | Extract one `fn schema(conn)` used by both opens; replace blind `let _=` ALTERs with `table_info` checks and propagate non-duplicate errors; `DROP TRIGGER/VIEW IF EXISTS` + recreate in `compat_views` (cheap, runs at open) or gate recreation on `user_version`; branch: `match user_version { 0|1 => migrate, n => bail!("db schema v{n} newer than supported v1") }` until a real v2 exists. Test: pre-create stale `blob` view definition → reopen → new definition live. |
| G10 | P3 | WAL/busy/synchronous are set but not verified or explicit: `busy_timeout=5000` (`:838,893`) is per-connection (protects Rust's single `Mutex<Connection>` against external writers; other processes get their own/default timeout); `journal_mode=WAL` result is discarded by `execute_batch` — on filesystems without WAL support it silently stays `delete`; `synchronous` is never set (probe: `2`/FULL by SQLite default — correct today, implicit). `-wal`/`-shm` files linger after SIGTERM (probe §2.5) and recent commits live only there until checkpoint — copying just the `.db` file loses them. | `storage.rs:837-839,892-893`; `Db.conn: Mutex<Connection>` `:827-829` | Set `PRAGMA synchronous=FULL` explicitly next to WAL; after the batch, `query_row("PRAGMA journal_mode")` and warn/assert `wal` for file DBs; document in ops notes: checkpoint (`PRAGMA wal_checkpoint(TRUNCATE)`) or copy `-wal`/`-shm` together. No `wal_autocheckpoint` tuning needed at current scale (default 1000 pages). |
| G11 | P3 | Archived state is split-brain across two columns written by two calls: `sessions.archived` (list filter, `:927`) and `sessions.time_archived` (wire `time.archived`, `:40,62-64`). `Db::set_archived` writes only the column (`:1115-1122`); the HTTP patch path writes both via `update_info` upsert (`time_archived` from `/time/archived`, `:684`) **then** `set_archived` (`session.rs:1729-1742`) — crash between them makes DB-list and engine-list (which keys on `time.archived`, `session.rs:768`) disagree. The upsert conflict clause (`:668`) also never updates `project_id/directory/cost/time_created/archived`, so e.g. session move (`session.rs:1808-1811` sets `info.directory`) leaves the stored `directory` column stale — masked by RAM, visible after restart via `load_or_get`. | `storage.rs:7,40,62-64,666-668,843,1115-1122`; `session.rs:1652-1664,1723-1742,1808-1811` | Single source of truth: derive list filter from `time_archived IS NOT NULL` (drop the `archived` column in a rebuild migration, or keep it as a maintained mirror set in the *same* UPDATE: `set_archived` stamps/clears both columns atomically). Add `project_id,directory,cost` to the conflict-update set (keep `time_created` immutable by design, say so in a comment). |
| G12 | P3 | Nullable-everything schema lets compat/external writers create rows the Rust readers then misread: `blobs.hash` is a TEXT PK, which SQLite still allows to be NULL (probe: NULL-hash blob row accepted, unreachable); NULL `data` accepted (`get_blob` conflates it with a stored empty blob via `unwrap_or_default`, `:1540-1541`); omitted `time_created` → NULL ordering surprises in `ORDER BY time_created`. `messages.data_json/session_id NOT NULL` is the honourable exception (NULL-data compat insert correctly rejected — but with a raw `NOT NULL constraint failed: messages.data_json` leaking through the trigger). | `storage.rs:844-857` DDL; `:1535-1546` | Via the G9 versioned migration: rebuild `blobs`/`messages` with `hash TEXT PRIMARY KEY NOT NULL`, `data BLOB NOT NULL`, `mime TEXT NOT NULL`, `time_created INTEGER NOT NULL DEFAULT 0` (SQLite table-rebuild recipe); interim cheap guard: `RAISE(ABORT)` checks in the compat triggers for `NEW.hash IS NULL OR NEW.data IS NULL`. Decide and document whether `get_blob` NULL→empty is ever intended (it should be `None`/error). |

## 2. Live probe evidence

Binary: existing `target/debug/opencode-rust` (no build performed).
Env: `OPENCODE_RUST_DB=/tmp/opencode/r20-storage-00_potoi/test.db`,
`OPENCODE_RUST_DIRECTORY=<tmp>/dir`, `127.0.0.1:44117`. All SQL inspection
via `sqlite3.connect("file:…?mode=ro", uri=True)`; the only writes from
Python were the deliberate compat-view seeding (§2.4), mirroring
`media.test.ts:221-248`.

### 2.1 HTTP creation (run 1)

- `POST /api/session {"title":"r20 probe"}` → 200, `ses_NdJ5qsFZw8iAfV0khdJ5qs`.
- `POST …/synthetic` ×2 (`hello r20 world`, `second r20 note`, `resume:false`)
  → 200 each; messages visible in `GET …/message`.
- `POST /api/experimental/session/import` with `ses_r20import1` + user
  `msg_r20imp1` + settled assistant `msg_r20imp2` → 200; both messages
  listed over HTTP.
- `GET …/diff` on the synthetic session → `{"data":[]}`;
  on the imported session: `?from=msg_r20imp1&context=3` → 200 `[]`;
  `?from=msg_r20imp2` (assistant) → 400 `InvalidRequestError{field:"from"}`;
  `?from=msg_unknown999` → 404 `MessageNotFoundError`. This matches the
  `session-diff.test.ts:86-98` asserts — note that test uses **no raw SQL**
  (fake `SessionExecution`, `:24-69`; DB is `:memory:`), so compat views are
  irrelevant to it; what matters is that `session_turn_diff`
  (`session.rs:1516-1532`) resolves `from` against durable messages, which
  the probe confirms for HTTP-imported rows.

### 2.2 Schema as created (read-only)

- Tables: `sessions, messages, inbox_items, events, blobs, blob_catalog,
  blob_refs, automations, pty_state`; views `blob`, `session_message`;
  triggers `blob_insert_compat`, `session_message_insert_compat`.
- **Only two indexes**: `idx_messages_session(session_id,time_created)`,
  `idx_inbox_session(session_id,time_created)` — confirms G8 at the DDL level.
- `PRAGMA journal_mode` → `wal`; `user_version` → `1`; `synchronous` → `2`
  (FULL, SQLite default — never set by the code, G10);
  `foreign_keys` → `0`; `PRAGMA foreign_key_list(messages)` → empty (G3).
  (Fresh-connection `busy_timeout` read back `5000` — that is Python
  `sqlite3`'s own default timeout, **not** evidence about the server
  connection; the server's is code-read at `storage.rs:838`.)
- `messages` rows after §2.1: rowids 1–2 synthetic (probe session), 3–4
  imported (`time_created` 2000/3000 from payload, not wall clock);
  `inbox_items` **empty** despite two synthetic enqueues (G1);
  `events` count 5.
- Files beside the DB while running: `test.db-wal`, `test.db-shm`,
  `test.db.space.json` (space-store sidecar, not storage.rs).

### 2.3 Query plans (`EXPLAIN QUERY PLAN`, read-only)

| Query (storage locus) | Plan | Verdict |
|---|---|---|
| `list_messages` `:1227` `WHERE session_id=? ORDER BY time_created,id` | `SEARCH … USING INDEX idx_messages_session` + `USE TEMP B-TREE FOR LAST TERM OF ORDER BY` | tiebreak term unsorted → per-session sort of ties (minor) |
| `list_messages_durable` `:1249` `ORDER BY rowid` | `SEARCH idx_messages_session` + `USE TEMP B-TREE FOR ORDER BY` | sorts the whole session (G8) |
| `list_messages_durable_page` fwd `:1315-1321` | `SEARCH idx_messages_session` + `USE TEMP B-TREE FOR ORDER BY` | **LIMIT does not save the sort** — O(session), contradicting docstring `:1278-1290` |
| `list_messages_page` `:1361-1366` DESC | `SEARCH idx_messages_session` + `USE TEMP B-TREE FOR LAST TERM` | same tiebreak issue |
| `list_events_for_session` `:1423-1426` | `SCAN events` | unbounded table, linear per call (G8) |
| `list_sessions` `:927` | `SCAN sessions` + temp B-tree | sessions are few; acceptable today |
| `blob_catalog WHERE hash=?` (subquery in `:1734,1799,1822`) | `SCAN blob_catalog` | G8 fix is one index |
| `blob_refs … OR blob_id IN (SELECT … hash=?)` `:1798-1801` | `MULTI-INDEX OR` over PK + `LIST SUBQUERY … SCAN blob_catalog` | refcount itself is indexed; the catalog scan is the cost |

### 2.4 Compat-view seeding (upstream `media.test.ts:221-248`, verbatim shapes)

While the server was up, a second Python connection executed:

```sql
INSERT INTO blob (hash, mime, bytes, data, time_created)
  VALUES ('ddd…64', 'image/png', 3, X'616263', 1);
INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
  VALUES ('msg_orphan_media', ?, 'user', 1001, 1001, 1001, '{"text":"orphan","files":[{"uri":"media:ddd…","mime":"image/png","name":"gone.png","source":{"type":"inline"}}],"time":{"created":1001}}');
INSERT INTO session_message (…)
  VALUES ('msg_gone_media', ?, 'user', 1000, 1000, 1000, '{…media:eee…(absent)…}');
```

Results — the insert half of the compat contract **works**:

- Seeds landed in `messages` (rowids 5, 6) with `id`/`type` injected into
  `data_json` by the trigger (`json_set`, `storage.rs:815`) — upstream seed
  payloads omit both, so this is load-bearing and correct for this path.
- `GET …/message` then served `msg_gone_media` with the exact
  `[media unavailable: gone.png (image/png)]` placeholder, and
  `GET /api/experimental/media/<ddd…>` → 404 `FileNotFoundError`
  (stored-but-unreferenced, correct referenced-only behaviour).
- **But** the orphan message rendered its file **inline** (`data:"YWJj"`)
  in the plain list instead of the placeholder (G5) — upstream asserts
  placeholder for both clients (`media.test.ts:259-266`); the media route
  assert (`:263`) passes, the message asserts would not.
- `seq` was discarded as designed-but-lossy: view shows orphan `seq=5`,
  gone `seq=6` (rowids) although inserted with `seq=1001/1000` in that
  order. HTTP listing still ordered by `time_created`, so the visible
  order happened to match upstream; durable order is insertion order,
  not upstream `seq` order (G4).

Correctness probes (run 2, same DB/server, parameterised):

| Probe | Outcome | Assessment |
|---|---|---|
| `UPDATE/DELETE session_message …`, `UPDATE/DELETE blob …` | `OperationalError: cannot modify … because it is a view` | G4 — no INSTEAD OF UPDATE/DELETE triggers |
| `INSERT INTO blob … bytes=999` (data 3 B) | accepted; view `bytes` reads back `3` | benign: derived `length(data)` beats the claim; upstream stores the claim separately, but Rust never reads a stored claim |
| `INSERT INTO blob` omitting `bytes`, omitting `time_created`, `data=NULL`, `hash=NULL` | all accepted (NULL time/hash rows visible in view) | G12 — upstream columns are NOT NULL (`session/sql.ts:187-195`) |
| `session_message` with `data.id=msg_OTHER, data.type=assistant` vs columns `msg_conflict/user` | stored with **column** values overwriting JSON | G4 — `json_set` unconditional (`:815`) |
| `session_message` for session `ses_nope_r20` (nonexistent) | accepted, rowid 8; HTTP for that session 404s | G4/G3 — no FK; orphan occupies `msg_nosess` PK |
| omit `seq`/`time_updated`; duplicate `seq=7000` in one session | accepted | G4 — upstream unique `(session_id,seq)` (`sql.ts:100`) would reject |
| `data=NULL` | `IntegrityError: NOT NULL constraint failed: messages.data_json` | correct rejection, raw error leaks through trigger |
| `data='not-json{'` | `OperationalError: malformed JSON` (from `json_set`) | correct rejection |
| re-insert `msg_gone_media` (v2 text) via view | accepted; rowid **6 → 11** (moves to durable end) | G6 — `INSERT OR REPLACE` in trigger `:815` |
| `diff?from=msg_conflict` / `msg_dupseq` (compat-seeded users) | 200 `{"data":[]}` | session-diff path works on compat rows |
| external `BEGIN IMMEDIATE` while server idle | acquired immediately | WAL writer behaviour normal; Rust `busy_timeout=5000` would only engage under contention |

Absent compat surface (not probed, code-read): upstream `blob_ref`
(singular; `sql.ts:198-215`) has no Rust view — Rust's table is `blob_refs`
with different columns `(blob_id,session_id,message_id)` vs upstream
`(session_id,message_id,hash,seq)`; `session_part` (`sql.ts:107-128`, seeded
by core tests e.g. `session-search-index.test.ts:395`) has no Rust table or
view at all. Neither is exercised by the B-class `media`/`session-diff`
tests, but any external tooling speaking upstream schema hits
`no such table` there.

### 2.5 Restart survival

Server terminated (SIGTERM), relaunched on the identical
`OPENCODE_RUST_DB` — twice. After each restart:

- `GET /api/session` lists both sessions; `GET …/message` returns all
  synthetic + imported + compat-seeded messages (HTTP 200), and the
  read-only table dump shows identical rowids/`time_created`. **Messages
  survive restart — the core durability claim holds**, including
  compat-seeded rows and the WAL-only tail (the `-wal` file present at
  shutdown was replayed cleanly; no checkpoint-on-exit exists, G10).
- `user_version` still `1`, `journal_mode` still `wal` — reopen is
  idempotent in practice (also covered by unit tests:
  `storage.rs:2276-2306,2765-2797,3263-3352,3421-3571`).
- `GET …/inbox` post-restart → `{"data":[]}` (G1, probe-verified loss).
- Adjacent (engine, not storage): `POST …/prompt` post-restart → 404
  `SessionNotFoundError` for a DB-resident session, because the handler
  gates on memory-only `Engine::get` (`session.rs:734-736`, `main.rs:903`)
  while `exists`/`find_info` (`session.rs:740-742`) and
  `load_or_get` (`:997-1017`) know how to see DB-only sessions. Messages
  list fine; prompting a restarted session needs a `load_or_get` first
  (any synthetic/shell call would populate it). Flagged here only because
  it limits what “survives restart” means operationally.

## 3. Schema & migration notes (beyond G9/G12)

- **Idempotency today**: fresh-create + reopen works (probe §2.5, unit
  tests above). The mechanism is `CREATE … IF NOT EXISTS` for 9 tables +
  error-swallowing `ALTER … ADD COLUMN` (`:864-874` sessions,
  `:820-824` blob_catalog). It survives *missing* objects well and
  *changed* objects not at all: a pre-existing table with a wrong-typed
  column of the same name is kept forever; a stale view/trigger definition
  is kept forever (G9).
- **Collision hazard**: if the target file is an *upstream* DB (real tables
  named `session_message`/`blob` already exist), `CREATE VIEW IF NOT EXISTS`
  silently no-ops, the batch error is swallowed (`:808 let _=`), and
  upstream-shaped inserts land in the upstream tables while Rust reads its
  own empty `messages` — seeding becomes invisible with no error anywhere.
  The B-run shim creates the file with Rust first, so this is a
  footgun for hand-pointed DBs rather than the test path; the G9
  “propagate + recreate” recipe closes it (detect view-vs-table name
  collision via `sqlite_master.type` and bail loudly).
- `execute_batch` schema creation (`:837-862`) is not wrapped in a
  transaction; a crash mid-batch leaves a partial schema that the next
  `open` completes via the same IF-NOT-EXISTS path — self-healing, fine.
- `sessions` carries both `archived` and `time_archived` (G11); `blobs`
  lacks upstream `bytes`/`width`/`height` (bytes derived — fine;
  width/height absent — G4); `blob_catalog` lacks upstream
  `size{width,height}`/`duration_ms` (already noted in
  `blob_catalog_wire_from_row` doc, `:750-759`).

## 4. Transaction-boundary inventory

Only **two** multi-statement transactions exist in `storage.rs`; every
other method is a single autocommit statement (atomic per statement) or a
lock-held statement sequence (in-process atomic vs threads on the one
`Mutex<Connection>`, `:828`, but **not** crash-atomic and not atomic vs
external connections):

| Flow | Writes | Atomic? | Crash/partial outcome |
|---|---|---|---|
| `import_session_at` `:1106-1111` (checks under same lock `:1066-1104`) | session + all messages | **Yes — tx** | rejected/failed import creates nothing (test `:2429-2444`). Caveat: blob externalization happens *before* this tx, in the handler (G7) |
| `delete_catalog` `:1725-1741` | refs delete + row delete + recount | **Yes — tx** | caller then `delete_blob` separately (`routes_misc.rs:5511,5522`): crash between = orphan `blobs` row (leak only, hash-addressed garbage) |
| `delete_session` `:1211-1217` | 3 DELETEs | **No** | G3 |
| `patch_catalog_full` `:1699-1713` | name UPDATE, metadata UPDATE, updated UPDATE | No (one lock) | fields and `time.updated` can diverge (cosmetic) |
| `export_session_sanitized` `:961-972` | get_session + list_messages (2 lock acquisitions) | Snapshot skew possible | concurrent insert between → info/messages from different instants (export-only) |
| blob create `routes_misc.rs:5341-5374`; video output `:4898-4910` | `put_blob` → `put_catalog2` → RAM push | No | orphan bytes row on catalog failure (503 returned, bytes retained — reusable, low harm) |
| prompt externalize `session.rs:2064,2082` + `push_message` `:2124` | blob, ref, message (3 calls, errors partly ignored) | No | G7 both directions |
| fork `session.rs:1049-1052` | upsert (`?`) + per-message insert (`.ok()`) | No | G2 — partial fork persisted, RAM has full copy |
| session create `session.rs:698` | upsert (`.ok()`) | n/a single | phantom session in RAM on DB failure (G2) |
| revert truncate `session.rs:3588-3615` | rowid-range DELETE (`.ok()`, fallback per-id loop) | No | DB retains “reverted” messages if delete fails; RAM truncated — divergence until restart (then they reappear) |

External-writer note: the in-process `Mutex` does not serialize against a
second server process or the upstream test's raw `bun:sqlite` connection.
`busy_timeout=5000` + WAL make that *safe* (brief `SQLITE_BUSY` waits,
no corruption), but check-then-write sequences (import conflict checks
`:1067-1104`) can race an external writer between check and tx commit —
the tx's PK conflicts still protect integrity, just with a plainer error.

## 5. WAL / busy-timeout / foreign keys (summary of probe §2.2)

- **Journal**: `PRAGMA journal_mode=WAL` on the file DB (`:839`), verified
  `wal` from a fresh read-only connection (the mode is persistent in the
  DB header). `in_memory()` correctly omits it (`:893` sets only busy
  timeout; memory DBs journal to RAM anyway).
- **Busy timeout**: `5000` ms set on Rust's own connection only (`:838`,
  `:893`). There is exactly one connection, behind a `Mutex`
  (`:827-829`), so intra-process contention cannot occur; the pragma
  purely covers external writers (B-run raw-SQLite seeding, a second
  server). Probe: external `BEGIN IMMEDIATE` while idle acquired instantly.
- **Synchronous**: unset → SQLite default FULL (probe `2`). With WAL that
  means each commit fsyncs the WAL — durable, and the probe's SIGTERM
  restart confirms uncheckpointed commits replay. Make it explicit (G10).
- **Foreign keys**: **none, anywhere** — no `REFERENCES`, no
  `PRAGMA foreign_keys=ON` (probe `foreign_keys=0`,
  `foreign_key_list(messages)` empty). Upstream declares cascades on
  `session_message.session_id → session`, `blob_ref.{session_id,hash}`,
  `session_part.{message_id,session_id}` (`session/sql.ts:90-93,110-117,
  201-208`). Rust substitutes manual deletes, incompletely (G3). Adding
  real FKs later requires a table-rebuild migration (SQLite cannot
  `ALTER TABLE ADD FOREIGN KEY`) — worth doing under the G9 versioned
  migration, together with G12's NOT NULL rebuilds, in one v2 step.

## 6. Blob externalization threshold

- **There is no size threshold — in either codebase.** Upstream `take()`
  externalizes every inline file passed to it (`blob.ts:291-294`), gated
  only by the `media_blob` flag (`:329,346,356`). Rust mirrors the
  no-threshold half exactly: `externalize_attachments` (`session.rs:2011`)
  stores any decodable attachment, 3-byte `abc` included (probe blob
  `ddd…` was stored by the compat path; the prompt path stores via
  `put_blob` at `:2064` with no length check). At the storage layer
  `put_blob` (`storage.rs:1524`) is likewise uncapped — the only size cap
  in-tree is the video-job caller's 512 MiB (`routes_misc.rs:4894-4896`).
- **The flag gate diverges**: import is gated (`main.rs:995`, returns
  early flag-off), prompt enqueue (`main.rs:970`) and prompt execution
  (`session.rs:2338`) are **not** — blobs+refs are written and the stored
  user message carries `media:` refs even with `experimental.media_blob`
  off. Read-side hydration masks this on the wire (`keep_refs=false`
  inlines from the blob, `routes_misc.rs:5728`), so the observable
  storage-level consequences are: (a) flag-off data is stored *only* as
  blob+ref, so deleting the blob later turns previously-inline content
  into `[media unavailable]` placeholders instead of surviving inline;
  (b) refs are recorded for attachments of queued/cancelled items that
  never become messages (G7). Upstream flag-off stores inline bytes in
  the message/inbox row itself.
- Ref recording itself (`add_ref`, `storage.rs:1751-1758`) happens for
  every externalized file, keyed by bare hash (media keying), while
  catalog flows key by `blob_…` id — `blob_referenced`/`refs_for_hash`
  (`:1789-1839`) bridge both keyings correctly (unit test `:3213-3260`),
  but no release path ever removes media-keyed refs (G3/G7).

## 7. What already works (do not re-open)

- Restart durability of sessions/messages/blobs/catalog/automations/pty
  state (probe §2.5; unit roundtrips `storage.rs:2276-3571`).
- Import atomicity + conflict semantics (`:1006-1113`, tests
  `:2333-2576`) — the model the G2/G3 fixes should copy.
- `delete_catalog` refcount transaction (`:1723-1747`) — correct shape;
  only its caller's trailing `delete_blob` is outside the tx.
- Media seeding inserts + referenced-only media route + gone-media
  placeholder (probe §2.4) — the compat *insert* contract for
  `media.test.ts` works today; G4/G5 are the UPDATE/DELETE/`seq`/
  orphan-hydrate edges around it.
- Session-diff validation over durable messages (probe §2.1/§2.4);
  that upstream test needs no SQL compat at all.
- WAL + `busy_timeout=5000` on the single connection; `user_version`
  never downgraded (`:883-886`, test `:2292-2302`).

## 8. Verification performed for this audit

- Read: `src/storage.rs` in full; `src/session.rs` (create/get/exists/
  load_or_get/fork/patch/move/enqueue/cancel/patch/prompt/externalize/
  push_message/truncate), `src/main.rs` (prompt/import/diff handlers, DB
  open), `src/routes_misc.rs` (blob create/delete, media transform/get);
  upstream `session/sql.ts`, `session/blob.ts`, `media.test.ts`,
  `session-diff.test.ts`.
- Ran: two Python probe scripts against the prebuilt debug binary on
  `/tmp/opencode/r20-storage-00_potoi/test.db` (HTTP create + synthetic +
  import; read-only `sqlite_master`/pragma/`EXPLAIN QUERY PLAN` dumps;
  verbatim upstream compat inserts + negative probes; SIGTERM + relaunch
  ×2 with message survival checks). One SQLite capability check
  (`rowid` cannot be indexed — shapes the G8 recipe).
- No `cargo build/test` run (per brief: memory/no-builds; binary prebuilt).
  No source files modified by this audit; the working tree's other changes
  are parallel rounds' work. This file is the sole deliverable:
  `docs/r20-storage.md` (new).

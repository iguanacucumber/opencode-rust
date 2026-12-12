# Code Review — Round 3 Areas (Round 4 Pass)

Audit-style review (`rust-code-review` skill: standards + spec,
severity-ordered) of the round-3 work, with the `rust-performance`
lens on hot paths. Findings only — no code changed by this pass.

## Scope & snapshot

- **Subject:** `src/routes_misc.rs` (whole file — the round-3 commit
  `313ab3b` added ~4,553 lines; the file is the feature), the new
  pagination code in `src/session.rs`
  (`list_messages_page_ordered`, cursor codec, `durable_messages`),
  and the import path in `src/storage.rs`
  (`import_session_at` + validation). Production code only;
  `#[cfg(test)]` modules excluded from panic/lock counts.
- **Kind:** application binary (`[[bin]]` in `Cargo.toml`), edition
  2024, `rust-version = "1.85"`. Application bar: concrete types and
  a catch-all internal error shape are acceptable here.
- **Lint config:** `clippy::all` + `pedantic` = warn,
  `unsafe_code = "forbid"`. No finding below contradicts a configured
  lint level.
- **Snapshot warning:** parallel round-4 edits landed in all three
  files *during* this audit (16:49–16:54 UTC; file sizes moved
  routes_misc 5200→5291, storage 1187→1627, session 1289→1647
  lines). Every `file:line` below was re-verified against the tree
  at 16:54 UTC, but the tree was still dirty — if a line has drifted
  again, re-grep by the symbol names given.
- **Machine checks:** `cargo fmt --check`, `cargo clippy`, and
  `cargo test` were **not run** — this pass ran under a
  no-cargo-builds constraint (the main session does the release
  build later). Treat lint/test status as unknown from this review,
  not clean. Method was static: inventory greps for
  `unwrap`/`expect`/`lock()`/`Command`/`thread::spawn`/`std::fs`
  per file, plus targeted reads of every hit cluster.

**Verdict:** no `unsafe`, no unguarded panic-on-input found, no
mutex guard held across `.await`. Two blocking items: shell/command
execution has no timeout and buffers output without bound, and
session import is not transactional despite its documented
contract. The recurring theme past those is unbounded growth —
memory bounds are currently set by clients and filesystem contents,
not by the code (in-memory stores, whole-file reads, whole-transcript
pagination loads).

## Blocking

- `src/routes_misc.rs:2337,2466,4614` — **blocking:**
  all three `Command::output()` sites (`bun -e` code actions,
  automation `shell` actions, `/shell` runs) wait with **no
  timeout** and buffer **all** stdout+stderr in memory before any
  cap is applied (the 32 KiB truncation at `:2487` / `:2510` happens
  *after* full capture; shell runs store the full text at `:4635`).
  A `sleep infinity` or `yes` command parks the worker/thread
  forever and grows RAM without bound. Worse, `execute_automation`
  runs synchronously inside async handlers (`automation_run`
  `:3070`; `tick_automations` `:2541`, called from list/get/patch
  paths at `:2910,:2965,:2995`), so a wedged command blocks tokio
  worker threads, not just a thread-pool slot. `shell_delete`
  (`:4664`) only removes the store entry — the spawned child keeps
  running. Fix: run under `spawn_blocking` or `tokio::process` with
  a timeout + kill, stream output through a capped reader, and keep
  the child handle so delete actually terminates the process.

- `src/storage.rs:944-946` — **blocking:** `import_session_at`
  (starts `:845`) writes the session then each message with `?`
  early-return and **no transaction** (no `BEGIN`/transaction API
  anywhere in the file; the connection is in autocommit mode). The
  doc contract at `:840-844` promises writes "under one lock" and
  "A rejected import creates nothing" — true for *validation*
  rejections (all checks precede writes), false for *write*
  failures: a disk-full or I/O error mid-loop leaves the session
  row plus a prefix of its messages committed, and a retry then
  fails with 409 Conflict (`:911`) instead of succeeding. The
  lock prevents interleaving with other threads; it does not make
  the write atomic. Fix: wrap checks + writes in
  `conn.transaction()` and commit once at the end.

## Should-fix

- `src/routes_misc.rs:79-97,3806` (statics) with pushes at
  `:2905` (automations), `:4122` (video jobs), `:4302` (blobs),
  `:4610` (shell runs) — **should-fix:** every in-memory store is
  an unbounded `Mutex<Vec<…>>` with no count/byte cap, TTL, or
  eviction; entries leave only via explicit DELETE. Blobs are the
  worst case: raw client bytes are retained in RAM forever
  (`BlobEntry.bytes`). Per-request size is *not* the problem —
  empirically axum's default ~2 MiB body limit applies (1 MiB blob
  POST → 200, 3 MiB → 413 against `POST /api/experimental/blob`) —
  but the *count* is unbounded, so total retained bytes are too.
  Video jobs (`:4122`) additionally never transition out of
  `"running"` and are never removed. This is the direct threat to
  the low-memory goal: cold idle is ~88 MiB (see `docs/PERF.md`),
  after-load idle is whatever clients chose to store. Fix:
  per-store caps (count and/or bytes) with rejection or LRU/TTL
  eviction; persist blob bytes to the DB/disk instead of RAM.

- `src/routes_misc.rs:832,922` — **should-fix:** `fs_read`
  allocates `vec![0u8; len]` (`read_slice`, `:832`) for the whole
  requested span, and for a plain GET that span is the entire file
  (`(0, size)`, `:922`), then copies it into an owned `Body`. A
  multi-GB file under the served directory means a multi-GB
  allocation (allocation failure aborts the process). Fix: stream
  the file (serve `File` in chunks / range-sliced reader), or at
  minimum cap non-range reads.

- `src/session.rs:400,480,500` — **should-fix (perf):**
  `list_messages_page_ordered` loads the session's **entire durable
  transcript on every page**: `durable_messages` (`:480`) clones
  DB rows plus in-memory messages, and `db_messages_in_seq_order`
  (`:500`) `SELECT`s every `data_json` `ORDER BY rowid` and
  JSON-parses each one before filter/limit is applied. The HTTP
  layer caps `limit` at 1..=200 (`src/main.rs:536`), which
  bounds the *page*, not the scan. Walking a long transcript is
  O(pages × transcript bytes). Fix: push the seq cursor into SQL
  (`WHERE rowid >/</< ? ORDER BY rowid LIMIT n+1`, type filter in
  SQL) so a page costs O(page), not O(transcript).

- `src/storage.rs:905,924` — **should-fix (perf):** import holds
  the global DB lock for the whole operation (`:905` →
  `:944-946`) and, inside it, runs one `SELECT … WHERE id = ?1`
  per settled message (`:924`) from a `HashSet` built at
  `:913`. Large imports block every other DB user for
  O(messages) round-trips. Fix: single `… WHERE id IN (…)` query
  (or a temp table) for the ownership check.

- Lock-poisoning inconsistency — **should-fix (low):**
  `routes_misc.rs` recovers from poison everywhere
  (`unwrap_or_else(|e| e.into_inner())` at `:100,:106,:1928,:1962,
  :3535,:3809` — the `lock_store!` macro makes this the
  default), and `storage.rs` import itself maps poison to a 500
  (`:905`). But the other 13 production `Db` methods in
  `storage.rs` (`:759,:765,:773,:783,:952,:961,:968,:974,:986,
  :997,:1012,:1054,:1065`) and 19 production sites in `session.rs`
  (`:260,:285,:289,:296,:315,:348,:355,:360,:361,:369,:489,:502,
  :518,:529,:573,:599,:789,:864,:895`) use `.lock().unwrap()`, so
  one panic while holding the sessions/DB lock permanently wedges
  those endpoints in dev builds. Release uses `panic = "abort"`,
  which makes poisoning moot there (first panic kills the process
  anyway — itself a trade-off worth noting), but align the dev
  behavior on the `into_inner()` pattern for consistency.

- `src/routes_misc.rs:590,629` — **should-fix:**
  `walk_files` recursion has no depth cap and follows symlinked
  directories (`path.is_dir()` follows links; recursion at
  `:629`). A symlink cycle inside the served tree recurses until
  path-length limits stop `read_dir`, re-reading the same
  directories at every level on the way down. Fix: depth cap
  (e.g. 64) and use `DirEntry::file_type()` (does not follow
  symlinks) for descent.

- `src/routes_misc.rs:3326-3340` — **should-fix:** `heap_authorized`
  falls back to the hardcoded password `"secret"` when no password
  env var is set (`:3340`), explicitly as a test-shim default (see
  comment at `:3337-3339`). With that known credential, the heap
  endpoint accepts an arbitrary absolute `directory` and creates
  files there. Exposure today is limited by the loopback default
  bind (`src/main.rs:636`, no auth layer anywhere in `main.rs` —
  the server assumes a trusted local client, upstream-parity
  style), but a LAN bind via `OPENCODE_RUST_HOST` turns this into
  known-credential file creation. Fix: fail closed when no
  password is configured outside an explicit test-shim flag.
  (Also `:3353`: `basic_auth_matches` uses `==` — non-constant-time;
  negligible on loopback, noted for completeness.)

## Notes

- **Guarded panic sites — the complete inventory, all safe today,
  all brittle:** `routes_misc.rs:928` `range.unwrap()` (guarded by
  the `is_some()` branch directly above — `if let Some` would say
  so); `routes_misc.rs:2859` `unreachable!()` in
  `automation_create` (action type was pre-validated with
  `matches!` earlier in the same handler — a future action type
  added to the validator but not the match arms panics the handler,
  and under release `panic = "abort"` that is the whole server);
  `session.rs:183` `.expect(...)` in `create_session` (sound only
  while `create_session_with` cannot fail without a parent).
  Prefer returning the existing error shapes at these three spots
  so refactors cannot convert them into server crashes. This is
  also the full extent of the panic surface: routes_misc production
  code has exactly 1 `unwrap` and 1 `unreachable!`, storage added
  none beyond the lock sites above, and there is no other
  `expect`/`panic!` in production code of the three files.

- `src/routes_misc.rs:394` — **question:** `credential_list`
  returns stored entries including the full `value` (key material
  stored at `:433`), unlike env-secrets which are carefully
  write-only via `secret_summary` (`:3116`). If upstream parity
  really is "list returns the credential," document that
  trade-off at the handler; if not, mask like `secret_summary`.
  Related: `credential_create` (`:399`) accepts a client-supplied
  duplicate `id` and always pushes, so patch/activate/delete then
  act on *every* matching entry — confirm that is intended.

- `src/storage.rs:849-858` — **question:** import enforces the
  `msg_` prefix on message ids (`:304`) but accepts any non-empty
  string as the session `info.id` (and any non-empty `parentID`
  at `:859`). Does upstream's `Session.Info` schema require the
  `ses_` pattern? If parity demands it, validate it here too; the
  asymmetry looks accidental.

- **Blocking I/O in async handlers (pattern-level note):**
  `routes_misc.rs` handlers call `std::fs::*` synchronously
  throughout (file read/write, directory walks, config edits) and
  there is no `spawn_blocking` anywhere in the file. For ordinary
  local files this is fine; it is what makes the fs_read and
  walk_files findings above *worker-blocking* rather than merely
  slow. `/async-rust` territory — no change needed beyond the
  specific findings.

## Keep

- Poison-tolerant locking as the default in `routes_misc.rs`
  (`lock_store!` macro `:102-108`, `lock_blobs` `:98-100`) —
  consistent and deliberate; extend the same pattern to
  session/storage per the should-fix above.
- No `unsafe` anywhere (also `forbid` in lint config), no
  `Command` in `session.rs`/`storage.rs`, no `expect` in
  `routes_misc.rs`/`storage.rs` production code.
- No mutex guard held across `.await` in any of the three files
  (checked by scanning every function containing both a lock and
  an `.await`; the only hit, `run_prompt`, uses statement-temporary
  guards). `HEAP_LOCK` (`:3535`) is explicitly held only
  over sync I/O with a comment saying so.
- Session cursor codec is strict: base64url decode rejects
  non-alphabet bytes and length ≡ 1 (mod 4), then JSON +
  `msg_` prefix + order/direction whitelists (`session.rs:1059`
  `decode_message_cursor`), with round-trip, boundary, and
  bad-cursor tests in the `cfg(test)` module (from `:1261`).
- Import ordering is right where it matters most: full validation
  (per-type field checks in `validate_import_message`,
  `storage.rs:299`) and unsettled-message dropping happen before
  any write, conflict checks run under the same lock acquisition
  as the writes (which is what makes the `INSERT OR REPLACE` at
  `storage.rs:685` safe against id-stealing within the process),
  and errors are typed (400/404/409) rather than stringly.
- Env-secrets handling: `secret_summary` (`routes_misc.rs:3116`)
  never emits `_value`, reserved env names are rejected
  (`RESERVED` list), and values are size/NUL-checked in
  `secret_set`. The one asymmetry is `credential_list` above.
- Automation `code` actions embed `state`/`args` via
  `serde_json::Value::to_string()` (`:2319-2330`), not raw string
  interpolation of untrusted values into the `bun -e` script; the
  `code` field itself is executed by design and is gated at
  creation time by session-owner and permission checks.

## Method

Static review only (see machine-checks note): per-file inventories
of `unwrap`/`expect`/`lock()`/`Command`/`thread::spawn`/`std::fs`/
indexing, with every production hit read in context and classified
guarded vs. reachable; lock-held-across-await checked per-function;
import/pagination read end-to-end. Empirical spot-checks against
the existing debug binary on port 14612 (brief, sequential, temp
DB/dir): blob body-size behavior (200 at 1 MiB, 413 at 3 MiB) and
`/api/model` payload size (258,054 bytes / 415 models) — the
latter is reported in `docs/PERF.md`.

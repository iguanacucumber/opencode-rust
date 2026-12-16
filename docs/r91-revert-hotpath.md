# R91 — revert history/HTTP parity + lazy transcripts/paging/CORS/scheduler

Date: 2026-12-16. Base commit `27ac4e8` (includes R90 voice availability and
the committed draft of this slice).

## Parity: revert stage/clear/commit (`src/session.rs`, `src/storage.rs`, `src/main.rs`)

- `stage_revert_with_files` returns canonical `{messageID, files: []}`
  (preserving a previously stored `snapshot` id), validates boundary in the
  durable transcript, and accepts the optional `files` boolean from HTTP
  (`400 InvalidRequestError{field:"files"}` for non-boolean).
- Running sessions now return `SessionBusyError` 409 (`{_tag, sessionID,
  message: "Session is busy: {id}"}`) for stage/clear/commit/compact.
- `clear_revert` is a true no-op when nothing is staged (no DB write, time
  update, or event); staged clear still emits `session.revert.cleared`.
- `commit_revert` now matches the upstream projector boundary semantics:
  deletes messages **from the boundary onward inclusive** (previously kept
  the boundary), releases those blob refs, clears pending inbox items at/after
  the boundary sequence (`inbox_items.enqueued_seq`, memory + DB), and emits
  `session.revert.committed {sessionID, to}`. No staged revert is an
  idempotent 204 no-op. A vanished staged boundary maps to a logged 500
  `UnknownError` defect (never typed 404).
- `prompt` and `compact` auto-commit a staged revert before admitting new work
  (upstream `Session.prompt` / `Session.compact`), including dropping later
  history/inbox rows.
- HTTP `MessageNotFoundError` text now uses upstream `Message not found: {id}`.
- Storage migration adds `inbox_items.enqueued_seq` (legacy rows default 0);
  `Db::next_message_seq`, `insert_inbox_with_seq`, `list_inbox_with_seq`,
  `delete_inbox_from_seq` support it without changing inbox wire shapes.
- Tests: updated session unit suite + new lazy-cache/lazy-load, inbox/busy/
  compact auto-commit, boundary-inclusive commit; new black-box HTTP test
  `official_session::revert_stage_clear_commit_http_semantics` (406 active
  official tests total).

## Performance / RAM

- **SQL-bounded message pagination** (`Engine::list_messages_page_ordered`
  → `Db::list_messages_page_by_seq`): type filter + `seq` anchor + limit run
  in SQLite over `idx_messages_session_seq`; only the returned page is JSON
  decoded (outside the DB lock). Full transcript path retained as fallback
  for residual NULL-`seq` rows, RAM-only messages, and RAM-only anchors.
- **Id-diff context fast path** (`Engine::messages`, `Engine::to_chat`):
  ordered ids only (no JSON parse) detect when RAM already covers persisted
  messages; tool-loop steps convert borrowed values instead of deep-cloning
  and re-parsing the transcript each step.
- **Lazy transcripts for metadata-only sessions**: `SessionState` gains
  `messages_loaded`; `update_info` (switch agent/model, revert, etc.) no
  longer loads/retains the whole transcript. `messages()`, `durable_*`, and
  paging fall back to SQL until `load_or_get` / an active prompt or skill
  activation hydrates the RAM transcript; failed async message stores still
  hydrate before appending the RAM-only copy.
- **Lazy CORS config scan** (`src/main.rs`, pty/artifact/session handlers):
  built-in origins (`localhost`/`127.0.0.1`/tauri/opencode.ai) and same-host
  requests no longer walk/parse every config document to build the extra
  origins list; configured origins load only when the built-in allowlist
  cannot decide.
- **Automation scheduler idle churn**: leader lease claims are cached until
  `expires - 100ms` (about 0.7 DB commits/s instead of 6.7), follower DB
  sync is throttled to 500ms, event-watch reconcile to 1s, and
  `automation_list` deduplicates `automations_enabled(dir)` per directory
  instead of loading config per row.

## Verification

- Full suite via `scripts/test-parallel.sh` (`CARGO_BUILD_JOBS=4
  TEST_LANES=4 TEST_THREADS=2`): **1872 passed / 0 failed / 5 ignored**,
  wall 83.7s (`/tmp/opencode/test-parallel.9zSFDQ`). Official suites:
  `official_events` 70/0/2, `official_session` 11/0/0, all others green.
  README official table updated to 406/406 active.
- Targeted runs during development: `session::tests` 69/69,
  `storage::tests` 61/61, `official_events voice_` 9/1 ignored,
  `automation_scheduler` + `automation_events` 9/9.
- Release build (`CARGO_BUILD_JOBS=2 nice`, 4m57s) and canonical
  `scripts/bench-release.sh`: see `docs/PERF.md` R91 entry (host load ~4.6
  during run; idle RSS 29,912–30,568 KiB, binary 29,277,872 B).
- Upstream bun runner fixtures were wiped from `/tmp` by the host restart, so
  the A/B/C shim matrix was not re-run this round; the Rust ported suites above
  are the executed evidence.

## Remaining

- Rev1 file snapshots/restore diff (`snapshot` capture + `files` diffs) is still
  unimplemented; canonical `files: []` and history/inbox commit semantics are
  covered.
- Dynamic models.dev voice catalog is covered by `docs/r93-dynamic-voice-catalog.md`
  (session dispatch for additional offered models remains). Live event
  durable envelope (`docs/r92-durable-sse.md`), native skill/question/subagent
  tools, Console credential usage path, and other residuals from
  `docs/r80-waiver-audit.md` remain.

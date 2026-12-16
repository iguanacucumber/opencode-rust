# R92 — durable SSE envelope (per-aggregate seq + version map)

Date: 2026-12-16. Base commit `ba5c0d0`.

## Changes

- **Durable event metadata** (`src/types.rs`): `DURABLE_EVENT_TYPES`
  (the exact 48 `V2Event` members from `docs/spec/openapi.json`),
  `durable_event_version(ty)` (`Some(2)` for `session.deleted`,
  `session.forked`, `session.instructions.updated`,
  `session.tool.success`, `session.tool.failed`; `Some(1)` for the
  other durable variants; `None` for transient/non-durable types), and
  `durable_aggregate_id` (session events -> `sessionID`,
  `worktree.resolved` -> `projectID`). `log_entry_wire` now shares these
  helpers.
- **Persistent per-aggregate sequences** (`src/storage.rs`):
  `event_sequences(aggregate_id, seq)` plus additive `events`
  `aggregate_id`/`aggregate_seq` columns (backfilled per session on open).
  `Db::next_durable_seq` allocates atomically (IMMEDIATE tx),
  `insert_event` assigns durable aggregate seqs automatically,
  `insert_event_with_durable_seq` persists a preallocated live-bus seq,
  and `list_events_log` projects `logSeq` for `/log`.
- **EventBus durable envelopes** (`src/events.rs`):
  `EventBus::envelope` emits `durable:{aggregateID, seq, version}` for the
  48 durable variants, using the engine's persistent `Db` when attached
  via `Engine::new` (`attach_db`) and an in-memory per-aggregate counter
  for standalone buses. Raw `publish` calls also enrich durable events
  (once: already-durable envelopes are not renumbered). Non-durable
  variants (deltas, progress, status, idle, local `session.updated`, etc.)
  omit `durable`.
- **Engine emit + log alignment** (`src/session.rs`, route call sites):
  `Engine::emit_session_event` builds the live durable envelope once,
  publishes it, and persists the same aggregate seq
  (`insert_event_with_durable_seq`) so SSE and `/log?after=` share one
  sequence. `Engine::session_log` projects `aggregate_seq` as `seq`.
  Prompt/skill failure emitters and synthetic/revert/inbox/compaction
  paths use the shared emitter.
- **Tests** (`src/events.rs`, `src/storage.rs`, `tests/official_events.rs`):
  durable type/version table (48/5 v2), per-aggregate sequences skipping
  transient events, worktree `projectID` aggregate, raw publish enrichment
  + filtered frame sharing, persistence across bus instances/DB restart,
  and HTTP
  `event_sse_durable_envelope_per_aggregate_seq_and_version` (live SSE
  seq 1/2/3, second session resets to 1, `/log` matches, `after=2`
  exclusive filter + `log.synced` seq 3).

## Verification

- Full Rust suite (`scripts/test-parallel.sh`, `CARGO_BUILD_JOBS=4`,
  lanes 4/threads 2): **1877 passed / 0 failed / 5 ignored**, wall 71.6s
  (`/tmp/opencode/test-parallel.EX8XEx`). `official_events` **71 passed /
  2 ignored**.
- Upstream harness restored after `/tmp` loss: clone `v2.5.1`
  (`d98c6c18`), sparse `packages patches`, `bun install --frozen-lockfile`
  (1383 packages), `docs/r48-shim.diff` applied clean. Runners re-run
  against current `target/debug/opencode-rust`: **A 64/64 (23 files)**,
  **B 42/42 (13 files)**, **C 82/82 (27 files)**, exit 0 each.
- Release benchmark delegated to CI (`bench.yml` on push).

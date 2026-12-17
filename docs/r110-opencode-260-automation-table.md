# R110 — OpenCode 2.6 upstream `automation` table compatibility

Date: 2026-12-17. Base commit `b4395b3` (R109). Upstream source of truth:
`anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`packages/core/src/automation/sql.ts`, `automation/lifecycle.ts`,
`migration/20261116043204_automation.ts`,
`packages/core/test/automation.test.ts` "reads rows as older builds wrote them").

Closes R109's residual that automations only lived in Rust's private JSON
table and were invisible to a TypeScript server sharing the same database.

## Changes

- **Upstream table (`src/storage.rs`)**:
  - `ensure_schema` creates the v2.6 `automation` table with all lifecycle
    columns (`project_id`, `session_id`, `directory`, `name`, `trigger`,
    `tz`, `action`, `status`, `next_due_at`, `expires_at`, `run_count`,
    `failures`, `last_run_at`, `last_message_id`, `last_outcome`,
    `last_output`, `timeout`, `retry_at`, `state`, `event_position`,
    timestamps) and upstream indexes (`automation_project_idx`,
    `automation_session_idx`, partial `automation_active_idx`).
  - `put_automation` now dual-writes Rust's private `automations` JSON table
    and the upstream `automation` columns on every persist: hidden fields map
    to columns (`_lastMessageID` → `last_message_id`, `_failures` →
    `failures`, `_retryAt`/`_eventRetryAt` → `retry_at`, `_eventPosition`
    `{agent,cursor}` → `event_position`, `expires` → `expires_at`,
    `state` null → SQL NULL), with upstream defaults for sparse/internal
    fixtures.
  - `delete_automation` deletes from both tables.
  - `list_automations` returns Rust rows plus rows written only to the
    upstream table by a TypeScript process, decoding them into the in-memory
    shape (`trigger`/`action`/`state` JSON, optional session/expiry/timer/
    failure/outcome/timeout/retry fields, `_eventPosition` with defaulted
    cursor and empty `seen`), matching upstream's row-shape rules: invalid
    JSON/status rows are skipped, event watches require an authorizing
    `event_position.agent`, and non-done timers require `next_due_at`.
    Older watch positions (`{agent}` without cursor, extra `id`) load
    cleanly.
- **Scheduler pickup**: `load_automations`, follower sync and leader merge
  all consume the combined list, so TS-seeded upstream rows become visible
  in `GET /api/experimental/automation` and are executed/reconciled by the
  Rust scheduler even with no Rust-private row.

## Tests

New `tests/automation_scheduler.rs` tests:
- `rust_automation_api_mirrors_upstream_automation_table`: create writes the
  expected upstream columns (project/session/directory/name/trigger/tz/
  action/status/run_count/failures/next_due_at), pause/resume update
  `status`, PATCH updates `name`, and DELETE removes both upstream and
  private rows.
- `upstream_automation_rows_load_list_and_run_in_rust`: seeds a due shell
  row and an older paused event-watch position (`{agent}`) directly in the
  upstream `automation` table; verifies the Rust server picks up, runs, and
  settles the row (marker file, `done`, `runCount: 1`, `fired`, upstream
  columns updated with `next_due_at` cleared) and serves the older watch row
  over the HTTP API.

## Verification

- Targeted: `automation_scheduler` 8/8 (including both new tests), unit
  automation tests 17/17.
- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1967 passed, 0 failed, 5 ignored** across all test binaries.

## Remaining v2.6 / upstream gaps

- Live updates/deletes made by another server to an existing automation
  (already present in Rust's private table) are still only merged by adding
  unseen ids; event watch `seen` lists remain Rust-private, and the upstream
  `automation` table's `state`/`event_position` JSON is a one-way mirror for
  such concurrent edits. Native media-generation tools/compatibility and the
  7 upstream file-level NOT-RUN waivers / 3 ignored ported tests remain.

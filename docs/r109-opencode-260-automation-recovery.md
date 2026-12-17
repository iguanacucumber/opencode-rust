# R109 — OpenCode 2.6 automation crash/rewake recovery

Date: 2026-12-17. Base commit `e9acaf5` (R108). Upstream source of truth:
`anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`packages/core/src/automation.ts`, `automation/lifecycle.ts`,
`session/inbox.ts`, `packages/core/test/automation.test.ts`).

Closes R105's residual "full persisted failure-count/outbox behavior" for
prompt admission recovery and shared-database scheduler wakeups.

## Changes

- **Crash-idempotent prompt admission (`src/routes_misc/automation.rs`,
  `src/storage.rs`)**:
  - Added `Db::message_by_id`, `Db::inbox_row_meta` and
    `Db::inbox_pending_session`.
  - `admit_automation_handoff` now reconciles an already-admitted synthetic
    message/inbox row (same session + synthetic kind, matching upstream
    `SessionInbox.admit` idempotence) instead of inserting duplicates when a
    previous process died between admission and advancing the automation.
    Conflicting ids with another session/kind still fail; a crashed message
    with no inbox row has the missing inbox item admitted and still wakes the
    session unless a revert is staged.
- **Boot rewake (`src/routes_misc/automation.rs`, `src/session.rs`)**:
  - Added `Engine::hydrate_session` so DB-only sessions load info,
    transcript and inbox into memory before a boot wake.
  - `rewake_pending_automations` mirrors upstream `automation.ts` rewake:
    the scheduler leader scans persisted automations' `_lastMessageID`,
    resolves still-pending inbox owners, skips missing sessions and staged
    reverts, and wakes each distinct session once per leadership
    acquisition. `spawn_automation_scheduler` now tracks leader transitions
    (`tick_automations` returns whether this process holds the lease).
- **Queued-timer and stale-result guards (`src/routes_misc/automation.rs`)**:
  - `execute_automation` re-reads the current row before starting a
    scheduled timer run: a row paused, deleted, rescheduled, advanced or
    replaced while queued is skipped; otherwise the latest action/name is
    used.
  - Prompt admission, code completion and shell launch updates now require
    the automation to still be non-`done` and at the claimed `runCount`
    before writing `runCount`/outcome/`_lastMessageID` and advancing (stale
    results from another process are dropped, matching upstream
    `AutomationLifecycle.settle`).
  - Leader ticks merge automations inserted directly by another process
    into the shared SQLite DB (`merge_automations_from_db`) every sync
    interval, so externally created due automations run while this process
    holds the lease.

## Tests

New `tests/automation_scheduler.rs` tests:
- `scheduler_reconciles_prompt_admitted_before_crash_without_duplicate`:
  seeds a synthetic message + inbox with the derived
  `msg_<automation>_1` id before the due timer, restarts, and verifies the
  automation settles `done`/`runCount: 1`/`fired` with exactly one synthetic
  message and one inbox row (no duplicate transcript/events).
- `scheduler_rewakes_pending_automation_prompt_on_boot`: attaches
  `_lastMessageID` to a stored automation with a pending synthetic inbox row,
  restarts, and verifies the boot leader claims/consumes the prompt (inbox
  empty, row marked consumed).
- `scheduler_picks_up_external_automation_created_while_leading`: inserts an
  automation row directly into SQLite while the server is already leader and
  verifies it is merged, executed, and settled.
- Existing scheduler tests (background firing, disabled-directory skip,
  concurrency without holding the tick lock) remain green; the harness now
  isolates `XDG_DATA_HOME` and supports restarts over the same temp DB.

## Verification

- Targeted: `automation_scheduler` 6/6, `automation_events` 8/8,
  `official_experimental automation_*` 5/5, unit automation tests 17/17.
- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1965 passed, 0 failed, 5 ignored** across all test binaries.

## Remaining v2.6 / upstream gaps

- Automations still use Rust's private `automations` JSON table rather than
  the upstream `automation` table schema; cross-implementation automation
  rows/blobs/code-action state remain unshared. Leader merge only adds
  unseen external rows; live updates/deletes from another process while
  leading are not streamed into memory. The 7 upstream file-level NOT-RUN
  waivers and 3 ignored ported tests are unchanged structural entries.

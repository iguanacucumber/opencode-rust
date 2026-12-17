# R105 — OpenCode 2.6 automation trigger edits, notices, retry and coalescing

Date: 2026-12-17. Base commit `e9f874b` (R104 + CI docs). Upstream source of
truth: `anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`packages/core/src/automation.ts`, `automation/{author,event,lifecycle,shell}.ts`,
`packages/core/test/automation.test.ts`, `automation-event.test.ts`,
`automation-shell.test.ts`, `tool-automation.test.ts`).

## Changes

- **Tool trigger updates and watch reconciliation (`src/routes_misc/automation.rs`)**:
  - `update_automation_internal` now supports replacing the trigger in either
    direction (timer ↔ event) and changing an event watch's trigger/action
    through the owning tool invocation.
  - Event watch authorization is shared with create: the update must come from
    the owning session's current agent, `opencode_watch_mcp_event` must be
    allowed for the server (an `ask` never borrows approval), and
    `events/check` must accept the event and args.
  - A replaced watch gets a fresh cursor (`agent`, `cursor: null`, `seen: []`);
    action-only watch updates preserve the open stream's cursor and update the
    authorizing agent. Switching away from an event trigger aborts the watch
    and removes its position.
  - Ownership/current-agent checks match upstream messages for non-prompt
    actions, subagent prompts and watches; replacing a trigger revalidates the
    retained action and applies expiry validation to the new schedule.
  - Tool create/update forces the next scheduler tick to reconcile event
    watches immediately (`force_watch_reconcile`), and expired/replaced watches
    are closed before the store change.
- **Synthetic pause notices (`src/routes_misc/automation.rs`)**:
  - Failed prompt/shell/code actions and failed/terminated event watches now
    admit a durable synthetic notice to the creating session:
    `Automation "<name>" (<id>) paused[: <reason>]`, description
    `Automation "<name>" paused`, metadata `{automation: {id, name}}`.
  - The notice is admitted through the inbox and wakes the session, but a
    staged revert keeps it pending without waking. Stale run failures/notices
    do not overwrite a newer run or a done automation; explicit HTTP/tool
    pauses still send no notice (upstream `pause` vs `pauseWith`).
  - Automation handoffs also respect staged reverts (admit inbox/message but
    do not wake).
- **Failure retry backoff (`src/routes_misc/automation.rs`)**:
  - Unexpected scheduled prompt admission failures now record
    `lastOutcome: "failed"`, bounded `lastOutput`, and `_retryAt = now + 5min`
    without moving the due slot or counting a run; ticks skip the slot until
    the retry time. Manual failures record the note without deferring, and
    event prompt admission failures settle as failed and advance the cursor.
  - Successful settlements, watch position updates, edits, explicit pauses
    and resumes clear the retry marker; disabled event watches use the same
    internal retry field.
- **Unconsumed prompt coalescing (`src/routes_misc/automation.rs`, `src/storage.rs`)**:
  - Successful prompt/code handoffs record the internal last message id
    (`_lastMessageID`, hidden from `Automation.Info`).
  - A timer/manual direct-session prompt whose previous handoff is still
    pending in the inbox is skipped without counting a run: it re-wakes the
    target (unless reverted), keeps `lastOutput`, sets `lastOutcome: "skipped"`,
    and advances/keeps the schedule. Added `Db::inbox_pending` for the durable
    inbox check.

## Tests

- `src/routes_misc/automation.rs` unit tests:
  - failed scheduled run defers five minutes while keeping the due slot/run
    count, stale failure is dropped, and retry eligibility honors `_retryAt`;
  - tool update of a kept code action rejects a stale agent and succeeds
    without an invocation after the session switches agents.
- `tests/automation_events.rs`:
  - `tool_trigger_updates_switch_timer_event_and_reconcile`: timer → event via
    tool opens one MCP stream with the new args, event fires, event → timer
    closes the watch and schedules the timer, and another session's attempt to
    switch it back is rejected with the owning-session message.
  - `staged_revert_keeps_unconsumed_prompt_and_coalesces_manual_run`: staged
    revert keeps the first handoff pending without a model request, and a
    second manual run skips without minting run 2.
  - Existing watch termination case now asserts the synthetic pause notice
    text, description and metadata.

## Verification

- Targeted: `automation_trigger_tests` 11/11, `automation_events` 8/8,
  `official_experimental automation_` 4/4, `automation_scheduler` 3/3.
- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1957 passed, 0 failed, 5 ignored** across all test binaries.

## Remaining automation gaps

- Workspace-confined session pause rules, closed Code Mode worker target
  checks, and full persisted failure-count/outbox behavior remain follow-ups;
  event watch action-only stream continuity is implemented (cursor preserved)
  but no dedicated wire test yet.

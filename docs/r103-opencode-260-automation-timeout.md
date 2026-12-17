# R103 — OpenCode 2.6 automation timeout, state, and running semantics

Date: 2026-12-17. Base commit `ba67150` (R102 + bot docs). Upstream source of
truth: `anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`core/src/automation.ts`, `core/src/automation/{code,shell}.ts`,
`schema/src/automation.ts`, `core/src/tool/plugin/automation.ts`,
`core/test/{automation,automation-shell}.test.ts`).

## Changes

- **Create-time timeout/state (`src/routes_misc/automation.rs`)**:
  - `POST /api/experimental/automation` now accepts and persists optional
    `timeout` (code/shell only, positive duration) and `state` (JSON, default
    `null` internally, omitted from `Info` while null).
  - Prompt + timeout is rejected with
    `timeout is only allowed for code and shell actions`.
  - Invalid/zero/non-string timeout values return upstream's
    `Invalid timeout: <value>. Use a positive duration like "10 minutes", or
    omit for no limit.` message; create stores the original duration text.
  - `automation.create` tool schema exposes `timeout` and `state`.
- **Update semantics (`src/routes_misc/automation.rs`)**:
  - Switching a timed code/shell automation to a prompt action while omitting
    `timeout` now returns
    `timeout is only allowed for code and shell actions; pass timeout: false
    when switching to prompt`; explicit `timeout: false` removes it.
  - Non-string invalid timeout values use the same `Invalid timeout: ...`
    formatting as strings.
  - Code actions referencing `tools.automation.update(...)` are rejected as
    forbidden internal automation tools on both create and update.
  - `state` and effective trigger snapshots are preserved against concurrent
    edits: code run state commits only if the stored state is still the run's
    input state, and a run whose trigger was replaced does not move the new
    trigger's schedule.
- **Code action execution (`src/routes_misc/automation.rs`)**:
  - Removed the fixed 30s cap: code actions have no limit unless configured,
    otherwise use the stored duration from spawn through completion.
  - Timeout kills the child process group and records exact
    `lastOutcome: "failed"` / `lastOutput: "Timed out after <timeout>"`
    without incrementing `runCount` or committing state/done/output.
  - Successful code runs clear `lastOutput` when there is no output/delivery;
    `done: true` without state preserves previous state; failed/rejected send
    handoffs commit neither state nor done.
  - Injected bare `state`, `now`, `runs`, `args`, `event` bindings alongside
    `input.*` to match Code Mode bindings used by upstream scripts.
- **Shell action execution (`src/routes_misc/automation.rs`)**:
  - Removed the fixed 120s cap for automations; configured timeout is optional
    (0/no limit when unset).
  - `runNow` and scheduled runs settle at launch: `runCount`/`lastRunAt` are
    recorded and the timer schedule advances before the command exits.
  - The command runs detached; `running: true` is exposed in automation
    `Info`/list/get/run responses while shell commands or code runs are in
    flight (omitted when idle).
  - Command completion records outcome asynchronously with upstream rules:
    exit 0 -> `fired`, nonzero/spawn failure -> `failed` with
    `Exit code: ...` output, timeout -> `failed` with exact
    `Timed out after <timeout>`. Late completions are dropped if a newer run
    was recorded or the automation was paused.
  - Liveness guards kill the full process group on timeout so descendant
    processes stop and release pipes.
- **Automation update tool (`src/tools.rs`, `src/session.rs`,
  `src/routes_misc/automation.rs`)**:
  - Added `automation_update` tool definition and session dispatch, sharing
    the HTTP PATCH validation/update core with project/directory ownership
    checks and JSON error messages. The automation tool catalog/filtering now
    includes it.

## Verification

- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1945 passed, 0 failed, 5 ignored** across all test binaries.
- Targeted upstream-derived coverage added in
  `tests/official_experimental.rs`:
  - `automation_timeout_state_validation_and_code_runs` (create timeout/state
    validation, forbidden `automation.update`, state carry across runs, done
    without state, quiet-run output clearing, prompt-switch timeout error and
    explicit false removal, state null reset).
  - `automation_shell_running_timeout_and_code_timeout` (shell launch
    `running:true` in run/list/get, async completion output, timeout recording
    + prompt kill + next run, code timeout failure without state commit).
- Existing automation suites updated for launch-time shell settlement
  (`automation_scheduler`, `official_experimental` due shell poll waits for
  recorded outcome): `official_experimental` automation 4/4,
  `automation_scheduler` 3/3, `automation_events` 6/6.

## Remaining 2.6 automation gaps (not in this slice)

- Full lifecycle concurrency parity (multiple overlapping scheduled/manual
  shell launches while a prior command is in flight; trigger/expiry edit
  conflict resolution beyond trigger snapshot guard).
- Code action result schema strictness (rejecting unknown result properties)
  and full Code Mode tool catalog/permission execution beyond the models shim.
- Event watch update through tool invocation and workspace-location pause
  details.

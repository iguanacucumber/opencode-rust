# R107 — OpenCode 2.6 automation workspace, project and closed-worker gates

Date: 2026-12-17. Base commit `02a8468` (R106). Upstream source of truth:
`anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`packages/core/src/automation.ts`,
`packages/core/src/session/move.ts`,
`packages/core/src/codemode/agents.ts`,
`packages/core/test/automation.test.ts`,
`packages/core/test/automation-shell.test.ts`).

## Changes

- **Workspace confinement (`src/routes_misc/automation.rs`, `src/session.rs`, `src/main.rs`)**:
  - Automation create and update reject sessions whose `location.workspaceID`
    is set with upstream `Create or update an automation from a local session,
    not one in a workspace environment`.
  - Running shell actions pause with `The session that authorized this command
    runs in a workspace environment`; code actions pause with `The session that
    authorized this automation's tools runs in a workspace environment` after
    the creator leaves a local environment.
  - Session move now accepts optional `workspaceID` (upstream `SessionMove.move`)
    and stores it in `location.workspaceID`, moving matching children with the
    same workspace. Storage session upserts keep the compatibility
    `workspace_id` column in sync with the location.
- **Project / ownership checks (`src/routes_misc/automation.rs`)**:
  - Prompt targets that moved to another project pause with `Target session
    <id> moved to another project`; subagent prompts pause with `The session
    that created this automation moved to another project`; code actions pause
    with `The session that authorized this automation's tools moved to another
    project`.
  - Event watch authorization rechecks the creator's project/workspace and
    pauses with `The session that authorized this watch moved or was deleted`.
- **Closed Code Mode workers (`src/routes_misc/automation.rs`)**:
  - Target sessions whose metadata `codemodeAgent` marker has matching
    `childID`, boolean `structured`, and `closed: true` are rejected as prompt
    targets with `Session is closed and read-only: <id>` before any synthetic
    inbox admission or wake. Timer/manual/event settlement matches upstream:
    active (scheduled deferred), run count unchanged, `lastOutcome: "failed"`,
    bounded output; event watches settle failed and advance.
  - The same gate applies to adopted subagent children.
- **Missing directories (`src/routes_misc/automation.rs`)**:
  - Any action run and active event watch now checks the saved automation
    directory and pauses with `Directory no longer exists: <directory>` (plus
    the synthetic pause notice) instead of attempting to spawn in a gone
    folder. Updates also reject a vanished directory with `Directory does not
    exist: <directory>`.

## Tests

- `tests/official_experimental.rs::automation_workspace_closed_worker_and_missing_directory_gates`:
  - workspace-owned sessions rejected for prompt/shell/code create;
  - moving an owner into a workspace makes PATCH fail;
  - moving shell and code owners into a workspace pauses their next runs with
    exact upstream reasons and runCount 0;
  - a closed worker metadata target fails with `Session is closed and
    read-only`, stays active, runCount 0, and admits no inbox item;
  - a prompt target moved to another project pauses with the moved-project
    reason;
  - removing the saved automation directory pauses with the saved path.

## Verification

- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1959 passed, 0 failed, 5 ignored** across all test binaries.

## Remaining v2.6 / upstream gaps

- Offline TS-seeded `job`/`kv` video recovery records and cross-project watch
  action update tests remain; the 7 upstream file-level NOT-RUN waivers and 3
  ignored ported tests are unchanged structural entries.

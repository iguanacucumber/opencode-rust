# R84 — workerd workspace idle alarm wired on create (W7)

Date: 2026-12-16. Base commit `9f96041`.

Upstream `workerd.test.ts:164` (W7) attaches a workspace under the
workerd profile and expects DO storage alarm set to the 20-minute
idle threshold, then `suspendIdle` after the alarm fires returning
the workspace and clearing the alarm. Rust already had
`WorkerdProfile::touch_workspace_idle` / `suspend_idle_workspaces`
and the alarm loop (CR-tested), but the HTTP workspace-create route
never armed it — only the unit helpers existed.

Change (`src/routes_misc/machines.rs`): `machine_workspace_create`
after a successful `200` under `s.workerd` calls
`touch_workspace_idle(id, now_ms())`, persisting the
`workspace.idle.<id>` deadline key and arming the DO alarm at
`now + 20 min` (errors logged, response unchanged). The existing
alarm loop sweeps due deadlines through `suspend_idle_workspaces`
and clears the alarm when none remain; the disk workspace registry
has no per-connection driver to suspend, so the signal is the
storage state transition (documented simplification).

Mirror `workerd_profile_workspace_create_arms_idle_alarm_and_sweep_clears`
(BB-PROF, `tests/workerd_profile.rs`): create a workspace over HTTP
with a state file; assert persisted `alarm` is within
`[before,after]+1_200_000` and the deadline key exists; rewrite the
state file with a due deadline (`"1"`) and `alarm:1`, restart, and
assert the alarm loop removes the deadline key and clears the alarm.

## Verification

- Targeted: `workerd_profile_workspace_create_arms_idle_alarm_and_sweep_clears` **pass**.
- `cargo test --locked --tests`: **1856 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r84a-cargo-tests.log`).
- Upstream A full runner after R81-R83: **64/64 (23 files)**
  (`/tmp/opencode/r83a-upstream-a-full.log`).

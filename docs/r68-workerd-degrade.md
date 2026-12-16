# R68 — W9 degrade-shape alignment under the workerd profile

Date: 2026-12-16. Base commit `f3b8b8d`.

Upstream bare-workerd `Environment` gating degrades Snapshot/Vcs/
Worktree cleanly (`workerd.test.ts:294`): VCS reads return empty
shapes, `initialize` flips unsupported, worktree list is `[]` and
create flips `OperationError`. Rust previously answered the VCS
and worktree-create routes with a typed profile 503
(`ServiceUnavailableError`), diverging from the degrade shapes.

Alignment (all gated on `s.workerd.is_some()`, non-profile
behavior unchanged):

- `GET /api/vcs` → `located {provider: null}` (was 503)
- `GET /api/vcs/status|branch|diff` → `located []` (was 503;
  identical to the existing non-git-dir shapes)
- `GET /api/vcs/base` → `located null` (was 503; seam override
  still consulted on the default profile)
- `POST /api/vcs/init` → 501 `VcsInitNotSupportedError` (the
  wire shape the seam no-init path already uses; was 503)
- `POST /api/worktree` → 400 `WorktreeError` ("Worktrees are not
  available in this runtime") after the projectID-required
  check, before project resolution (was 503); list was already
  profile-`[]`.

Snapshot has no HTTP surface in either binary (service-level
upstream only) — recorded, no leg.

Mirror `workerd_profile_vcs_and_worktree_degrade_shapes`
(`tests/workerd_profile.rs`, BB-PROF label): all seven shapes
asserted against a real profile spawn. Note: an early draft
placed the worktree degrade in the list handler (first textual
match); caught by the mirror leg (404 vs 400) and moved to
create. Remaining r66-deferred mirrors: ML10 busy keeper, ML11
claims/routing, ML1 pair file-plane, W8 attached-workspace FS.

## Verification

- Targeted: `workerd_profile` suite 5/5 (incl. new degrade leg).
- `cargo test --locked --tests`: **1828 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r68a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r68a-a.log`, `r68a-b.log`, `r68a-c.log`);
  upstream `vcs` 6/6 and `worktree` 6/6 PASS inside C
  (non-profile regressions clean).

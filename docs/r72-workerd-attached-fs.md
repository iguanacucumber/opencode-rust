# R72 — W8 attached-workspace FS routing under the workerd profile

Date: 2026-12-16. Base commit `938c965`.

Upstream (`workerd.test.ts:201`): FileSystem routes through an
attached workspace driver when the Location carries a
workspaceID (write/read/list/find succeed); a bare location
fails typed `FileSystem.UnavailableError` ("no execution
plane") without touching node:fs. Rust previously 503'd every
profile FS route unconditionally.

Alignment: the profile FS gate is now location-aware
(`profile_fs_unavailable` in `src/main.rs`, used by fs_list /
fs_read / fs_find / fs_write with the directory parsed first):

- Location directory is a registered workspace root
  (`WorkspaceRegistry::is_registered_root`, lexical-normalized
  exact match) → attached: routes proceed to the disk driver
  (the Rust registry's only provider; upstream test injects a
  memory driver — routing mirrored, driver labeled).
- Any other directory → typed 503 as before.

Mirror `workerd_profile_attached_workspace_fs_routes_through`
(BB-PROF): register a workspace root via the machine workspace
route under a profile spawn; write `app.ts` through
`/api/experimental/fs/write`, read it back byte-identical,
list shows it, find locates it; bare `/` read still 503.
(Test-client notes: write paths are confine-relative — no
leading `/`; list `path=/` navigates unconfined per existing
fs_list semantics, so the mirror lists `path=.`.)

This closes the last r66-deferred mirror. Remaining known
divergences are the structural waiver set (9 NOT-RUN files:
TestClock/JS-object/service-graph SUT forms, cold-boot resume
crypto) and 3 pending ported tests.

## Verification

- Targeted: `workerd_profile` suite 6/6 (attached-FS new leg +
  bare-503 regression + degrade shapes).
- `cargo test --locked --tests`: **1832 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r72a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r72a-a.log`, `r72a-b.log`, `r72a-c.log`).

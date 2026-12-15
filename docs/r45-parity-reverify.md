# R45 — harness re-verification against rebuilt Rust binary

Date: 2026-12-15. The `/tmp/opencode/upstream` shim was rebuilt from the
pristine v2.5.1 checkout and the full upstream matrix was re-run against a
freshly built `target/debug/opencode-rust` (HEAD `d84f4b3`):
A **57/57** (22 files), B **42/42** (13 files), C **36/36** (15 files), exit 0.

Rust fixes surfaced by this run:

- `fix(automation): lease scheduler across processes` — SQLite
  `automation_leader` lease; followers sync rows from DB so two servers
  sharing one DB do not double-run automation ticks.
- `fix(pty): avoid loading locations on rejected connects` — resolve pty
  location without registering until origin/ticket and terminal checks pass;
  rejected/missing-pty requests no longer pollute `/api/debug/location`.
- `fix(artifact): omit prompt from provider summary` — plugin-backed
  `Artifact.Provider` list entries strip the internal `prompt` field.

Shim layers live only under `/tmp/opencode/upstream` (test-only upstream
checkout patches; not part of the Rust crate). A snapshot of the modified
files against pristine upstream is kept at `docs/r45-shim.diff`: transport /
dedicated spawn / flags/config materialization / channel default; usage,
generate + schema-error, session-execution and video intercepts; VCS
extraction; voice, job, artifact-removal and workspace shims; plugin-backed
worktree execution in the `startServer` proxy and fd-mirroring proxy.
`src/routes.ts` stays pristine; `integration-policy` and `rpc-handler-errors`
pass through the real in-process TS route graph after restoring
`pluginsLoaded` activation waiting.

Honest ledger caveat: the A/B/C matrix is runner-green, not a Rust-only
evidence count. Bun-assisted or shared/upstream-TS legs remain as recorded
in `docs/PORTING.md`, `docs/UPSTREAM-TESTS.md`, and `docs/r44-harness-restore.md`.

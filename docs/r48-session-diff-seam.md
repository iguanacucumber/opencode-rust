# R48 — Session-diff execution seam + session-shell reclassification

Date: 2026-12-15. Base commit `ed55529`.

## Session-diff

Upstream `session-diff.test.ts` injects a fake `SessionExecution`
(deps `[Bus]`) whose `wake` publishes `InboxDelivered` + `Step.Started`
+ `Step.Ended`, then asserts turn-diff range validation over HTTP.
Previously the shim captured `session.step.started` off its Bus and
wrote user/assistant rows directly into the Rust DB file with
`bun:sqlite` (hand-rolled row shapes, no `seq`), after forwarding the
prompt to Rust.

Now the shim keeps only transport (build fake + Bus, wake, capture the
Started event) and reports per prompt:
`POST /__rust_shim/session_diff_execution`
`{sessionID, user:{id,text}, step:{assistantMessageID,agent,model}}`,
awaited before the prompt response returns to the test (deterministic
ordering vs subsequent `/diff` reads). Rust inserts canonical
user/assistant rows synchronously (`Engine::record_fake_execution_turn`,
checked message path, storage-assigned `seq`); unknown session -> 404
`SessionNotFoundError`, malformed -> 400. Deleted from `fetch.ts`:
`insertMessageRow`/`insertUserMessage`/`insertAssistantMessage` and the
`bun:sqlite` writes. `testSeams` spawn gate now includes
`executionReplacement`.

Tests: `official_events.rs::session_diff_execution_seam_records_turn`.

## Session-shell reclassification (no code change)

Assessment (r48): the shim role for `session-shell.test.ts` is spawn-env
translation only — it observes the in-process `EnvironmentHost`/
`ChildProcessSpawner` unavailable replacements by node name and sets
`OPENCODE_RUST_NO_EXECUTION_PLANE=1` on the dedicated Rust child. There
is no request intercept and no synthesized response: all three routes
(`POST /api/session/{id}/shell`, `POST /api/shell`, `POST /api/pty`)
fall through to Rust, which owns the 503
`ServiceUnavailableError{service:"shell"|"pty"}` shapes under that env
gate (profile gate in `main.rs`/`pty_ws`). This is strictly weaker
shim involvement than the trust-peer header translation already counted
Rust-served for remote-access. Active black-box coverage:
`tests/official_session2.rs::session_shell_unavailable_host_503_active`
+ `global_shell_pty_unavailable_host_503_active` (env set directly on
the Rust child, no shim). Ledgers reclassified accordingly; the shim
env detection itself remains (it is the only place the in-process
replacement observable exists) and now matches how the dedicated spawn
already worked before this slice.

## Verification

- `scripts/upstream-b.sh session-diff`: **1 pass / 0 fail**.
- `scripts/upstream-c.sh session-shell`: **2 pass / 0 fail**.
- `cargo test --locked --tests`: **1793 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48g-cargo-tests.log`) — includes voice/job/session-diff
  seam tests from the preceding slices.
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48g-a.log`, `r48g-b.log`, `r48g-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk).

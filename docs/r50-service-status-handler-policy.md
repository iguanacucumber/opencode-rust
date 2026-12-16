# R50 — Service-status + handler-policy seams in Rust

Date: 2026-12-16. Base commit `c144bc1`.

## Service-status

`service-status.test.ts` (was NOT-RUN) drives `Status.make()` state
machines in-process: starting→ready, fail stickiness, idempotent
beginStopping. The Rust port (`src/service_status.rs`) was already exact;
only a seam surface was missing. Now:

- Rust seam `POST /__rust_shim/service_status {id,op,initial?}` →
  `{"type": <state>}` over per-id `SharedServiceStatus` instances.
- Shim `service-status.ts`: env-gated wrapper
  (`RUST_SHIM_SERVICE_STATUS=1`, never default-on) reports each op to the
  seam; gate off = pristine `Ref` implementation. Probe failures die
  (file fails; no silent local fallback).
- Runner: upstream-c per-file seams env for the shared server + shim env
  for the bun process.

Test: `official_events.rs::service_status_seam_state_machine_cases`.

## Handler-policy

`handler-policy.test.ts` (was NOT-RUN) asserts `missingSession` maps to
`SessionNotFoundError` and `failedMessageDecode` yields `UnknownError`
with `err_*` ref + log annotations. Rust helpers (`types::not_found`,
`message_decode_error_body`, `error_ref`) were already exact. Now:

- Rust seam `POST /__rust_shim/handler_policy`: `missing_session` →
  `not_found` body; `message_decode` → `{ref, body}` with Rust-minted ref.
- Shim `handlers/session-error.ts`: strictly env-gated branches
  (`RUST_SHIM_HANDLER_POLICY=1`) — missingSession fails with the
  Rust-shaped yieldable error; failedMessageDecode logs with the Rust ref
  annotations then fails with the Rust body. Gate off = upstream verbatim.
  Accepted divergence: log emission stays TS-side; Rust owns body/ref.

Test: `official_events.rs::handler_policy_seam_error_shapes`.

NOT-RUN 17→15, C runner 39→44 (19 files).

## Verification

- `scripts/upstream-c.sh service-status handler-policy`: **3/3 + 2/2 PASS**.
- `cargo test --locked --tests`: **1801 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r50a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **44/44**
  (`/tmp/opencode/r50a-a.log`, `r50a-b.log`, `r50a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 19 / NOT-RUN 15.
- Shim snapshot regenerated incl. the two newly gated SUT files
  (`docs/r48-shim.diff`, 7 files).

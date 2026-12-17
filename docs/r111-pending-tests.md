# R111 — Clear all ignored/pending tests

Date: 2026-12-17. Base commit `706f24f` (R110). Goal: remove every
`#[ignore]` from the workspace and convert the three README-pending
official tests into active, honest coverage (or remove live-only
duplicates that require an external paid provider).

## Changes

- **`session_log_failure_propagates_to_client` (was ignored/todo)** —
  replaced the empty placeholder with a real wire test: starts the server
  with the one-shot `session_log_failure` seam, arms `"log reader failed"`,
  parses the SSE frames as a client, asserts an earlier stored event is
  delivered first, then the reserved
  `event: effect/http-api/stream/failure` frame whose JSON data is a `Die`
  Cause carrying `defect.message == "log reader failed"`, no `log.synced`
  frame on the failed stream, and a clean disarmed read that ends in
  `log.synced` without failure.
- **Grok voice live-xAI test (was ignored)** — removed the live-network-only
  duplicate whose only non-hermetic assertion was the canonical
  `wss://api.x.ai/v1/realtime?model=grok-voice-3.0` URL shape. Mint and
  stored-credential paths remain covered by the active hermetic tests
  `voice_grok_session_websocket_via_fake_xai` and
  `voice_grok_session_websocket_via_stored_xai_credential`; the canonical URL
  and percent-encoding assertion moved to a new active unit test
  `routes_misc::artifact::xai_voice_tests::xai_canonical_realtime_websocket_url_shape`.
- **`workerd_machine_link_ignored` (was ignored placeholder)** — replaced
  the panic-only pending body with active
  `workerd_profile_machine_link_wire_surface`: boots the real workerd
  profile binary, enables `experimental.machines`, verifies machine list,
  add-with-invite, authenticated WebSocket upgrade (`101`) for
  `/api/experimental/machine/link`, and the added machine in the list. The
  in-memory `WorkerdMachineLink` pair/serve/hibernation/resume legs remain
  covered by the 30+ CR-labelled tests in `src/workerd.rs`.
- **Unit `#[ignore]` cleanup** — removed the obsolete temporary
  `catalog::tests::tmp_real_models_dev_payload_parity` probe (streaming vs
  value parity is already covered by active synthetic payload tests), and
  un-ignored `config::tests::policy_layering_child` by dropping `--ignored`
  from the parent subprocess invocation; the child returns immediately
  outside its `R19_LAYER_CASE` subprocess environment and still executes the
  real layering assertions when spawned by the parent tests.
- **README status line**: updated manual status text to 0 ported tests
  pending (the CI bot refreshes the auto-generated pass-rate block).

## Verification

- Targeted: `session_log_failure_propagates_to_client` pass,
  `workerd_profile_machine_link_wire_surface` pass,
  `xai_canonical_realtime_websocket_url_shape` pass,
  `policy_layering_child` + config unit tests pass, catalog parser tests pass.
- `rg -n "#\\[ignore" src tests` finds no attributes (comments only).
- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1971 passed, 0 failed, 0 ignored** across all test binaries.

## Remaining v2.6 / upstream gaps

- The 7 upstream server test files marked NOT-RUN in
  `scripts/official-full.sh` remain structural waivers (in-process JS/TS
  harness or TestClock/WebSocketPair object semantics; their wire legs are
  covered by active Rust tests). Remaining behavioral parity work is tracked
  by the audit list from R110/R111 docs (automation disabled retry cadence,
  timezone/cron zones, target project validation, code-result schema/bounds,
  unavailable-tool skip, native video/image tools, etc.).

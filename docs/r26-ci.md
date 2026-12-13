# Round 26 — CI confirmation (run 49096864293)

- **Run:** [49096864293](https://github.com/iguanacucumber/opencode-rust/actions/runs/49096864293)
  — workflow **Official test suite**, `push` to `main`
- **Run title:** `feat(parity): workspace shim, pty daemon, client-mcp direction`
- **Head SHA:** `7ec1c9a140795d3dac28d10d373e27987a3ad2ab`
- **Conclusion:** `success` (both jobs green)
- **Method:** `gh run watch 49096864293 --exit-status`, exit code `0`.
  Bounded to ~25 min; run finished well inside the bound. Verification via
  `gh` CLI only (run/job JSON, job logs, commit API) — no local `cargo`
  build/test was run for this check.

## Durations

Run window: `2026-12-13T10:12:00Z` → `2026-12-13T10:14:44Z` (**2m44s**).

| Job | Window (UTC) | Duration (gh) | Key step | Key-step duration |
|---|---|---|---|---|
| `official` (151025775157) | 10:12:02 → 10:13:42 | **1m40s** | Run official suites and update README pass rate (10:12:11 → 10:13:38) | 1m27s |
| `cargo-test` (151025775328) | 10:12:02 → 10:14:43 | **2m41s** | Run cargo test (10:12:19 → 10:14:40) | 2m21s |

In `official`, the `Commit updated pass rate to README` step then ran
successfully (10:13:38 → 10:13:39) and `Fail if any official test failed` was
**skipped** (guard step, not a failure).

Failures: none — no failing step or test, so no failure excerpt to report.

Non-blocking annotation on both jobs: Node.js 20 deprecation notice for
`actions/checkout@v4` (forced onto Node.js 24). Warning only; neither job failed.

## cargo-test job — green, 887 unit tests

All 16 test binaries in `Run cargo test` reported `test result: ok`, **0 failed**:

| Binary group | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Unit tests `unittests src/main.rs` (4.20s) | **887** | 0 | 2 |
| `tests/conformance.rs` | 7 | 0 | 0 |
| 14 `tests/official_*.rs` binaries (same suites as official job) | 292 | 0 | 10 |
| **Total across binaries** | **1186** | **0** | **12** |

Unit count 887 ≥ 887 required.

Daemon / client-mcp coverage inside the 887 unit tests (all `... ok` in the
`unittests src/main.rs` binary):

- `pty_ws::daemon_layout_tests::*` — 7 tests:
  `base64_decode_round_trip_and_rejects_garbage`, `base64_vectors`,
  `daemon_frame_round_trip`,
  `daemon_owned_create_write_subscribe_resize_terminate`,
  `daemon_socket_path_is_short_and_deterministic`,
  `protocol9_minimum_handshake_ping_own_prepare`,
  `service_json_layout_matches_upstream_registration`
- `pty_ws::client_mcp_lifecycle_tests::*` — 5 tests:
  `initialize_rejected_by_host_fails_handshake`,
  `initialize_unsupported_protocol_version_fails_handshake`,
  `initialize_timeout_fails_handshake`,
  `registry_close_all_signals_registered_sockets_and_count_tracks`,
  `server_initiated_handshake_lists_tools_call_relays_and_disconnect_deregisters`

(Additional same-name integration coverage also passed outside the unit
binary: 7 `daemon`-named tests in `official_pty`, 9 `client_mcp`-named tests
in `official_mcp`.)

## official job — 292 passed / 0 failed / 10 ignored = 100.0%

Parsed from the 14 suite `test result:` lines in the job log, cross-checked
against the README table the job printed (ignored = README "Pending"):
**292 passed; 0 failed; 10 ignored**.
Job log line: `official pass rate: 100.0% (292/292, 10 pending)`.

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 54 | 0 | 5 |
| official_experimental | 27 | 0 | 2 |
| official_mcp | 33 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 61 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 22 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **292** | **0** | **10** |

Pending breakdown: `official_events` 5 + `official_experimental` 2 +
`official_mcp` 3 = 10.

## README bot commit — block updated 287 → 292

Bot commit pushed by the `official` job during the run:

- **SHA:** `91e6228277d76bc6d0f1e54bc7bb3a94f1efe674`
- **Author:** `github-actions[bot]`, `2026-12-13T10:13:38Z`
- **Parent:** `7ec1c9a140795d3dac28d10d373e27987a3ad2ab` (the run head)
- **Message:** `docs: update official test suite pass rate [skip ci]`
- **Diff:** `README.md` only, 5 insertions / 5 deletions. Log push line:
  `7ec1c9a..91e6228  main -> main`.

OFFICIAL-TESTS block changes:

- Headline: `100.0% (287/287 active tests pass, 11 pending)` →
  **`100.0% (292/292 active tests pass, 10 pending)`**
- `official_experimental`: 26 pass / 3 pending → 27 pass / 2 pending
- `official_mcp`: 32 pass → 33 pass
- `official_pty`: 58 pass → 61 pass
- Total row: `287 | 0 | 11` → `292 | 0 | 10`

## Verdict

PASS on all three Round 26 criteria: cargo-test green (887 unit tests,
including daemon-layout and client-mcp lifecycle tests; 1186 passed across
all 16 binaries, 0 failed), official suites 292 passed / 0 failed /
10 ignored = 100.0%, and bot commit `91e6228` updated the README block
from 287 to 292.

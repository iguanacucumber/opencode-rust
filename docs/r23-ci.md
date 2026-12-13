# Round 23 — CI confirmation (run 49086389919)

- **Run:** [49086389919](https://github.com/iguanacucumber/opencode-rust/actions/runs/49086389919)
  — workflow **Official test suite**, `push` to `main`
- **Run title:** `feat(parity): storage durability, permission waiter, voice grok`
- **Head SHA:** `aeb1b5de4fd02fc09311adccad1dff54a5d6edfe`
- **Conclusion:** `success` (both jobs green)
- **Method:** `gh run watch 49086389919 --exit-status` (`--interval 20`),
  exit code `0`, watch duration **1m56s**. Bounded to ~25 min; run finished
  well inside the bound. Verification via `gh` CLI only (run/job JSON, job
  logs, commit API) — no local `cargo` build/test was run for this check.

## Durations

Run window: `2026-12-13T08:19:05Z` → `2026-12-13T08:21:39Z` (**2m34s**).

| Job | Window (UTC) | Duration (gh) | Key step | Key-step duration |
|---|---|---|---|---|
| `official` (150992688797) | 08:19:07 → 08:20:57 | **1m50s** | Run official suites and update README pass rate (08:19:17 → 08:20:54) | 1m37s |
| `cargo-test` (150992689016) | 08:19:07 → 08:21:38 | **2m31s** | Run cargo test (08:19:22 → 08:21:36) | 2m14s |

In `official`, the `Commit updated pass rate to README` step then ran
(08:20:54 → 08:20:55, success) and `Fail if any official test failed` was
**skipped** (guard step, not a failure). No failing step/test to report.

Non-blocking annotation on both jobs: Node.js 20 deprecation notice for
`actions/checkout@v4` (forced onto Node.js 24). Warning only; neither job failed.

## cargo-test job — green, 857+ unit tests

All 16 test binaries in `Run cargo test` reported `test result: ok`, **0 failed**:

| Binary group | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Unit tests `unittests src/main.rs` (872 running, 4.14s) | **870** | 0 | 2 |
| `tests/conformance.rs` | 7 | 0 | 0 |
| 14 `tests/official_*.rs` binaries (same suites as official job) | 277 | 0 | 11 |
| **Total across binaries** | **1154** | **0** | **13** |

Unit count 870 ≥ 857 required. OAuth rebind de-flake tests both passed in the
unit binary:

- `oauth_callback::tests::wait_for_callback_on_timeout_drops_receiver_and_frees_port ... ok`
- `oauth_callback::tests::wait_for_callback_times_out_and_frees_port ... ok`

(These are the two tests in `src/oauth_callback.rs` whose port-rebind step now
polls for the freed ephemeral port — `rebound.expect("port freed after timeout drop")` —
instead of a single immediate rebind.)

## official job — 277 passed / 0 failed / 11 ignored = 100.0%

Parsed from the 14 suite `test result:` lines in the job log
(ignored = README "Pending"): **277 passed; 0 failed; 11 ignored**.
Job log line: `official pass rate: 100.0% (277/277, 11 pending)`.

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 53 | 0 | 5 |
| official_experimental | 24 | 0 | 3 |
| official_mcp | 31 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 52 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 22 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **277** | **0** | **11** |

Pending breakdown: `official_events` 5 + `official_experimental` 3 +
`official_mcp` 3 = 11.

## README bot commit — block updated 266 → 277

Bot commit pushed by the `official` job during the run:

- **SHA:** `baa378a38e03d0eecc9ab47d317f9dbcc2b79fb6`
- **Author:** `github-actions[bot]`, `2026-12-13T08:20:54Z`
- **Parent:** `aeb1b5de4fd02fc09311adccad1dff54a5d6edfe` (the run head)
- **Message:** `docs: update official test suite pass rate [skip ci]`
- **Diff:** `README.md` only, 5 insertions / 5 deletions. Log push line:
  `aeb1b5d..baa378a  main -> main`.

OFFICIAL-TESTS block changes:

- Headline: `100.0% (266/266 active tests pass, 12 pending)` →
  **`100.0% (277/277 active tests pass, 11 pending)`**
- `official_events`: 48 pass / 6 pending → 53 pass / 5 pending
- `official_permissions`: 3 pass → 8 pass
- `official_session_stream`: 6 pass → 7 pass
- Total row: `266 | 0 | 12` → `277 | 0 | 11`

## Verdict

PASS on all three Round 23 criteria: cargo-test green (870 unit tests,
incl. both oauth rebind de-flake tests), official suites 277 passed /
0 failed / 11 ignored = 100.0%, and bot commit `baa378a` updated the
README block from 266 to 277.

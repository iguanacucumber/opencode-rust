# Round 24 — CI confirmation (run 49093065537)

- **Run:** [49093065537](https://github.com/iguanacucumber/opencode-rust/actions/runs/49093065537)
  — workflow **Official test suite**, `push` to `main`
- **Run title:** `feat(parity): pty buffer, tunnel gating, rpc shim, voice creds`
- **Head SHA:** `9d032f25f62d27e82b540a32ed8ab722db68ed86`
- **Conclusion:** `success` (both jobs green)
- **Method:** `gh run watch 49093065537 --exit-status`, exit code `0`.
  Bounded to ~25 min; run finished well inside the bound. Verification via
  `gh` CLI only (run/job JSON, job logs, commit API) — no local `cargo`
  build/test was run for this check.

## Durations

Run window: `2026-12-13T09:31:03Z` → `2026-12-13T09:33:38Z` (**2m35s**).

| Job | Window (UTC) | Duration (gh) | Key step | Key-step duration |
|---|---|---|---|---|
| `cargo-test` (151013730543) | 09:31:06 → 09:33:37 | **2m31s** | Run cargo test (09:31:23 → 09:33:34) | 2m11s |
| `official` (151013730818) | 09:31:06 → 09:33:03 | **1m57s** | Run official suites and update README pass rate (09:31:17 → 09:32:59) | 1m42s |

In `official`, the `Commit updated pass rate to README` step then ran
(09:32:59 → 09:33:00, success) and `Fail if any official test failed` was
**skipped** (guard step, not a failure).

Failures: none — no failing step or test, so no failure excerpt to report.

Non-blocking annotation on both jobs: Node.js 20 deprecation notice for
`actions/checkout@v4` (forced onto Node.js 24). Warning only; neither job failed.

## cargo-test job — green, 877 unit tests

All 16 test binaries in `Run cargo test` reported `test result: ok`, **0 failed**:

| Binary group | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Unit tests `unittests src/main.rs` (879 running, 4.12s) | **877** | 0 | 2 |
| `tests/conformance.rs` | 7 | 0 | 0 |
| 14 `tests/official_*.rs` binaries (same suites as official job) | 287 | 0 | 11 |
| **Total across binaries** | **1171** | **0** | **13** |

Unit count 877 ≥ 877 required.

## official job — 287 passed / 0 failed / 11 ignored = 100.0%

Parsed from the 14 suite `test result:` lines in the job log, cross-checked
against the README table the job printed (ignored = README "Pending"):
**287 passed; 0 failed; 11 ignored**.
Job log line: `official pass rate: 100.0% (287/287, 11 pending)`.

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 54 | 0 | 5 |
| official_experimental | 26 | 0 | 3 |
| official_mcp | 32 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 58 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 22 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **287** | **0** | **11** |

Pending breakdown: `official_events` 5 + `official_experimental` 3 +
`official_mcp` 3 = 11.

## README bot commit — block updated 277 → 287

Bot commit pushed by the `official` job during the run:

- **SHA:** `3e6dcd004ce139452746d652747c605b89b77e9a`
- **Author:** `github-actions[bot]`, `2026-12-13T09:32:59Z`
- **Parent:** `9d032f25f62d27e82b540a32ed8ab722db68ed86` (the run head)
- **Message:** `docs: update official test suite pass rate [skip ci]`
- **Diff:** `README.md` only, 6 insertions / 6 deletions. Log push line:
  `9d032f2..3e6dcd0  main -> main`.

OFFICIAL-TESTS block changes:

- Headline: `100.0% (277/277 active tests pass, 11 pending)` →
  **`100.0% (287/287 active tests pass, 11 pending)`**
- `official_events`: 53 pass → 54 pass
- `official_experimental`: 24 pass → 26 pass
- `official_mcp`: 31 pass → 32 pass
- `official_pty`: 52 pass → 58 pass
- Total row: `277 | 0 | 11` → `287 | 0 | 11`

## Verdict

PASS on all three Round 24 criteria: cargo-test green (877 unit tests;
1171 passed across all 16 binaries, 0 failed), official suites 287 passed /
0 failed / 11 ignored = 100.0%, and bot commit `3e6dcd0` updated the
README block from 277 to 287.

# Round36-1 CI Confirmation

## Run

| Item | Value |
|---|---|
| Workflow | Official test suite |
| Run | [49119510605](https://github.com/iguanacucumber/opencode-rust/actions/runs/49119510605) |
| Event / branch | `push` / `main` |
| Head SHA | `075696e09a615b9d552772372f21780256da04b6` |
| Head title | `feat(parity): tunnel egress, link interop, auth legs` |
| Created | `2026-12-13T14:08:19Z` |
| Updated | `2026-12-13T14:11:31Z` |
| Status / conclusion | `completed` / `success` |

Method: `gh run watch 49119510605 --exit-status` (bounded ~25 min); exited `0`.
No local cargo builds run — GitHub CLI only.

## Jobs and Durations

| Job | ID | Started (UTC) | Completed (UTC) | Duration | Conclusion |
|---|---|---|---|---|---|
| official | 151097353049 | 2026-12-13T14:08:22Z | 2026-12-13T14:11:02Z | 2m40s | success |
| cargo-test | 151097353404 | 2026-12-13T14:08:22Z | 2026-12-13T14:11:30Z | 3m8s | success |

Run wall time: `14:08:19Z`–`14:11:31Z` (3m12s).

Key steps:

- `official`: "Run official suites and update README pass rate" — success
  (`14:08:33Z`–`14:10:51Z`, 2m18s); "Commit updated pass rate to README" — success
  (`14:10:51Z`–`14:10:53Z`); "Fail if any official test failed" — skipped (no failure to gate on).
- `cargo-test`: "Run cargo test" — success (`14:08:39Z`–`14:11:21Z`, 2m42s).

## cargo-test — Green

Primary unit binary:

```text
running 1008 tests
test result: ok. 1006 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 5.91s
```

Aggregate over all 17 `test result` lines in the job log (counted from the log):

```text
binaries=17 passed=1336 failed=0 ignored=12 total_run=1348
```

Confirms the 1006+ unit expectation: 1006 passed in the primary binary, 0 failed overall.

## Official Suites — 323 Passed, 100.0%

Log summary lines:

```text
official pass rate: 100.0% (323/323, 10 pending)
### Official test suite pass rate: **100.0%** (323/323 active tests pass, 10 pending)
| **Total** | **323** | **0** | **10** |
```

Aggregate over the 15 suite `test result` lines:

```text
suites=15 passed=323 failed=0 ignored=10 total_run=333
```

Per-suite breakdown from the log:

| Suite | Pass | Fail | Ignored |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 30 | 0 | 2 |
| official_mcp | 36 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 66 | 0 | 0 |
| official_pty_socket | 12 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 26 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **323** | **0** | **10** |

323 passed / 0 failed / 10 ignored = **100.0%** — confirmed.

## README Bot Commit — Block Updated 322 → 323

| Item | Value |
|---|---|
| Commit | `e5524e74a3beeb55efba70284325eef2647f6d65` |
| Parent | `075696e09a615b9d552772372f21780256da04b6` (workflow head) |
| Author | `github-actions[bot]` |
| Date | `2026-12-13T14:10:51Z` |
| Message | `docs: update official test suite pass rate [skip ci]` |
| File | `README.md` (modified, +3/−3) |

Patch to the `OFFICIAL-TESTS` block:

- Headline: `322/322 active tests pass` → `323/323 active tests pass` (100.0%, 10 pending unchanged)
- `official_experimental`: 29 → 30 pass
- Total row: `322` → `323` pass, 0 fail, 10 pending

## Failures / Annotations

- No failures in either job; no failure excerpt applicable.
- Non-failing annotation on both jobs: Node.js 20 deprecation for
  `actions/checkout@v4` (forced to run on Node.js 24).

## Verdict

PASS — cargo-test green (1006 passed in primary binary, 0 failed overall),
official 323 passed / 0 failed / 10 ignored = 100.0%, README bot commit
`e5524e74` updated the pass-rate block 322 → 323.

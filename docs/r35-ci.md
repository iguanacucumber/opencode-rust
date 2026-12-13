# Round35-1 CI Confirmation

## Run

| Item | Value |
|---|---|
| Workflow | Official test suite |
| Run | [49117609624](https://github.com/iguanacucumber/opencode-rust/actions/runs/49117609624) |
| Event / branch | `push` / `main` |
| Head SHA | `00d09f01bfc1f7354ce81f6b6efb08f83d581361` |
| Head title | `feat(parity): streammux gateway, space purge, defect layer` |
| Created | `2026-12-13T13:49:39Z` |
| Updated | `2026-12-13T13:52:34Z` |
| Status / conclusion | `completed` / `success` |

Method: `gh run watch 49117609624 --exit-status` (bounded ~25 min); exited `0`.
No local cargo builds run — GitHub CLI only.

## Jobs and Durations

| Job | ID | Started (UTC) | Completed (UTC) | Duration | Conclusion |
|---|---|---|---|---|---|
| official | 151091390358 | 2026-12-13T13:49:41Z | 2026-12-13T13:51:27Z | 1m46s | success |
| cargo-test | 151091390567 | 2026-12-13T13:49:41Z | 2026-12-13T13:52:33Z | 2m52s | success |

Key steps:

- `official`: "Run official suites and update README pass rate" — success
  (`13:49:51Z`–`13:51:23Z`); "Commit updated pass rate to README" — success;
  "Fail if any official test failed" — skipped (no failure to gate on).
- `cargo-test`: "Run cargo test" — success (`13:49:56Z`–`13:52:31Z`).

## cargo-test — Green

Primary unit binary:

```text
running 991 tests
test result: ok. 989 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 5.99s
```

Aggregate over all 17 `test result` lines in the job log (counted from the log):

```text
binaries=17 passed=1318 failed=0 ignored=12 total_run=1330
```

Confirms the 989+ unit expectation: 989 passed in the primary binary, 0 failed overall.

## Official Suites — 322 Passed, 100.0%

Log summary lines:

```text
official pass rate: 100.0% (322/322, 10 pending)
### Official test suite pass rate: **100.0%** (322/322 active tests pass, 10 pending)
| **Total** | **322** | **0** | **10** |
```

Aggregate over the 15 suite `test result` lines:

```text
suites=15 passed=322 failed=0 ignored=10 total_run=332
```

Per-suite breakdown from the log:

| Suite | Pass | Fail | Ignored |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 29 | 0 | 2 |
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
| **Total** | **322** | **0** | **10** |

322 passed / 0 failed / 10 ignored = **100.0%** — confirmed.

## README Bot Commit — Block Updated 320 → 322

| Item | Value |
|---|---|
| Commit | `178b7d1808cffdab3d2af876914eba31500f696e` |
| Parent | `00d09f01bfc1f7354ce81f6b6efb08f83d581361` (workflow head) |
| Author | `github-actions[bot]` |
| Date | `2026-12-13T13:51:23Z` |
| Message | `docs: update official test suite pass rate [skip ci]` |
| File | `README.md` (modified, +4/−4) |

Patch to the `OFFICIAL-TESTS` block:

- Headline: `320/320 active tests pass` → `322/322 active tests pass` (100.0%, 10 pending unchanged)
- `official_experimental`: 28 → 29 pass
- `official_mcp`: 35 → 36 pass
- Total row: `320` → `322` pass, 0 fail, 10 pending

## Failures / Annotations

- No failures in either job; no failure excerpt applicable.
- Non-failing annotation on both jobs: Node.js 20 deprecation for
  `actions/checkout@v4` (forced to run on Node.js 24).

## Verdict

PASS — cargo-test green (989 passed in primary binary, 0 failed overall),
official 322 passed / 0 failed / 10 ignored = 100.0%, README bot commit
`178b7d1` updated the pass-rate block 320 → 322.

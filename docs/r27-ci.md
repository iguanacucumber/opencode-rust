# Round 27-1 — CI confirmation (run 49100830337)

Date (UTC): 2026-12-13
Method: `gh` CLI only (`gh run watch`, `gh run view --json/--log`, `gh api`), no local cargo builds, no code edits.

## Run

| Field | Value |
|---|---|
| Run | [49100830337](https://github.com/iguanacucumber/opencode-rust/actions/runs/49100830337) |
| Workflow | Official test suite |
| Title | `feat(parity): pty daemon forwarding, client-mcp bridge and tools` |
| Head SHA | `0b2efb78294847efb896c044f4c19bcf102c3788` (`0b2efb7`) |
| Attempt | 1 |
| Status / conclusion | `completed` / `success` |
| Created / started | `2026-12-13T10:55:06Z` |
| Updated | `2026-12-13T10:57:31Z` |
| Wall duration | 2m25s |
| Watch | `gh run watch 49100830337 --exit-status` → exit `0` (bounded watch; run finished well inside limit) |

## Jobs

| Job | ID | Started | Completed | Duration | Conclusion |
|---|---|---|---|---|---|
| cargo-test | 151038319622 | `10:55:08Z` | `10:57:30Z` | 2m22s | success |
| official | 151038319837 | `10:55:08Z` | `10:56:42Z` | 1m34s | success |

Key steps:

- `cargo-test` · `Run cargo test`: `10:55:23Z`–`10:57:27Z` (2m04s), success.
- `official` · `Run official suites and update README pass rate`: `10:55:15Z`–`10:56:39Z` (1m24s), success.
- `official` · `Commit updated pass rate to README`: `10:56:39Z`–`10:56:40Z` (1s), success.
- `official` · `Fail if any official test failed`: skipped (no official failures; guard step not triggered).

## cargo-test — green (890+ unit confirmed)

Unit (lib) result from job log:

```text
running 892 tests
test result: ok. 890 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 3.89s
```

Whole `cargo test` invocation (sum of all `test result:` lines in the cargo-test job log, 16 suites):

```text
passed=1191 failed=0 ignored=12
```

No failed suite in the job; job conclusion `success`.

## Official suites — 294 passed / 0 failed / 10 ignored = 100.0%

Sum of `test result:` lines in the official job log (14 suites), matching script summary:

```text
official-suites suites=14 passed=294 failed=0 ignored=10
official pass rate: 100.0% (294/294, 10 pending)
```

Per-suite breakdown printed by `scripts/official-pass-rate.sh` in the log:

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 54 | 0 | 5 |
| official_experimental | 27 | 0 | 2 |
| official_mcp | 35 | 0 | 3 |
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
| **Total** | **294** | **0** | **10** |

## README bot commit — block 292 → 294

| Field | Value |
|---|---|
| Commit | `43f442519eb1564fd159843ea0bdaab83cbc3239` (`43f4425`) |
| Author | `github-actions[bot]` |
| Date | `2026-12-13T10:56:39Z` |
| Message | `docs: update official test suite pass rate [skip ci]` |
| Files | `README.md` only — 3 insertions, 3 deletions |
| Push (job log) | `0b2efb7..43f4425  main -> main` |

Patch (OFFICIAL-TESTS block only):

```diff
-### Official test suite pass rate: **100.0%** (292/292 active tests pass, 10 pending)
+### Official test suite pass rate: **100.0%** (294/294 active tests pass, 10 pending)
-| official_mcp | 33 | 0 | 3 |
+| official_mcp | 35 | 0 | 3 |
-| **Total** | **292** | **0** | **10** |
+| **Total** | **294** | **0** | **10** |
```

Delta explained: +2 active official_mcp tests (33 → 35); pending count unchanged at 10.

## Failures / annotations

- No failure excerpt: both jobs succeeded, `Fail if any official test failed` skipped, zero `failed` in every suite.
- Only annotation (non-failing): Node.js 20 deprecation warning for `actions/checkout@v4` being forced onto Node.js 24 (official job, `.github#2`). No secrets quoted in this document.

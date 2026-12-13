# Round 31-1 — CI confirmation for run 49111284960

**Verdict: CONFIRMED — run green in both jobs, all expectations met.**

`cargo-test` passed with 929 unit tests (including the PTY snapshot race
fix test). Official suites reached `315 passed / 0 failed / 10 ignored =
100.0%`. The README bot commit landed, updating the block from
309/310 at 99.7% to 315/315 at 100.0%.

Method: watched with `gh run watch 49111284960 --exit-status` (exit 0),
then inspected run/job metadata, logs, and the bot commit with the `gh`
CLI only. No local `cargo` build or test was run. No code edits.

## Run identity

| Field | Value |
|---|---|
| Run | [49111284960](https://github.com/iguanacucumber/opencode-rust/actions/runs/49111284960) |
| Workflow | Official test suite |
| Event / branch | `push` / `main` |
| Head SHA | `0ee5eac2f552b8c5debddc7cdd10497929481ed2` (`0ee5eac`) |
| Head title | `feat(parity): flag precedence, real winsize, carrier, admit` |
| Started | 2026-12-13T12:46:17Z |
| Completed | 2026-12-13T12:49:45Z |
| Wall duration | 3m28s |
| Conclusion | `success` |

## Jobs and durations

| Job | ID | Started (UTC) | Completed (UTC) | Duration | Conclusion |
|---|---|---|---|---:|---|
| `official` | 151071403023 | 12:46:19 | 12:48:39 | 2m20s | success |
| `cargo-test` | 151071403311 | 12:46:19 | 12:49:45 | 3m26s | success |

Relevant steps:

- `official`: "Run official suites and update README pass rate"
  12:46:26–12:48:30 (2m04s, success), then
  "Commit updated pass rate to README" 12:48:30–12:48:31 (success), then
  "Fail if any official test failed" skipped (no failures to gate on).
- `cargo-test`: "Run cargo test" 12:46:36–12:49:36 (3m00s, success).

Both jobs carried a non-failing annotation that Node.js 20 is
deprecated for `actions/checkout@v4` (forced onto Node.js 24).

## `cargo-test` job — green, 929 unit

```text
test result: ok. 929 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 4.83s
```

Unit binary (`unittests src/main.rs`): 929 passed / 0 failed / 2 ignored —
meets the 929+ expectation (previous run: 910). All remaining binaries
also passed, including the previously failing PTY snapshot test:

```text
test persistent_pty_pre_attach_output_in_snapshot_without_attach ... ok
test result: ok. 64 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 16.41s
```

That test was the single failure in run 49108612068 (see
`docs/r30-ci.md`); it passes in both jobs here, consistent with the
atomic text+offsets PTY snapshot fix in `0ee5eac`.

| Binary | Passed | Failed | Ignored | Time |
|---|---:|---:|---:|---:|
| unittests (`src/main.rs`) | 929 | 0 | 2 | 4.83s |
| `tests/conformance.rs` | 7 | 0 | 0 | 0.39s |
| `tests/official_config.rs` | 18 | 0 | 0 | 1.97s |
| `tests/official_events.rs` | 55 | 0 | 5 | 55.51s |
| `tests/official_experimental.rs` | 27 | 0 | 2 | 3.44s |
| `tests/official_mcp.rs` | 35 | 0 | 3 | 5.24s |
| `tests/official_permissions.rs` | 8 | 0 | 0 | 3.32s |
| `tests/official_providers.rs` | 8 | 0 | 0 | 1.00s |
| `tests/official_pty.rs` | 64 | 0 | 0 | 16.41s |
| `tests/official_pty_socket.rs` | 12 | 0 | 0 | 7.11s |
| `tests/official_r10.rs` | 3 | 0 | 0 | 0.33s |
| `tests/official_r10b.rs` | 4 | 0 | 0 | 0.43s |
| `tests/official_r10c.rs` | 2 | 0 | 0 | 0.22s |
| `tests/official_security.rs` | 24 | 0 | 0 | 3.09s |
| `tests/official_session.rs` | 10 | 0 | 0 | 1.16s |
| `tests/official_session2.rs` | 38 | 0 | 0 | 4.42s |
| `tests/official_session_stream.rs` | 7 | 0 | 0 | 1.74s |

Job totals: 1251 passed / 0 failed / 12 ignored across 17 binaries,
job duration 3m26s. `gh run view --log-failed` returned no failures.

## Official job — 315/0/10 (100.0%)

```text
official pass rate: 100.0% (315/315, 10 pending)
```

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 27 | 0 | 2 |
| official_mcp | 35 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 64 | 0 | 0 |
| official_pty_socket | 12 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 24 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **315** | **0** | **10** |

315 active tests passed, 0 failed, 10 ignored/pending (5 events +
2 experimental + 3 mcp). 100.0% pass rate, as expected.
Growth vs run 49108612068: official_config 15 → 18, official_pty
61 passed / 1 failed → 64 passed / 0 failed; total 309/310 → 315/315.

## README bot commit — landed, 315/315 at 100.0%

The "Commit updated pass rate to README" step succeeded and pushed:

- Bot commit: `d2d3bdb0a6a025c6492c999edf2f44612884ef2e` (`d2d3bdb`)
- Author: `github-actions[bot]`
- Title: `docs: update official test suite pass rate [skip ci]`
- Push: `0ee5eac..d2d3bdb  main -> main` (1 file changed, 4 insertions, 4 deletions)

Block diff (README `OFFICIAL-TESTS` block):

```text
-### Official test suite pass rate: **99.7%** (309/310 active tests pass, 10 pending)
+### Official test suite pass rate: **100.0%** (315/315 active tests pass, 10 pending)
-| official_config | 15 | 0 | 0 |
+| official_config | 18 | 0 | 0 |
-| official_pty | 61 | 1 | 0 |
+| official_pty | 64 | 0 | 0 |
-| **Total** | **309** | **1** | **10** |
+| **Total** | **315** | **0** | **10** |
```

## Failure excerpt

None. Both jobs succeeded; `gh run view --log-failed` was empty.
The previously failing test now reports `ok` in both jobs:

```text
test persistent_pty_pre_attach_output_in_snapshot_without_attach ... ok
```

## Summary against expectations

| Expectation | Actual | Match |
|---|---|---|
| `cargo-test` green, 929+ unit | 929 passed / 0 failed / 2 ignored (unit); job totals 1251/0/12, job success in 3m26s | Yes |
| PTY snapshot race fix holds | `persistent_pty_pre_attach_output_in_snapshot_without_attach ... ok` in both jobs; `official_pty` 64/0 in both | Yes |
| Official 315 passed / 0 failed / 10 ignored = 100.0% | 315 passed / 0 failed / 10 ignored = 100.0% | Yes |
| README bot commit updating block 309/310-99.7% -> 315/315 | Bot `d2d3bdb` landed with 309/310 99.7% → 315/315 100.0% | Yes |

# Round 30-1 — CI confirmation for run 49108612068

**Verdict: NOT CONFIRMED as expected — run failed in both jobs.**

The run did not achieve the expected `310 passed / 0 failed / 10 ignored = 100.0%`.
Official results were `309 passed / 1 failed / 10 ignored = 99.7%`, and the
`cargo-test` job also failed. The unit-test binary itself was green at exactly
910 passed. A README bot commit did land, but it recorded 309/310 at 99.7%,
not 310/310 at 100.0%.

Method: watched with `gh run watch 49108612068 --exit-status` (exit 1),
then inspected run/job metadata and logs with the `gh` CLI only.
No local `cargo` build or test was run.

## Run identity

| Field | Value |
|---|---|
| Run | [49108612068](https://github.com/iguanacucumber/opencode-rust/actions/runs/49108612068) |
| Workflow | Official test suite |
| Event / branch | `push` / `main` |
| Head SHA | `ebbecd992a16660009f033043d287217e0397264` (`ebbecd9`) |
| Head title | `feat(parity): media flag gating, pty winsize, defect storage` |
| Started | 2026-12-13T12:18:40Z |
| Completed | 2026-12-13T12:21:10Z |
| Wall duration | 2m30s |
| Conclusion | `failure` |

## Jobs and durations

| Job | ID | Started (UTC) | Completed (UTC) | Duration | Conclusion |
|---|---|---|---|---:|---|
| `official` | 151062950326 | 12:18:42 | 12:20:33 | 1m51s | failure |
| `cargo-test` | 151062950562 | 12:18:42 | 12:21:10 | 2m28s | failure |

Relevant steps:

- `official`: "Run official suites and update README pass rate"
  12:18:49–12:20:30 (1m41s, success with `continue-on-error`), then
  "Commit updated pass rate to README" succeeded, then
  "Fail if any official test failed" failed with exit code 1.
- `cargo-test`: "Run cargo test" 12:18:57–12:21:08 (2m11s), failed with
  exit code 101 (Rust test failure).

Both jobs also carried a non-failing annotation that Node.js 20 is
deprecated for `actions/checkout@v4` (forced onto Node.js 24).

## `cargo-test` job — unit green, job red

The unit-test binary (`unittests src/main.rs`) passed:

```text
test result: ok. 910 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 4.76s
```

So the "910+ unit" expectation holds for that binary (910 passed, 912 total
including ignored) — but the job as a whole failed because the later
`tests/official_pty.rs` binary failed. Binaries that ran before the failure:

| Binary | Passed | Failed | Ignored | Time |
|---|---:|---:|---:|---:|
| unittests (`src/main.rs`) | 910 | 0 | 2 | 4.76s |
| `tests/conformance.rs` | 7 | 0 | 0 | 0.38s |
| `tests/official_config.rs` | 15 | 0 | 0 | 0.87s |
| `tests/official_events.rs` | 55 | 0 | 5 | 50.05s |
| `tests/official_experimental.rs` | 27 | 0 | 2 | 3.37s |
| `tests/official_mcp.rs` | 35 | 0 | 3 | 5.07s |
| `tests/official_permissions.rs` | 8 | 0 | 0 | 3.26s |
| `tests/official_providers.rs` | 8 | 0 | 0 | 0.96s |
| `tests/official_pty.rs` | 61 | 1 | 0 | 14.98s |

`cargo test` stopped at the failing `official_pty` binary, so the remaining
suites did not run in this job. They did all run in the `official` job.

## Official job — 309/1/10 (99.7%), not 310/0/10

```text
official pass rate: 99.7% (309/310, 10 pending)
```

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 27 | 0 | 2 |
| official_mcp | 35 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 61 | 1 | 0 |
| official_pty_socket | 12 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 24 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **309** | **1** | **10** |

310 active tests (309 passed + 1 failed) and 10 ignored/pending.
99.7% pass rate, not 100.0%.

## README bot commit — landed, with 99.7% numbers

The "Commit updated pass rate to README" step succeeded before the
fail-if-any step, and pushed:

- Bot commit: `cadeb22a209a1bc4ac7e21e1d41c11a8b7f18676` (`cadeb22`)
- Author: `github-actions[bot]`
- Title: `docs: update official test suite pass rate [skip ci]`
- Push: `ebbecd9..cadeb22  main -> main` (1 file changed, 6 insertions, 5 deletions)

Block diff (README `OFFICIAL-TESTS` block):

```text
-### Official test suite pass rate: **100.0%** (294/294 active tests pass, 10 pending)
+### Official test suite pass rate: **99.7%** (309/310 active tests pass, 10 pending)
-| official_events | 54 | 0 | 5 |
+| official_events | 55 | 0 | 5 |
-| official_pty | 61 | 0 | 0 |
+| official_pty | 61 | 1 | 0 |
+| official_pty_socket | 12 | 0 | 0 |
-| official_security | 22 | 0 | 0 |
+| official_security | 24 | 0 | 0 |
-| **Total** | **294** | **0** | **10** |
+| **Total** | **309** | **1** | **10** |
```

So the active count did grow 294 → 310 and the bot commit did land, but as
309 passed / 1 failed at 99.7%, not the expected 310/0 at 100.0%.

## Failure excerpt (both jobs, same test)

Same single failure in both jobs, in `tests/official_pty.rs`:

```text
test persistent_pty_pre_attach_output_in_snapshot_without_attach ... FAILED
thread 'persistent_pty_pre_attach_output_in_snapshot_without_attach' panicked at tests/official_pty.rs:3046:5:
pre-attach snapshot output.tail > 0 (upstream :415), got 0: {"data":{... "output":{"head":0,"tail":0} ...}}
test result: FAILED. 61 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
```

Details differ slightly between jobs (long JSON body trimmed; no secrets):

- `official` job (suite finished in 20.31s): snapshot `text` was
  `"hello-from-pty"` with a non-empty checkpoint, yet `output.tail` was 0.
- `cargo-test` job (suite finished in 14.98s): snapshot `text` and checkpoint
  were both empty, and `output.tail` was 0.

In the `official` job the workflow then reported:

```text
Official test suites failed (see log above). README pass rate was still updated when on main.
##[error]Process completed with exit code 1.
```

In the `cargo-test` job:

```text
##[error]Process completed with exit code 101.
```

## Summary against expectations

| Expectation | Actual | Match |
|---|---|---|
| `cargo-test` green, 910+ unit | Unit binary 910 passed / 0 failed / 2 ignored, but job failed on `official_pty` (exit 101) | Partial |
| Official 310 passed / 0 failed / 10 ignored = 100.0% | 309 passed / 1 failed / 10 ignored = 99.7% | No |
| README bot commit updating block 294 → 310 | Bot `cadeb22` landed with 294/294 100.0% → 309/310 99.7% | Partial |

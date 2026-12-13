# R41-1 CI confirmation — run 49133895884

Method: `gh run watch 49133895884 --exit-status` (bounded ~25 min; finished well within bound, exit 1), plus `gh run view --log` / `--job` logs and `gh api` commit inspection. No local cargo builds. No code edits. No secrets recorded (failure body truncated below).

## Verdict — expected official result NOT confirmed

| Item | Expected | Actual |
|---|---|---|
| Overall run 49133895884 | — | **failure** |
| `cargo-test` job (151143120431) | green, 1015+ unit | **pass** — unit binary 1015 passed / 0 failed / 2 ignored |
| `official` job (151143120225) | 342 passed / 0 failed / 10 ignored = 100.0% | **fail** — 341 passed / **1 failed** / 10 pending = **99.7% (341/342)** |
| README bot commit, block 332 → 342 | updating block 332→342 | **yes, but at 99.7%** — denominator 332→342, passed 332→341, fail 0→1 (`fecd21b`) |
| Sole official failure | none | `space_sse` (`official_experimental`) — passes under `cargo-test`, fails under `official` |

## Run metadata

| Field | Value |
|---|---|
| Run | [49133895884](https://github.com/iguanacucumber/opencode-rust/actions/runs/49133895884) — workflow "Official test suite" |
| Title | `feat(parity): link gates, defect pragma legs, mux supersede` |
| Event / branch | push / `main` |
| Head SHA | `de6121d73bd597d4ed0b1120d5a35d6a20016dfb` |
| Created / completed | 2026-12-13T16:25:08Z / 2026-12-13T16:28:47Z (3m39s wall) |
| Conclusion | failure (`gh run watch --exit-status` exit 1) |

## Jobs and durations

| Job | ID | Window (UTC) | Duration | Conclusion |
|---|---|---|---|---|
| official | 151143120225 | 16:25:11–16:27:43 | 2m32s | failure |
| cargo-test | 151143120431 | 16:25:11–16:28:46 | 3m35s | success |

Key steps:

- official: step 5 "Run official suites and update README pass rate" 16:25:19–16:27:40 success (2m21s); step 6 "Commit updated pass rate to README" success; step 7 "Fail if any official test failed" **failure** (exit 1); "Post Cache cargo" skipped.
- cargo-test: step 3 "Install Rust 1.89.0 (MSRV)" success; step 5 "Run cargo test" 16:25:28–16:28:37 success (3m09s).

Non-failing annotation on both jobs: Node.js 20 deprecation warning for `actions/checkout@v4` (forced to Node.js 24).

## cargo-test job — PASS (1015+ unit confirmed)

Unit-binary result line:

```text
running 1017 tests
test result: ok. 1015 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 6.42s
```

Summing all 17 `test result` lines in the job log (unit binary + integration binaries): **1364 passed / 0 failed / 12 ignored**. The `official_experimental` binary passes here, including the test that fails in the `official` job:

```text
test space_sse ... ok
test result: ok. 38 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 18.91s
```

## official job — FAIL (342/0/10 = 100.0% not confirmed)

Script output in step 5:

```text
README updated
official pass rate: 99.7% (341/342, 10 pending)
```

Per-suite results (README table block in log; `test result` lines agree):

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 37 | 1 | 2 |
| official_mcp | 36 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 72 | 0 | 0 |
| official_pty_socket | 12 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 31 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **341** | **1** | **10** |

Discrepancy vs expectation: active total is 342 as expected (341 + 1 failed), and pending/ignored is 10 as expected, but passed is **341, not 342** — the single `official_experimental` failure keeps the rate at 99.7%, not 100.0%. Net change from the previous block (332 active): `official_experimental` +6 pass / +1 fail (31/0 → 37/1), `official_security` +3 pass (28 → 31); all other suites unchanged.

### Failure excerpt (no secrets; body truncated)

```text
test space_sse ... FAILED
---- space_sse stdout ----
thread 'space_sse' (3350) panicked at tests/official_experimental.rs:335:5:
space deleted type: expected "\"type\":\"experimental.space.deleted\"" in body: { ... "type":"session.created" }
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
failures:
    space_sse
test result: FAILED. 37 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out; finished in 14.58s
```

The assertion at `tests/official_experimental.rs:335` expected an `experimental.space.deleted` event in the body it read, but found a `session.created` event instead. The same test passes (`... ok`) in the `cargo-test` job (`official_experimental` 38/0/2 there), so this single run shows an event-ordering/timing divergence between the two jobs rather than a universally failing test; one run cannot distinguish flake from a serial-script-specific path.

Gate step (step 7) then fails the job by design, after the README commit step has already run:

```text
Official test suites failed (see log above). README pass rate was still updated when on main.
##[error]Process completed with exit code 1.
```

## README bot commit — created, at 99.7%

Step 6 succeeded and pushed before the gate step:

```text
[main fecd21b] docs: update official test suite pass rate [skip ci]
 1 file changed, 4 insertions(+), 4 deletions(-)
To https://github.com/iguanacucumber/opencode-rust
   de6121d..fecd21b  main -> main
```

Commit `fecd21b95fcd3627e1cc59dd0383e741abd710a1`, author `github-actions[bot]`, parent `de6121d`, message `docs: update official test suite pass rate [skip ci]`, files: `README.md` only (+4/−4). Remote `main` head is now `fecd21b95fcd3627e1cc59dd0383e741abd710a1`. Block diff:

```diff
-### Official test suite pass rate: **100.0%** (332/332 active tests pass, 10 pending)
+### Official test suite pass rate: **99.7%** (341/342 active tests pass, 10 pending)
-| official_experimental | 31 | 0 | 2 |
+| official_experimental | 37 | 1 | 2 |
-| official_security | 28 | 0 | 0 |
+| official_security | 31 | 0 | 0 |
-| **Total** | **332** | **0** | **10** |
+| **Total** | **341** | **1** | **10** |
```

## Bottom line

`cargo-test` green is confirmed (1015 unit passed / 0 failed / 2 ignored; job total 1364/0/12). The expected official result — 342 passed / 0 failed / 10 ignored = 100.0% — is **not** confirmed: the official job recorded 341/1/10 = 99.7%, the sole failure being `space_sse` in `official_experimental` (expected `experimental.space.deleted`, read `session.created`), which passes in the `cargo-test` job. The README bot commit `fecd21b` was still pushed (block denominator 332→342, passed 332→341), and the run concluded failure via the step-7 gate, exit 1, in 3m39s wall.

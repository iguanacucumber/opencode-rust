# Round 32-1 CI confirmation — run 49113030324

Method: `gh run watch 49113030324 --exit-status` only (no local cargo
builds). Watch exited `1` because the workflow conclusion is `failure`.
No code edits in this round.

## Run

| Field | Value |
|---|---|
| Run | [49113030324](https://github.com/iguanacucumber/opencode-rust/actions/runs/49113030324) |
| Title | `feat(parity): noise handshake, streammux codec, encode-once` |
| Event / branch | `push` / `main` |
| Head SHA | `20195e0015a19d5ad949370cf827a9b825dfac4f` (`20195e0`) |
| Created | `2026-12-13T13:04:11Z` |
| Updated (completed) | `2026-12-13T13:07:25Z` |
| Wall duration | 3m14s |
| Conclusion | `failure` |

## Jobs and durations

| Job | ID | Window (UTC) | Duration | Conclusion |
|---|---|---:|---:|---|
| `official` | 151076949580 | 13:04:14–13:06:32 | 2m18s | `failure` |
| `cargo-test` | 151076949747 | 13:04:14–13:07:24 | 3m10s | `success` |

Key steps:

- `official`: “Run official suites and update README pass rate”
  13:04:24–13:06:27 (2m03s, success); “Commit updated pass rate to
  README” 13:06:27–13:06:29 (success); “Fail if any official test
  failed” 13:06:29 (failure, exit 1).
- `cargo-test`: “Run cargo test” 13:04:32–13:07:14 (2m42s, success) on
  Rust 1.89.0 (MSRV).

Annotation (non-fatal): Node.js 20 deprecation notice for
`actions/checkout@v4` (forced onto Node.js 24) on both jobs.

## cargo-test — green, new dependencies fetched: CONFIRMED

Dependency fetch/compile is visible in the `cargo-test` job log
(2026-12-13T13:04:33Z onward):

```text
Downloaded ed25519-dalek v2.2.0
Downloaded ed25519 v2.2.3
Downloaded snow v0.10.0
Compiling snow v0.10.0
Compiling ed25519 v2.2.3
Compiling ed25519-dalek v2.2.0
test machine_noise::tests::ed25519_rfc8032_known_answer ... ok
```

Unit binary (first `cargo test` binary):

```text
running 956 tests
test result: ok. 954 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 5.10s
```

Whole `cargo-test` job, summed over its 17 `test result: ok` lines
(includes integration/official binaries also run by `cargo test`, so
this job total is not additive with the `official` job below):

```text
1276 passed; 0 failed; 12 ignored
```

## Official suite — expected 315/0/10 at 100.0%: NOT CONFIRMED

Actual result in this run: **314 passed / 1 failed / 10 pending =
99.7% (314/315)**, printed by the workflow as
`official pass rate: 99.7% (314/315, 10 pending)`. The sole failing
suite is `official_pty` (63 pass / 1 fail / 0 pending); every other
official suite has 0 failures.

Failure excerpt (from the `official` job log; no secrets present):

```text
test persistent_pty_reads_latest_controlled_terminal_with_line_counts ... FAILED

---- persistent_pty_reads_latest_controlled_terminal_with_line_counts stdout ----
thread 'persistent_pty_reads_latest_controlled_terminal_with_line_counts' (5450) panicked at tests/official_pty.rs:378:5:
terminal read ptyID after connect: expected "\"ptyID\":\"pty_persistent_1\"" in body: {"data":null}

test result: FAILED. 63 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 20.38s
```

Note: the same `tests/official_pty.rs` binary passed in the parallel
`cargo-test` job (`running 64 tests` → `64 passed; 0 failed` in
16.41s), so this failure is isolated to the `official` job’s run of
that suite in this workflow execution. The workflow still concluded
`failure` via the explicit “Fail if any official test failed” step
(exit 1).

## README bot commit — committed (not no-change)

The bot step committed and pushed a README-only change:

| Field | Value |
|---|---|
| Commit | `8bd5982b85a714525068a654a2a06339f7e74771` (`8bd5982`) |
| Message | `docs: update official test suite pass rate [skip ci]` |
| Author / committer | `github-actions[bot]` |
| Date | `2026-12-13T13:06:28Z` |
| Files | `README.md` only, modified (3 insertions, 3 deletions) |
| Push | `20195e0..8bd5982  main -> main` |

Because the official result was 99.7% rather than 100.0%, the block
numbers did **not** stay at 315/315 in this run. The bot diff changed:

- headline: `100.0% (315/315 active tests pass, 10 pending)` →
  `99.7% (314/315 active tests pass, 10 pending)`
- `official_pty`: `64 | 0 | 0` → `63 | 1 | 0`
- total row: `315 | 0 | 10` → `314 | 1 | 10`

Pending remains 10. `[skip ci]` applies, so the bot commit itself did
not trigger a further run.

## Verdict

- `cargo-test`: **green confirmed**, including fresh fetch/compile of
  `snow v0.10.0`, `ed25519 v2.2.3`, and `ed25519-dalek v2.2.0` on MSRV
  1.89.0 CI; unit binary 954 passed / 0 failed / 2 ignored.
- Official 315 passed / 0 failed / 10 ignored = 100.0%:
  **not confirmed for this run** — actual 314 / 1 / 10 = 99.7%, with
  `persistent_pty_reads_latest_controlled_terminal_with_line_counts`
  failing in the `official_pty` suite.
- README bot: **committed** `8bd5982` updating the block to
  99.7% (314/315, 10 pending), not a no-change run.
- Overall workflow conclusion: `failure` (exit 1 from
  `gh run watch --exit-status`), driven solely by the official-job
  fail gate above; `cargo-test` succeeded.

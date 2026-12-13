# R20-1 CI verification — run 49079553412

Method: `gh run watch 49079553412 --exit-status` (bounded 25 min, finished in ~2 min, exit 1) plus `gh run view --log` job logs. No local cargo builds. No secrets recorded (log token fields masked by Actions as `***`).

## Verdict

| Item | Result |
|---|---|
| Overall run 49079553412 | **failure** (completed, not still running) |
| `cargo-test` job (150971234559) | **fail** — 783 passed, 1 failed, 2 ignored |
| `official` job (150971234198) | **pass** — 253 passed, 0 failed, 14 pending/ignored |
| Official count vs expectation | **253 active / 14 ignored = 100.0%** — ignored matches, active is +1 vs expected 252 (see discrepancy note) |
| README bot commit | **yes** — `bc6c52846c520a48c1df6dc05555cdb82dc20e00` |
| Prior `pty_ws` spawn_terminal hang | **fixed / not reproduced** |
| Prior `client_mcp_server_shutdown` ECONNRESET | **fixed / not reproduced** |
| Sole current failure | `tools::tests::grep_finds_text_and_skips_target` |

## Run metadata

| Field | Value |
|---|---|
| Run | [49079553412](https://github.com/iguanacucumber/opencode-rust/actions/runs/49079553412) — workflow "Official test suite", attempt 1 |
| Title | `feat(parity): session streaming, catalog memory, pairing cookies` |
| Event / branch | push / `main` |
| Head SHA | `fcaf08a9309adc60f22c67f7faa8f77855f6bfb0` |
| Created / completed | 2026-12-13T07:00:39Z / 2026-12-13T07:02:44Z (2m05s wall) |
| Conclusion | failure |

## Jobs and durations

| Job | ID | Window (UTC) | Duration | Conclusion |
|---|---|---|---|---|
| official | 150971234198 | 07:00:42–07:02:00 | 1m18s | success |
| cargo-test | 150971234559 | 07:00:42–07:02:43 | 2m01s | failure |

Key steps:

- official: step 5 "Run official suites and update README pass rate" 07:00:50–07:01:56 success (66s); step 6 "Commit updated pass rate to README" success; step 7 "Fail if any official test failed" **skipped**.
- cargo-test: step 3 "Install Rust 1.89.0 (MSRV)" success; step 5 "Run cargo test" 07:00:57–07:02:40 failure (1m43s), `##[error]Process completed with exit code 101.`

Non-failing annotation on both jobs: Node.js 20 deprecation warning for `actions/checkout@v4` (forced to Node.js 24).

## cargo-test job — FAIL

Configuration confirmed in log:

- Toolchain: `1.89.0-x86_64-unknown-linux-gnu installed - rustc 1.89.0 (29483883e 2025-08-04)`
- Command: `cargo test --locked`
- Env: `RUST_TEST_THREADS: 2`, `CARGO_BUILD_JOBS: 2`

Result line:

```text
running 786 tests
test result: FAILED. 783 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out; finished in 3.82s
error: test failed, to rerun pass `--bin opencode-rust`
```

(3.82s is test-binary execution time; most of the 1m43s step was compile.)

### Failing step + log excerpt

Failing step: cargo-test step 5 "Run cargo test". Single failure:

```text
test tools::tests::grep_finds_text_and_skips_target ... FAILED

---- tools::tests::grep_finds_text_and_skips_target stdout ----
thread 'tools::tests::grep_finds_text_and_skips_target' panicked at src/tools.rs:3077:9:
/tmp/opencode-tools-test-4647-grep-9/a.txt:1:needle here
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    tools::tests::grep_finds_text_and_skips_target
```

At the checked-out `fcaf08a`, `src/tools.rs:3077` is the final assertion of that test:
`assert!(truncated.contains("Results are truncated: showing first 1 results"), "{truncated}");`
where `truncated` is the output of grep with `{"pattern": "needle", "limit": 1}`.
The panic payload (`{truncated}`) is only `/tmp/opencode-tools-test-4647-grep-9/a.txt:1:needle here` — i.e. the limit-1 output lacked the truncation notice. All earlier assertions in the same test passed (execution reached line 3077). One run only: regression vs flake cannot be distinguished from this evidence.

## official job — PASS

Script output in step 5:

```text
README updated
official pass rate: 100.0% (253/253, 14 pending)
```

Per-suite results (`test result` lines / README table block in log):

| Suite | Pass | Fail | Pending/ignored |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 41 | 0 | 7 |
| official_experimental | 23 | 0 | 4 |
| official_mcp | 31 | 0 | 3 |
| official_providers | 8 | 0 | 0 |
| official_pty | 52 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 22 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 37 | 0 | 0 |
| official_session_stream | 5 | 0 | 0 |
| **Total** | **253** | **0** | **14** |

Discrepancy vs expectation: task/commit message expected 252 active / 14 ignored. Log shows **253/253, 14 pending = 100.0%**. Ignored count (14) and percentage match; active count is one higher than expected. Suites sum to 253 (15+41+23+31+8+52+3+4+2+22+10+37+5).

## README bot commit — created

Step 6 succeeded and pushed:

```text
[main bc6c528] docs: update official test suite pass rate [skip ci]
 1 file changed, 4 insertions(+), 3 deletions(-)
To https://github.com/iguanacucumber/opencode-rust
   fcaf08a..bc6c528  main -> main
```

Commit `bc6c52846c520a48c1df6dc05555cdb82dc20e00`, author `github-actions[bot]`, 2026-12-13T07:01:56Z, message `docs: update official test suite pass rate [skip ci]`, files: `README.md` modified (+4/−3).

## Comparison vs previous failed run 49074785241

Previous run: head `7ae1ce60b39888c775b935b58f6d4b0171b0aa58`, created 2026-12-13T06:04:27Z, updated 06:34:44Z, conclusion failure. Official job 06:04:29–06:06:17 failure (step 7 "Fail if any official test failed" failed; steps 5–6 succeeded). Cargo-test job cancelled after 30m15s (step 5: 06:04:40–06:34:42, `##[error]The operation was canceled.`).

An intervening commit `f2152bd43c64` ("fix(ci): de-flake pty tests and bound close handshake", touching `.github/workflows/official-tests.yml` and `src/pty_ws.rs`) landed between the two runs; the verdicts below rest on log evidence.

### 1. pty_ws spawn_terminal hang — FIXED (not reproduced)

Previous cargo-test log:

```text
test pty_ws::spawn_terminal_tests::spawn_terminal_echo_hello_and_flag_matches_script_presence ... ok
test pty_ws::spawn_terminal_tests::spawn_terminal_script_sets_winsize_before_exec ... ok
test pty_ws::spawn_terminal_tests::spawn_terminal_empty_cmd_spawns_default_shell has been running for over 60 seconds
##[error]The operation was canceled.
```

No `ok` for that test followed; the job was cancelled ~28 min later (orphan `cargo`/`opencode_rust`/`script` processes terminated at cleanup).

Current cargo-test log — all five `spawn_terminal_tests` pass immediately:

```text
test pty_ws::spawn_terminal_tests::find_on_path_uses_path_dirs_and_slash_exec_paths ... ok
test pty_ws::spawn_terminal_tests::script_command_sets_size_execs_and_quotes_args ... ok
test pty_ws::spawn_terminal_tests::spawn_terminal_empty_cmd_spawns_default_shell ... ok
test pty_ws::spawn_terminal_tests::spawn_terminal_script_sets_winsize_before_exec ... ok
test pty_ws::spawn_terminal_tests::spawn_terminal_echo_hello_and_flag_matches_script_presence ... ok
```

The binary ran to completion in 3.82s and the job ended in 2m01s instead of a 30-minute cancellation.

### 2. client_mcp_server_shutdown ECONNRESET — FIXED (not reproduced)

Previous official log (`official_mcp`: 30 passed, 1 failed, 3 ignored; official total 243/244, 99.6%, 14 pending):

```text
test client_mcp_server_shutdown_while_attached ... FAILED
---- client_mcp_server_shutdown_while_attached stdout ----
thread 'client_mcp_server_shutdown_while_attached' (5370) panicked at tests/official_mcp.rs:1106:51:
ws send frame failed: Connection reset by peer (os error 104)
test result: FAILED. 30 passed; 1 failed; 3 ignored; 0 measured; 0 filtered out; finished in 3.59s
```

Current official log (`official_mcp`: 31 passed, 0 failed, 3 ignored):

```text
test client_mcp_server_shutdown_while_attached ... ok
```

### 3. Other deltas

| | Run 49074785241 (prev) | Run 49079553412 (current) |
|---|---|---|
| Overall | failure | failure |
| official job | failure (1 official test failed), 243/244 = 99.6%, 14 pending | success, 253/253 = 100.0%, 14 pending |
| cargo-test job | cancelled at 30m (spawn_terminal hang), 729 tests in binary | completed in 2m01s, 786 tests, 783 passed / 1 failed / 2 ignored |
| `grep_finds_text_and_skips_target` | `... ok` (06:05:54Z) | `... FAILED` — sole current cargo-test failure |

Caveat: "fixed" here means absent in this single run. The hang is convincingly gone (test passes instantly, job completes), and the ECONNRESET test passes; a single green run cannot prove a flake never recurs.

## Bottom line

Run 49079553412 is red only because of cargo-test: 783/786 passed with the sole failure `tools::tests::grep_finds_text_and_skips_target` (missing truncation notice at `src/tools.rs:3077`). The official job is green at 253/253 active + 14 pending (100.0%, one active test more than the expected 252), the README bot commit `bc6c528` was created and pushed, and both previous failures — the `pty_ws` spawn_terminal hang and the `client_mcp_server_shutdown` ECONNRESET — did not recur.

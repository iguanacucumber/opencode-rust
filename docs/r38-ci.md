# Round 38-1 CI confirmation — run 49124813515

Method: `gh run watch 49124813515 --exit-status` only (no local cargo
builds). Watch exited `1` because the workflow conclusion is `failure`.
No code edits in this round.

## Run

| Field | Value |
|---|---|
| Run | [49124813515](https://github.com/iguanacucumber/opencode-rust/actions/runs/49124813515) |
| Title | `feat(parity): tunnel plugin rpc, defect legs, path encoding` |
| Event / branch | `push` / `main` |
| Head SHA | `b1e3d273cdfabe6afdf14f812ceaa855d986e9af` (`b1e3d27`) |
| Created | `2026-12-13T14:59:29Z` |
| Updated (completed) | `2026-12-13T15:02:41Z` |
| Wall duration | 3m12s |
| Conclusion | `failure` |

## Jobs and durations

| Job | ID | Window (UTC) | Duration | Conclusion |
|---|---|---:|---:|---|
| `official` | 151114082693 | 14:59:32–15:01:19 | 1m47s | `failure` |
| `cargo-test` | 151114083014 | 14:59:31–15:02:41 | 3m10s | `success` |

Key steps:

- `official`: “Run official suites and update README pass rate”
  14:59:41–15:01:15 (~1m34s, success); “Commit updated pass rate to
  README” 15:01:15–15:01:17 (success); “Fail if any official test
  failed” 15:01:17 (failure, exit 1).
- `cargo-test`: “Run cargo test” 14:59:51–15:02:38 (2m47s, success) on
  Rust 1.89.0 (MSRV).

Annotation (non-fatal): Node.js 20 deprecation notice for
`actions/checkout@v4` (forced onto Node.js 24) on both jobs.

## cargo-test — green (1012+ unit): CONFIRMED

Unit binary (first `cargo test` binary):

```text
running 1014 tests
test result: ok. 1012 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 5.94s
```

Whole `cargo-test` job, summed over its 17 `test result: ok` lines
(includes integration/official binaries also run by `cargo test`, so
this job total is not additive with the `official` job below):

```text
1351 passed; 0 failed; 12 ignored
```

## Official suite — expected 332/0/10 at 100.0%: NOT CONFIRMED

Actual result in this run: **331 passed / 1 failed / 10 pending =
99.7% (331/332)**, printed by the workflow as
`official pass rate: 99.7% (331/332, 10 pending)`. The sole failing
suite is `official_pty` (71 pass / 1 fail / 0 pending); every other
official suite has 0 failures.

Per-suite results from the `official` job log:

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 55 | 0 | 5 |
| official_experimental | 31 | 0 | 2 |
| official_mcp | 36 | 0 | 3 |
| official_permissions | 8 | 0 | 0 |
| official_providers | 8 | 0 | 0 |
| official_pty | 71 | 1 | 0 |
| official_pty_socket | 12 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 28 | 0 | 0 |
| official_session | 10 | 0 | 0 |
| official_session2 | 38 | 0 | 0 |
| official_session_stream | 7 | 0 | 0 |
| **Total** | **331** | **1** | **10** |

Failure excerpt (from the `official` job log; no secrets present):

```text
test browser_rpc_second_ticket_mints_and_second_upgrade_supersedes_first_4001 ... FAILED

---- browser_rpc_second_ticket_mints_and_second_upgrade_supersedes_first_4001 stdout ----
thread 'browser_rpc_second_ticket_mints_and_second_upgrade_supersedes_first_4001' (3103) panicked at tests/official_pty.rs:3283:86:
supersede close frame

test result: FAILED. 71 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 25.52s
```

Note: the same `tests/official_pty.rs` binary passed in the parallel
`cargo-test` job (`running 72 tests` → `72 passed; 0 failed` in
19.62s, including
`browser_rpc_second_ticket_mints_and_second_upgrade_supersedes_first_4001 ... ok`),
so this failure is isolated to the `official` job’s run of that suite
in this workflow execution. The workflow still concluded `failure`
via the explicit “Fail if any official test failed” step (exit 1).

## README bot commit — committed, block denominator 323→332

The bot step committed and pushed a README-only change:

| Field | Value |
|---|---|
| Commit | `f9965832410a3b9d6f9f7b4ee96c4552667486ad` (`f996583`) |
| Message | `docs: update official test suite pass rate [skip ci]` |
| Author | `github-actions[bot]` |
| Date | `2026-12-13T15:01:15Z` |
| Files | `README.md` only, modified (5 insertions, 5 deletions) |

The bot diff changed:

- headline: `100.0% (323/323 active tests pass, 10 pending)` →
  `99.7% (331/332 active tests pass, 10 pending)`
- `official_experimental`: `30 | 0 | 2` → `31 | 0 | 2`
- `official_pty`: `66 | 0 | 0` → `71 | 1 | 0`
- `official_security`: `26 | 0 | 0` → `28 | 0 | 0`
- total row: `323 | 0 | 10` → `331 | 1 | 10`

So the block denominator did move 323→332 and pending stays 10, but
the numerator is 331, not 332. `[skip ci]` applies, so the bot commit
itself did not trigger a further run.

## Verdict

- `cargo-test`: **green confirmed**; unit binary 1012 passed /
  0 failed / 2 ignored (1014 running), whole job 1351 / 0 / 12.
- Official 332 passed / 0 failed / 10 ignored = 100.0%:
  **not confirmed for this run** — actual 331 / 1 / 10 = 99.7%, with
  `browser_rpc_second_ticket_mints_and_second_upgrade_supersedes_first_4001`
  failing in the `official_pty` suite (`supersede close frame`,
  `tests/official_pty.rs:3283`).
- README bot: **committed** `f996583` updating the block denominator
  323→332, to 99.7% (331/332, 1 fail, 10 pending) — not 100.0%.
- Overall workflow conclusion: `failure` (exit 1 from
  `gh run watch --exit-status`), driven solely by the official-job
  fail gate above; `cargo-test` succeeded.

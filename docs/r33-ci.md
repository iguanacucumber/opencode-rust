# Round 33-1 CI confirmation — run 49115279541

Method: `gh run watch 49115279541 --exit-status` only (no local cargo
builds). Watch completed with workflow conclusion `success`. No code
edits in this round.

## Run

| Field | Value |
|---|---|
| Run | [49115279541](https://github.com/iguanacucumber/opencode-rust/actions/runs/49115279541) |
| Title | `feat(parity): noise link transport, raw-target guard, handoff` |
| Event / branch | `push` / `main` |
| Head SHA | `64152f0537a861bd90d84403727260239dfa1986` (`64152f0`) |
| Created | `2026-12-13T13:26:25Z` |
| Updated (completed) | `2026-12-13T13:29:34Z` |
| Wall duration | 3m9s |
| Conclusion | `success` |

## Jobs and durations

| Job | ID | Window (UTC) | Duration | Conclusion |
|---|---|---:|---:|---|
| `official` | 151084041343 | 13:26:28–13:28:31 | 2m3s | `success` |
| `cargo-test` | 151084041695 | 13:26:28–13:29:34 | 3m6s | `success` |

Key steps:

- `official`: “Run official suites and update README pass rate”
  13:26:37–13:28:23 (1m46s, success); “Commit updated pass rate to
  README” 13:28:23–13:28:24 (success, 1s); “Fail if any official test
  failed” skipped (no official failure to gate on).
- `cargo-test`: “Run cargo test” 13:26:48–13:29:30 (2m42s, success) on
  Rust 1.89.0 (MSRV).

Annotation (non-fatal): Node.js 20 deprecation notice for
`actions/checkout@v4` (forced onto Node.js 24) on both jobs.

## cargo-test — green (970+ unit): CONFIRMED

Unit binary (first `cargo test` binary):

```text
running 972 tests
test result: ok. 970 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 7.71s
```

Whole `cargo-test` job, summed over its 17 `test result: ok` lines
(includes integration/official binaries also run by `cargo test`, so
this job total is not additive with the `official` job below):

```text
1297 passed; 0 failed; 12 ignored
```

## Official suite — 320 passed / 0 failed / 10 ignored = 100.0%: CONFIRMED

The workflow printed:

```text
official pass rate: 100.0% (320/320, 10 pending)
```

Summed over the 15 official suite binaries in the `official` job:

```text
320 passed; 0 failed; 10 ignored
```

Per-suite results (pass / fail / pending):

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| `official_config` | 18 | 0 | 0 |
| `official_events` | 55 | 0 | 5 |
| `official_experimental` | 28 | 0 | 2 |
| `official_mcp` | 35 | 0 | 3 |
| `official_permissions` | 8 | 0 | 0 |
| `official_providers` | 8 | 0 | 0 |
| `official_pty` | 66 | 0 | 0 |
| `official_pty_socket` | 12 | 0 | 0 |
| `official_r10` | 3 | 0 | 0 |
| `official_r10b` | 4 | 0 | 0 |
| `official_r10c` | 2 | 0 | 0 |
| `official_security` | 26 | 0 | 0 |
| `official_session` | 10 | 0 | 0 |
| `official_session2` | 38 | 0 | 0 |
| `official_session_stream` | 7 | 0 | 0 |
| **Total** | **320** | **0** | **10** |

No failure excerpt: every official suite concluded `ok`, the
fail-gate step was skipped, and the job concluded `success`.

## README bot commit — committed, block 315 → 320 denominator

The bot step committed and pushed a README-only change on top of the
run head:

| Field | Value |
|---|---|
| Commit | `0f8b283a01a9495ef0ad1c97912c24c60dae1f9a` (`0f8b283`) |
| Parent | `64152f0537a861bd90d84403727260239dfa1986` (`64152f0`, run head) |
| Message | `docs: update official test suite pass rate [skip ci]` |
| Author / committer | `github-actions[bot]` |
| Date | `2026-12-13T13:28:23Z` |
| Files | `README.md` only, modified (5 insertions, 5 deletions) |

The bot diff changed the official-tests block from its previous
99.7% state (set by the round-32 run) to 100.0%:

- headline: `99.7% (314/315 active tests pass, 10 pending)` →
  `100.0% (320/320 active tests pass, 10 pending)`
- `official_experimental`: `27 | 0 | 2` → `28 | 0 | 2`
- `official_pty`: `63 | 1 | 0` → `66 | 0 | 0`
- `official_security`: `24 | 0 | 0` → `26 | 0 | 0`
- total row: `314 | 1 | 10` → `320 | 0 | 10`

Pending remains 10. `[skip ci]` applies, so the bot commit itself did
not trigger a further run.

## Verdict

- `cargo-test`: **green confirmed** on MSRV 1.89.0; unit binary
  970 passed / 0 failed / 2 ignored (972 running), whole job
  1297 passed / 0 failed / 12 ignored over 17 binaries.
- Official 320 passed / 0 failed / 10 ignored = 100.0%:
  **confirmed** (`official pass rate: 100.0% (320/320, 10 pending)`).
- README bot: **committed** `0f8b283` updating the block denominator
  315 → 320 and headline 99.7% → 100.0% (314/315 → 320/320,
  10 pending unchanged).
- Overall workflow conclusion: `success` (both jobs green;
  `official` 2m3s, `cargo-test` 3m6s, wall 3m9s).

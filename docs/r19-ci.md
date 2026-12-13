# R19-M20 — CI verification for bd8760d (remote-access policy, cookies, ticket fix)

Round 19 subagent M20. **Owns only this file.** Docs-only: no code, workflow, or
test edits. Repo: `iguanacucumber/opencode-rust` (private); all status data read
with the authenticated `gh` CLI on **2026-12-13 ~06:36–06:55 UTC**.

Subject commit: `bd8760d8613835c40eef3a3cf1536a6440664373` (`bd8760d`,
"feat(auth): remote-access policy, session cookies, ticket fix"), the rebased
form of `0fe41cf`, pushed to `main`. Workflow file unchanged since `7ae1ce6`
(`git diff 7ae1ce6 bd8760d -- .github/workflows/` is empty).

Run: [Official test suite #49077514522](https://github.com/iguanacucumber/opencode-rust/actions/runs/49077514522)
· created 06:36:36Z · completed 06:39:17Z · **run conclusion `cancelled`**
(one of its two jobs was cancelled).

## 1. Result

| Job | Job id | Toolchain | Conclusion | Job duration |
| --- | --- | --- | --- | --- |
| `official` | 150964814466 | stable `1.100.1` | **success** | 1m43s (06:36:38 → 06:38:21) |
| `cargo-test` | 150964814201 | MSRV `1.89.0` | **cancelled** (not timeout, not compile error) | 2m38s (06:36:38 → 06:39:16) |

- **Rust 1.89.0: confirmed.** The MSRV job installs and runs
  `rustc 1.89.0 (29483883e 2025-08-04)` (release 1.89.0, LLVM 20.1.7).
- **New deps `hmac`/`sha2`: confirmed compiling on 1.89.0.** The job downloaded
  `hmac v0.12.1` and `sha2 v0.10.9`, compiled both, and finished the test
  profile at 06:38:32 (the `Finished` line reports 1m 38s). `Cargo.toml` in
  `bd8760d` adds both as direct deps (`hmac = "0.12"`, `sha2 = "0.10"`); both
  are new lock entries (`hmac 0.12.1`, `sha2 0.10.9`), and `digest 0.10.7`
  gains `subtle`.
- **cargo-test did not pass.** One unit test failed
  (`tools::tests::grep_finds_text_and_skips_target`, 06:38:38Z), and the job was
  cancelled externally at 06:39:13Z before the harness printed its failure
  summary. So the MSRV *compile* leg is green; the MSRV *test* leg is **not**
  confirmed green.
- **official: green.** 245/245 active official tests passed (14 pending), README
  pass rate updated to 100.0%, bot commit `ee85f9a` pushed.

Both jobs ran on `ubuntu-latest` = `ubuntu-26.04` (image 20261129.15.1,
runner 2.338.2). `actions/checkout@v4` emits a Node-20-deprecation warning
(forced onto Node 24); warning only.

## 2. `cargo-test` (MSRV 1.89.0)

Job: [150964814201](https://github.com/iguanacucumber/opencode-rust/actions/runs/49077514522/job/150964814201)

| Step | Window (UTC) | Duration |
| --- | --- | --- |
| checkout | 06:36:41 → 06:36:43 | 2s |
| Install Rust 1.89.0 | 06:36:43 → 06:36:52 | 9s |
| Cache cargo | 06:36:52 → 06:36:53 | 1s (cold) |
| Run `cargo test --locked` | 06:36:53 → 06:39:13 | 2m20s (cancelled) |
| Post Cache cargo | — | **skipped** (cancelled) |
| Complete job | 06:39:13 → 06:39:16 | 3s |

Toolchain evidence:

```text
2026-12-13T06:36:52.1126450Z   1.89.0-x86_64-unknown-linux-gnu installed - rustc 1.89.0 (29483883e 2025-08-04)
2026-12-13T06:36:52.3338508Z release: 1.89.0
2026-12-13T06:36:52.3339013Z LLVM version: 20.1.7
```

Cache: **cold**.

```text
2026-12-13T06:36:53.3004660Z No cache found.
```

Restore-key prefix: `v0-rust-cargo-test-cargo-test-Linux-x64-07a41762`. Because
the job was cancelled, `Swatinem/rust-cache`'s post step was skipped
(`save-if: true` never runs on a cancelled job), so this run did **not** save a
cache either. The next `cargo-test` attempt starts cold again.

New deps (from the `cargo test --locked` log of this run):

```text
06:36:54.4420345Z   Downloaded hmac v0.12.1
06:36:54.7735036Z   Downloaded sha2 v0.10.9
06:37:56.3594880Z   Compiling sha2 v0.10.9
06:37:56.7034891Z   Compiling hmac v0.12.1
06:38:32.0021123Z    Finished `test` profile [unoptimized] target(s) in 1m 38s
06:38:32.0533594Z running 753 tests
```

Failure observed before cancellation:

```text
2026-12-13T06:38:38.3429435Z test tools::tests::grep_finds_text_and_skips_target ... FAILED
```

No assertion text exists in the log: `cargo test` prints the per-test panic
detail only after the whole binary finishes, and the job was cancelled before
that. All other reported tests up to that point were `... ok`.

Cancellation analysis (as opposed to the previous run's 30-minute timeout):

```text
2026-12-13T06:39:13.1866239Z ##[error]The operation was canceled.
```

- The job had run 2m35s of its `timeout-minutes: 30`; the timeout could not
  fire before 07:06:38Z. So this was an **explicit cancel**, not a timeout.
- No newer run existed in the `official-tests-refs/heads/main` concurrency
  group: the Actions API reports exactly **one** run created in
  06:30–06:50Z (this one, `49077514522`), and the bot commit `ee85f9a`
  (`[skip ci]`) produced `total_count = 0` runs. Concurrency cancellation is
  therefore ruled out. Treat it as a manual/API cancel.
- Cleanup terminated an orphan `script` child (pid 5183), i.e. PTY-test
  processes were still alive when the job was killed.

Local sanity check on a clean export of `bd8760d` (`git archive`, separate
target dir) **passes** the failing test, so it is not a deterministic local
reproduction:

```text
$ git archive bd8760d | tar -x -C /tmp/opencode/r19-src
$ cd /tmp/opencode/r19-src && CARGO_TARGET_DIR=/tmp/opencode/r19-target \
    cargo test --locked tools::tests::grep_finds_text_and_skips_target
cargo test: 1 passed, 1018 filtered out (14 suites, 0.02s)
```

(local: `rustc 1.100.0`, `ripgrep 16.0.0`). The CI failure is either
runner-environment specific (e.g. `rg` presence/behavior) or an inter-test
race; the run was cancelled before it could be characterized further.

## 3. `official` job

Job: [150964814466](https://github.com/iguanacucumber/opencode-rust/actions/runs/49077514522/job/150964814466)

| Step | Window (UTC) | Duration |
| --- | --- | --- |
| Install Rust (stable 1.100.1) | 06:36:43 | < 1s (preinstalled) |
| Cache cargo | 06:36:43 → 06:36:48 | 5s (warm, partial) |
| Run official suites + README | 06:36:48 → 06:38:12 | 84s |
| Commit README | 06:38:12 → 06:38:13 | 1s |
| `Fail if any official test failed` | — | **skipped** (exit_code = 0) |
| Post Cache cargo | 06:38:13 → 06:38:19 | 6s (save) |

Toolchain: `dtolnay/rust-toolchain@stable` → `rustc 1.100.1 (20ddd0171
2026-11-25)`. The official job still does **not** exercise the 1.89.0 MSRV;
that is what `cargo-test` is for. (The README claims "Requires Rust 1.89+";
the MSRV leg is the only place that claim is tested.)

Cache: **warm, restore-key hit (partial match)** — the lockfile hash changed
with the new deps, so the exact key missed but the prefix restored:

```text
06:36:45.1654206Z Cache hit for restore-key: v0-rust-official-Linux-x64-0c0b627b-2b4ad0c1
06:36:47.1234702Z Cache Size: ~148 MB (155445209 B)
06:36:48.1421718Z Cache restored successfully
06:36:48.1483286Z Restored from cache key "v0-rust-official-Linux-x64-0c0b627b-2b4ad0c1" full match: false.
```

The post step saved the new key `v0-rust-official-Linux-x64-0c0b627b-1b4f8679`
(159,073,619 B) at 06:38:18Z, so the next run should get a full match.

Suites (active pass / pending, from the log and the README table):

| Suite | Pass | Pending | Suite wall time |
| --- | ---: | ---: | --- |
| official_config | 15 | 0 | 1.64s |
| official_events | 41 | 7 | 50.42s |
| official_experimental | 20 | 4 | 2.53s |
| official_mcp | 31 | 3 | 3.38s |
| official_providers | 8 | 0 | 0.96s |
| official_pty | 52 | 0 | 13.43s |
| official_r10 | 3 | 0 | 0.38s |
| official_r10b | 4 | 0 | 0.43s |
| official_r10c | 2 | 0 | 0.23s |
| official_security | 22 | 0 | 2.42s |
| official_session | 10 | 0 | 1.29s |
| official_session2 | 37 | 0 | 4.99s |
| **Total** | **245** | **14** | — |

Suites run two at a time (`scripts/official-pass-rate.sh`), so the 84s step is
build + the two-worker wall clock, not the sum of the per-suite times (sum
≈ 82s; `official_events` alone accounts for 50s of wall clock).

Result line:

```text
06:38:12.2405707Z README updated
06:38:12.2435466Z official pass rate: 100.0% (245/245, 14 pending)
```

### README bot commit

Step output:

```text
[main ee85f9a] docs: update official test suite pass rate [skip ci]
 1 file changed, 4 insertions(+), 4 deletions(-)
   bd8760d..ee85f9a  main -> main
```

Commit `ee85f9a` (`github-actions[bot]`, 06:38:12Z) updates the marked
`<!-- OFFICIAL-TESTS:START --> ... <!-- OFFICIAL-TESTS:END -->` section:

- Overall **99.6% (243/244)** → **100.0% (245/245)**, 14 pending.
- `official_mcp` **30 pass / 1 fail** → **31 pass / 0 fail** (the
  `client_mcp_server_shutdown_while_attached` close/send race from the previous
  run is gone).
- `official_experimental` **19** → **20** active tests.
- Totals row **243 / 1 / 14** → **245 / 0 / 14**.

The `[skip ci]` commit created no workflow run (`head_sha=ee85f9a` →
`total_count: 0`), so `origin/main` advanced to `ee85f9a` while this run's
result still belongs to `bd8760d`.

## 4. Cache cold/warm summary

| Key | This run | Next run |
| --- | --- | --- |
| `cargo-test` (`...-07a41762`) | **cold** — "No cache found."; no save on cancel | cold again (nothing saved by either attempt) |
| `official` (`...-0c0b627b`) | **warm** — restore-key `...-2b4ad0c1`, full match false; saved `...-1b4f8679` | full match on `...-1b4f8679` unless `Cargo.lock` changes again |

Consequence: every `cargo-test` attempt so far (this run and `7ae1ce6`) has
paid the full cold compile (~1m07s–1m38s). The `cargo-test` cache key has never
been written because both attempts were cancelled before the post step.

## 5. Previous run (`7ae1ce6`) — context

Run [49074785241](https://github.com/iguanacucumber/opencode-rust/actions/runs/49074785241)
· 06:04:27 → 06:34:44Z · failure.

- `official`: 243/244 (99.6%), failed `official_mcp`
  `client_mcp_server_shutdown_while_attached`:
  `panicked at tests/official_mcp.rs:1106:51: ws send frame failed: Connection
  reset by peer (os error 104)` → `test result: FAILED. 30 passed; 1 failed; 3
  ignored`. The README bot still committed **`a44f72a`** (+3/−3) via
  `if: always()`, then the final gate step failed the job.
- `cargo-test`: cold (`No cache found.`), compiled 141 crates in 1m07s on
  1.89.0, started 729 unit tests at 06:05:48Z, then hung:
  `test pty_ws::spawn_terminal_tests::spawn_terminal_empty_cmd_spawns_default_shell has been running for over 60 seconds`
  and was killed by the 30-minute job timeout at 06:34:44Z (30m15s).
  Cache not saved.
- That pty hang is what motivated the follow-up `fix(ci): de-flake pty tests
  and bound close handshake` work (commit `d2e5884` exists locally at audit
  time, unpushed, so it has no CI result here).

The `bd8760d` official leg is therefore a strict improvement over `7ae1ce6`
(mcp fixed, experimental +1, 245/245). The `cargo-test` leg is still not green,
but for a different reason (a unit-test failure + external cancel, not a hang
and not a 1.89.0 compile error).

## 6. Re-check commands

```bash
# run/job state (no logs until the whole run completes)
gh run view 49077514522 --json status,conclusion,jobs
gh api repos/iguanacucumber/opencode-rust/actions/runs/49077514522/jobs \
  --jq '.jobs[] | {name,conclusion,started_at,completed_at}'

# job logs
gh run view 49077514522 --log --job 150964814201   # cargo-test
gh run view 49077514522 --log --job 150964814466   # official

# cache state
gh api 'repos/iguanacucumber/opencode-rust/actions/caches?per_page=100' \
  --jq '.actions_caches[] | "\(.key) \(.created_at) \(.size_in_bytes)"'

# new runs (including any follow-up push)
gh run list --limit 5 --json databaseId,headSha,status,conclusion,createdAt
```

Notes for re-checking:

- `gh run view --log` returns `run ... is still in progress` until **every**
  job in the run finishes; use the per-job `gh api .../jobs` view while
  waiting.
- A cancelled run leaves no `test result:` summary and no cache save, so
  absence of both is expected here, not a silent pass.
- To confirm the MSRV leg alone on a fresh push: `cargo-test` is the only job
  running `cargo test --locked` on `1.89.0`; the `official` job is stable-only.

## 7. Open items (no code changed here)

1. `cargo-test` still needs a green run on `bd8760d` (or its successor). The
   failing test passes locally on `rg 16.0.0`; reproduce on the runner image
   or gate/repair it.
2. The run was cancelled by an actor, not by CI. If that was accidental, a
   re-run of job `150964814201` is enough; no new commit is required.
3. `docs/CI.md` (Round 5) still describes a single-job workflow; it predates
   the `cargo-test` job added in `7ae1ce6`. Not edited by this subagent.
4. `cargo-test` has never saved its cache. Once a run completes (even
   failing), the post step will save and the next attempt should compile
   faster than the current 1m38s cold build.

No secrets are reproduced in this document; log excerpts are limited to
timestamps, suite/test names, toolchain versions, and cache keys.

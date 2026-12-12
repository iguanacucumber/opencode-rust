# CI — official test suite workflow

Round 5 subagent 20/24 (docs only). Sources read in repo:

- `.github/workflows/official-tests.yml` — the only workflow in `.github/workflows/`
  (name: `Official test suite`)
- `scripts/official-pass-rate.sh` — runs the suites, computes the rate, rewrites
  the marked section of `README.md`
- `README.md` markers `<!-- OFFICIAL-TESTS:START -->` / `<!-- OFFICIAL-TESTS:END -->`
- Live statuses: `gh run list` (read-only), checked `2026-12-12T17:09:50Z` — see
  §Last runs. PR/manual-dispatch behavior below is derived from the YAML; no such
  run existed in the checked history.

## Trigger and job shape

```yaml
on:
  push:
    branches: [main]
  pull_request:
  workflow_dispatch:
```

- **Push to `main` only** (other branches do not trigger on push), **all pull
  requests**, and **manual `workflow_dispatch`**.
- One job, `official`, on `ubuntu-latest`, `timeout-minutes: 30`:
  `actions/checkout@v4` → `dtolnay/rust-toolchain@stable` →
  `Swatinem/rust-cache@v2` → run script (`CARGO_BUILD_JOBS=2`,
  `continue-on-error: true`, step id `run`) → conditional README commit →
  conditional fail step.
- Concurrency: group `official-tests-${{ github.ref }}` with
  `cancel-in-progress: true`. A newer push/PR update on the same ref cancels the
  older still-running run.

## Permissions

Top-level `permissions: contents: write` — and nothing else. The only write the
workflow ever attempts is the bot `git push` of the updated `README.md` (below),
so the write permission **only matters on a push to `main`**. On pull requests
(fork PR tokens are read-only anyway) and on manual dispatches no push is
attempted, so the permission goes unused there.

## Bot commit and loop avoidance

The commit step runs only when **all** of these hold:

```yaml
if: always() && github.event_name == 'push' && github.ref == 'refs/heads/main' && steps.run.outputs.exit_code != ''
```

1. It first checks `git diff --quiet -- README.md`; if the pass-rate section is
   unchanged it exits 0 without committing.
2. Otherwise it commits **only `README.md`** as `github-actions[bot]`
   (`41898282+github-actions[bot]@users.noreply.github.com`) with message
   `docs: update official test suite pass rate [skip ci]` and pushes.

`[skip ci]` in the head-commit message makes GitHub skip workflow runs for that
push, breaking the loop push → run → bot push → run … Observed in local history:
`4bdf360` and `5a84202`, both `docs: update official test suite pass rate [skip ci]`.

## PR and manual-dispatch behavior

- The same suites run and the script still rewrites `README.md` — but only in the
  ephemeral runner workspace, which is discarded. The commit step's
  `event_name == 'push'` condition is false for `pull_request` (and for
  `workflow_dispatch`, even when dispatched on `main`), so **no README commit is
  ever made from a PR or a manual run**.
- The job still fails on red: `continue-on-error: true` on the run step only
  lets later steps execute; the final step
  (`if: steps.run.outputs.exit_code != '0'` → `exit 1`) fails the job if any
  active test failed. PRs therefore gate on the official suites, they just don't
  update the README.

## Pass-rate definition

From `scripts/official-pass-rate.sh`:

- Suites = every `tests/official_*.rs` (currently 9: `official_config`,
  `official_events`, `official_experimental`, `official_mcp`,
  `official_providers`, `official_pty`, `official_security`, `official_session`,
  `official_session2`). Each is run separately:
  `cargo test --test <name>`.
- Per suite, the **last** `test result:` line of the cargo output is parsed for
  libtest's `passed` / `failed` / `ignored` counts. Unparseable/missing counts
  fall back to `passed=0`, `failed=1`, `ignored=0` — a suite that fails to
  compile or never reports therefore counts as a failure and fails the run.
- **Active = passed + failed** (summed over all suites). **Pending = ignored**,
  shown separately and excluded from the denominator.

  ```
  pass rate % = passed / (passed + failed) × 100   (%.1f; 0.0 if active = 0)
  ```

- The README section between the `OFFICIAL-TESTS` markers is replaced wholesale
  (per-suite rows plus a total row); if the markers are absent the section is
  appended. It is the only part of `README.md` this workflow maintains.
- Exit code: `0` iff every active test passed (`status_all=1` if any suite has
  `failed != 0`).
- Consequence: the headline can read 100% while work is still pending. Current
  README snapshot (2026-12-12): **100.0% (75/75 active tests pass, 98 pending)**.
  Always read the pending column alongside the percentage.

## Local reproduction

```sh
cd <repo root>
./scripts/official-pass-rate.sh   # same entry point CI runs (CI chmod +x first)
echo "exit:$?"                    # 0 iff every active test passed
git diff -- README.md             # the section CI would commit
```

Notes: `CARGO_BUILD_JOBS` defaults to `2` in the script; it writes a temp log
(`mktemp`, not cleaned up) and `/tmp/official-section.md`. It **mutates
`README.md`** between the markers — discard with `git checkout -- README.md` if
unwanted. For a single suite: `cargo test --test official_session`
(any `tests/official_*.rs` basename).

## Known limits

- **No real upstream `bun test` shim in CI.** CI runs only the Rust ports
  (`tests/official_*.rs`). Executing the real upstream
  `packages/server/test` suites against the Rust server is heavy — `bun install`
  (1382 packages), a patched sparse checkout, and a long-lived Rust server
  fixture — and is done manually/locally; see
  [`docs/upstream-shim.md`](upstream-shim.md) for the shim, its patches, and the
  real A-class results.
- **Failure-path caveat (as written).** The workflow captures the result with
  `echo "exit_code=$?" >> "$GITHUB_OUTPUT"` immediately after the script; under
  Actions' default `bash -e` shell that line is unreachable when the script
  exits non-zero, so `exit_code` is empty, the commit step's
  `exit_code != ''` guard is false, and on a red `main` push the README update
  is likely **not** committed despite the final step's message saying it was
  ("README pass rate was still updated when on main"). The job still fails
  either way (empty `!= '0'`). No red run exists yet to confirm — all checked
  runs are green (§Last runs). Fixing this needs a workflow change (capture via
  `||` instead), out of scope for this doc.
- Single OS/toolchain (`ubuntu-latest`, stable Rust) — no matrix; 30-minute
  timeout; same-ref runs cancel each other.
- Counting is `sed` parsing of libtest's summary line — robust enough for the
  current suites, but tied to that output format (see fallback rule above).
- Only `tests/official_*.rs` suites gate CI; the script never runs a bare
  `cargo test`, so non-official tests are not exercised here. No artifacts are
  uploaded — on PRs the updated section exists only in the step log.

## Last runs (verified)

`gh run list --workflow official-tests.yml --limit 5`, checked
`2026-12-12T17:09:50Z` (read-only API). Only these 3 runs exist — the workflow
was added the same day (`313ab3b feat(official): round-3 A-class fixes + CI
pass-rate on README`). All `completed` / `success`, event `push`, branch `main`;
no `pull_request` or `workflow_dispatch` runs yet.

| Run | Created (UTC) | Updated (UTC) | Conclusion | Trigger commit |
|---|---|---|---|---|
| [49001800592](https://github.com/iguanacucumber/opencode-rust/actions/runs/49001800592) | 2026-12-12T17:07:54Z | 2026-12-12T17:09:02Z | success | `perf(core): cache serialized model list, record release bench` |
| [49001452064](https://github.com/iguanacucumber/opencode-rust/actions/runs/49001452064) | 2026-12-12T17:04:33Z | 2026-12-12T17:05:41Z | success | `feat(official): round-4 parity fixes, real A-class 42/44` |
| [48999782955](https://github.com/iguanacucumber/opencode-rust/actions/runs/48999782955) | 2026-12-12T16:48:17Z | 2026-12-12T16:50:08Z | success | `feat(official): round-3 A-class fixes + CI pass-rate on README` |

Latest run's job (`official`) verified via `gh run view 49001800592`: all steps
`success` except "Fail if any official test failed", correctly `skipped` on a
green run.

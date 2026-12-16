# R89 — Parallel test-binary runner (`scripts/test-parallel.sh`)

Date: 2026-12-16. Base commit `7e37c9e`.

`cargo test` runs test binaries sequentially; at `--test-threads=8` the
R88 full run still summed 164.7s of per-suite time (most suites serialize
their server-spawning tests internally on a SERIAL lock, so extra
threads mostly idle). This adds an opt-in runner that builds once and
executes binaries in parallel lanes:

- `scripts/test-parallel.sh`: `cargo test --locked --tests --no-run`
  (JSON message format → executable list), then runs each binary under
  `xargs -P$TEST_LANES` (default 4) with `--test-threads=$TEST_THREADS`
  (default 2) per binary. `CARGO_BUILD_JOBS` defaults to 8.
- Isolation: each binary gets a private `XDG_CACHE_HOME` under the run
  work dir (`/tmp/opencode/test-parallel.*`); spawned test servers
  inherit it, so the host model cache can neither poison tests (the
  R88 `official_events` failure mode) nor be overwritten by them.
- Port safety: suites use unique fixed ports except the 14226 trio
  (`automation_scheduler`, `job_api`, `reference_api`), which the
  runner executes sequentially after the parallel phase. Verified by
  port audit over `tests/*.rs` (only 14226 duplicates).
- Per-binary logs + `results.txt` timings are kept in the work dir;
  exit is nonzero if any binary fails, with the failing tail printed.

## Verification

- Parallel phase (`/tmp/opencode/test-parallel.zcUnxW`): 26 binaries,
  **1857 passed / 0 failed / 5 ignored**, exit 0; wall 79.4 s, slowest
  `official_events` 57 s, then `official_experimental` 23 s, `official_pty`
  21 s and the bin unit suite 17 s.
- Shared-port sequential trio (`/tmp/opencode/test-parallel.zyxAq6`):
  `automation_scheduler` 3, `job_api` 6, `reference_api` 2 — **11 passed /
  0 failed**, exit 0.
- Combined 1868 passed / 0 failed / 5 ignored matches the R88 sequential
  suite result (`164.7 s` suite-duration sum); the parallel run's
  per-binary durations sum higher but wall time is bounded by the slowest
  suite. First draft of the script had an `xargs` invocation that exited
  127 before launching workers; the exported-function form now in the
  script is the one verified above (prior draft logs in
  `/tmp/opencode/test-parallel.UtZvvV` / `.Zlpo4u` kept for provenance).

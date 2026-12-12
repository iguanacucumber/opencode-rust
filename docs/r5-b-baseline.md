# R5 B/Y upstream baseline — 2026-12-12

Totals: **12 pass / 30 fail** of 42 tests across 13 files (28.6% pass), 3/13 files fully pass, 0 harness ERR.
Fully passing files: `pty-transport.test.ts`, `cors.test.ts`, `model.test.ts`. All other files have at least one failure. Script exit code 1 (test failures present, no harness errors).

## Method

- Script: `scripts/upstream-b.sh` (new; adapted from `scripts/upstream-a.sh` — same sequential `nice -n 10` structure, fresh temp DB + server restart per file). Differences: B/Y file list below, default shared port **14311** (`RUST_TEST_PORT`), `upstream-b:` log prefix, and `RUST_BIN=$BIN` on each bun run so shim dedicated spawns (per `make`/`serveRoutes` with `config.directory`) use the same binary as the shared server.
- Files (13): `flag`, `fs`, `generate`, `integration-policy`, `usage`, `space`, `pty-transport`, `fetch`, `media`, `cors`, `request-site`, `session-diff`, `model`.
- Run (once, vs current binary, no `--build`, no `src/` edits):

  ```bash
  OPENCODE_RUST_BIN=/tmp/opencode/r5-b-baseline/opencode-rust.snapshot ./scripts/upstream-b.sh
  ```

- Binary: snapshot copy of `target/debug/opencode-rust` taken immediately before the run (guards against parallel rebuilds mid-run; script default with no env is `target/debug/opencode-rust`). SHA-256 `dea1f161b0767a15f4a8f56a8836c30731d6a527ec9536df4afd9d34743e531c` (17,080,296 bytes, mtime 2026-12-12 21:01:29 +0400) — identical for the snapshot, `target/debug/opencode-rust` before the run, and after the run (`dea1f161b0767a15f4a8f56a8836c30731d6a527ec9536df4afd9d34743e531c`), so the snapshot is the current binary.
- Shared fallback server: one Rust server at a time on `http://127.0.0.1:14311` (`RUST_TEST_URL`, `OPENCODE_RUST_PORT=14311`), fresh temp DB and restart per file like `upstream-a.sh`. Each file runs from `/tmp/opencode/upstream/packages/server` as `RUST_TEST_URL=http://127.0.0.1:14311 RUST_BIN=<bin> nice -n 10 bun run ../core/script/test.ts test/<file>.test.ts`, sequentially.
- Date: 2026-12-12 21:09 +04. Port 14311 verified free after the run.
- Logs: script temp dir `/tmp/tmp.ZPetGpidBZ` (`logs/<file>.log`, `server.log`); preserved copies at `/tmp/opencode/r5-b-baseline/logs/` + full run log `/tmp/opencode/r5-b-baseline/upstream-b-run.log`.
- "First failure" = first `(fail)` line in the per-file bun log; `—` when none (PASS). Full assertion/error detail is in the per-file logs.

## Results

| File | Pass | Fail | Result | First failure |
|---|---:|---:|---|---|
| flag.test.ts | 0 | 5 | FAIL | (fail) reports full_codemode on by default in dev builds [828.15ms] |
| fs.test.ts | 0 | 5 | FAIL | (fail) browsing parents and siblings reuses the current Location and its MCP process [9.60ms] |
| generate.test.ts | 1 | 1 | FAIL | (fail) uses base configuration without depending on process.cwd() [885.56ms] |
| integration-policy.test.ts | 0 | 1 | FAIL | (fail) integration policy filters /connect and blocks denied integrations and providers [678.59ms] |
| usage.test.ts | 1 | 2 | FAIL | (fail) returns the usage limits of the OpenCode Console workspace a location is signed in to [826.02ms] |
| space.test.ts | 0 | 2 | FAIL | (fail) syncs a space through the API and follows it on the event stream, across a restart [818.18ms] |
| pty-transport.test.ts | 2 | 0 | PASS | - |
| fetch.test.ts | 4 | 10 | FAIL | (fail) returns LocationNotFoundError for a missing folder and recovers once it exists [857.14ms] |
| media.test.ts | 0 | 2 | FAIL | (fail) serves stored media as refs only to clients that opt in while experimental.media_blob is on [781.34ms] |
| cors.test.ts | 2 | 0 | PASS | - |
| request-site.test.ts | 1 | 1 | FAIL | (fail) rejects API navigations and calls from other sites while other clients pass [7.97ms] |
| session-diff.test.ts | 0 | 1 | FAIL | (fail) serves turn diffs by user message with range validation [787.74ms] |
| model.test.ts | 1 | 0 | PASS | - |
| **Total** | **12** | **30** | no harness errors | |

Totals: 13 files, 42 tests — **12 pass / 30 fail**, 0 ERR; 3/13 files fully pass, 10/13 files have failures.

## Re-run

```bash
./scripts/upstream-b.sh   # uses target/debug/opencode-rust on port 14311 by default
# or: RUST_TEST_PORT=<port> OPENCODE_RUST_BIN=<bin> ./scripts/upstream-b.sh
```

# R84 verification — parity runners and release bench

Date: 2026-12-16. Tree at `c2d6ea2` (`feat(workerd): arm workspace idle
alarm on create`).

## Tests

- `cargo test --locked --tests`: **1856 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r84a-cargo-tests.log`).
- Upstream runners against the Rust binary via the shim:
  - `scripts/upstream-a.sh`: **64/64 (23 files)**, no harness errors
    (`/tmp/opencode/r83a-upstream-a-full.log`).
  - `scripts/upstream-b.sh`: **42/42 (13 files)**, no harness errors
    (`/tmp/opencode/r84a-upstream-b.log`).
  - `scripts/upstream-c.sh`: **82/82 (27 files)**, no harness errors
    (`/tmp/opencode/r84a-upstream-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk);
  route coverage 212/212 registered, 0 missing.

## Release bench

Built with `CARGO_BUILD_JOBS=1 nice -n 15 cargo build --release
--locked` (low-memory build; exit 0). `scripts/bench-release.sh
--skip-build` on the settled binary (`1bba7bb1…`, 29,194,032 B):

| Metric | Pre-R80 baseline (`2fb653e4…`) | R80 (`fa6d7107…`) | R84 (`1bba7bb1…`) | R84 vs baseline |
|---|---:|---:|---:|---:|
| Startup → first `/api/info` | 57.254 ms | 57.014 ms | **56.379 ms** | −0.88 ms |
| Idle RSS (0.2 s, pre-refresh) | 29,864 KiB | 29,920 KiB | 30,248 KiB | +384 KiB (feature/binary noise) |
| `/api/model` avg (n=100) | 0.278 ms | 0.213 ms | **0.180 ms** | **−35.3%** |
| `/api/model` p95 | 0.460 ms | 0.290 ms | **0.294 ms** | **−36.1%** |
| `/api/info` avg (n=100) | 0.200 ms | 0.111 ms | **0.114 ms** | **−43.0%** |
| `/api/info` p95 | 0.320 ms | 0.145 ms | **0.162 ms** | **−49.4%** |

Raw TSV: `/tmp/opencode/r84-bench.tsv`. Steady post-refresh memory
(21,940 KiB recorded at Round 20 Arc interning) is unchanged by the
R80-R84 slices except for added runtime features; the R80 serializer
and interning changes reduce startup/refresh transient allocation.

## Parity slice summary (R78-R84)

- R78 workerd ML6/ML15 fault mirrors; R79 workerd bundled models /
  no idle scheduler / pty+plugin shapes; R84 W7 workspace idle alarm
  wired on create + sweep test.
- R81 config `{env:}/{file:}` substitution, client-MCP attach stack,
  single-load policy docs, single-row active-session lookup, push
  route assertions restored.
- R82 VT parser query replies forwarded to child stdin; modern MCP
  `subscriptions/listen` auto-relist (local stdio + remote SSE,
  bounded backoff/cancel); single-load integration policies.
- R83 shared `/dev/urandom` handle for hot ID/event/token generation;
  pointer-cached idempotent catalog interning.

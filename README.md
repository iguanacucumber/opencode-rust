# opencode-rust

Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server (v2.6.6): one native binary, OpenCode V2 HTTP API, no Bun/Node. Not affiliated with Anomaly/OpenCode.

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) ![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)

## Quick start

Requires Rust 1.91+.

```sh
cargo build --release
./target/release/opencode-rust --port 4096
curl -s localhost:4096/api/info
```

Provider keys: `OPENCODE_API_KEY` (OpenCode Go), `OPENROUTER_API_KEY`.

Config env (defaults): `OPENCODE_RUST_PORT=4096` (env wins over `--port`), `OPENCODE_RUST_HOST=127.0.0.1`, `OPENCODE_RUST_DIRECTORY`=cwd, `OPENCODE_RUST_DB=$XDG_DATA_HOME/opencode-rust/opencode-rust.db`, `OPENCODE_RUST_PASSWORD` (Basic `opencode:<pw>` on `/api/*`), `OPENCODE_RUST_MAX_STEPS=50`.

## Status

Parity target: OpenCode v2.6.6. 212/212 V2 spec operations registered; behavioral parity incomplete — 0 ported tests pending, 7 upstream files NOT-RUN, some upstream-runner legs shim-assisted. Details: [docs/UPSTREAM-TESTS.md](docs/UPSTREAM-TESTS.md), `scripts/official-full.sh`, [docs/PORTING.md](docs/PORTING.md).

<!-- BENCH:START -->
### CI release benchmark (auto-updated)

_Auto-updated by CI (`bench` job, `scripts/bench-release.sh` + `scripts/bench-workload.py`) on 2026-12-21 — commit `2a5c907`, binary sha256 `981418a48b27…`, host Linux x86_64 (2 CPUs). CI runners vary; treat as a trend signal, not comparable to the local measurements above._

| Metric | CI release bench |
|---|---:|
| Cold startup → first `/api/info` (50 ms poll) | 72.8 ms |
| Idle RSS (ready + 0.2 s, pre-refresh) | 26.2 MiB (26872 KiB) |
| `/api/model` latency (n=100, sequential curl) | 0.446 ms avg (p95 0.458) |
| `/api/info` latency (n=100, sequential curl) | 0.183 ms avg (p95 0.204) |
| Binary size | 33.6 MiB (35,277,584 B) |
| Long-context workload (200K ctx, 8 × 256 KiB images, 8 parallel subagents, skill `bench` + plugin `bench-plugin` + MCP `benchmcp`) | 199,972 ctx tokens, 8/8 concurrent subagents, 1363.5 ms wall |
| Long-context workload RAM | 70.3 MiB peak (VmHWM 71984 KiB), 33.7 MiB final (VmRSS 34552 KiB) |
| Long-context workload CPU | 970.0 ms (420.0 user + 550.0 sys), 71.1% of wall |
<!-- BENCH:END -->

<!-- OFFICIAL-TESTS:START -->
### Official test suite pass rate: **100.0%** (441/441 active tests pass, 0 pending)

_Auto-updated by CI (`official-tests` workflow) on 2026-12-22. Suites port upstream `packages/server/test` (v2.5.1) black-box; real upstream `bun test` A-class results are in `docs/upstream-shim.md`._

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 82 | 0 | 0 |
| official_experimental | 69 | 0 | 0 |
| official_mcp | 43 | 0 | 0 |
| official_permissions | 16 | 0 | 0 |
| official_providers | 9 | 0 | 0 |
| official_pty | 80 | 0 | 0 |
| official_pty_socket | 15 | 0 | 0 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 35 | 0 | 0 |
| official_session | 11 | 0 | 0 |
| official_session2 | 40 | 0 | 0 |
| official_session_stream | 14 | 0 | 0 |
| **Total** | **441** | **0** | **0** |
<!-- OFFICIAL-TESTS:END -->

## Performance

Local measurements, 2026-12-13, one Linux x86_64 machine (release build) vs TypeScript server v2.5.1:

| Metric | opencode-rust | TypeScript server |
|---|---|---|
| Cold startup → first `/api/info` | **23 ms** tight-poll (61 ms at 50 ms poll) | 118–172 ms |
| Steady idle RSS | **26.4 MiB** (15.6 MiB pre-refresh) | ~136 MiB cold; ~314 MiB after first authenticated `/api/model` |
| `/api/info` latency (n=100 sequential curl) | **0.147 ms avg** | 0.62 ms authenticated |
| Binary size | ~24–27 MiB single file | 262 MiB |

CI numbers (auto-updated, runner hardware varies) are in the benchmark block above. Methodology/caveats: [docs/PERF.md](docs/PERF.md); reproduce with `scripts/bench-release.sh`.

## Features

Providers (Go, OpenRouter, OpenAI-compatible, Vertex, Bedrock); sessions/tools with SQLite persistence; PTY; Space sync; Machine links (Noise XX over WS/QUIC/Iroh); artifacts; automation scheduler; blob/media store; MCP (stdio + remote HTTP); embedded QuickJS plugin host (local packages only, bounded Effect emulation).

Limitations: plugin host bounded/no OS sandbox (`docs/r47-waivers-final.md`); `OPENCODE_RUST_PROFILE=workerd` is a Rust substrate, not a JS isolate; live provider/voice/video paths are manual, never CI.

## Development

```sh
cargo test --locked                    # all suites
scripts/official-pass-rate.sh          # official suites; updates table above
python3 scripts/route-coverage.py      # docs/route-coverage.md
scripts/bench-release.sh               # startup/RSS/latency bench
```

License: MIT ([LICENSE](LICENSE)).

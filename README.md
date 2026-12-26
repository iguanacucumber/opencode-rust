# opencode-rust

Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server (v2.6.7): one native binary, OpenCode V2 HTTP API, no Bun/Node. Not affiliated with Anomaly/OpenCode.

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

Parity target: OpenCode v2.6.7. 214/214 V2 spec operations registered; behavioral parity incomplete — 0 ported tests pending, 7 upstream files NOT-RUN, some upstream-runner legs shim-assisted. Details: [docs/UPSTREAM-TESTS.md](docs/UPSTREAM-TESTS.md), `scripts/official-full.sh`, [docs/PORTING.md](docs/PORTING.md).

<!-- OFFICIAL-TESTS:START -->
### Official test suite pass rate: **100.0%** (439/439 active tests pass, 0 pending)

_Auto-updated by CI (`official-tests` workflow) on 2026-12-26. Suites port upstream `packages/server/test` (v2.5.1) black-box; real upstream `bun test` A-class results are in `docs/upstream-shim.md`._

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 82 | 0 | 0 |
| official_experimental | 67 | 0 | 0 |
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
| **Total** | **439** | **0** | **0** |
<!-- OFFICIAL-TESTS:END -->

## Performance

Measured 2026-12-26 on Linux x86_64 (AMD Ryzen 7 7840HS, 16 logical CPUs): median of 5 fresh launches, 100 sequential requests per latency sample, isolated empty data dirs, no network, Basic auth on both. Official binary: `opencode v2.6.7`.

| Metric | opencode-rust | official OpenCode (v2.6.7) |
|---|---:|---:|
| Cold startup → first `/api/info` 200 | **5.5 ms** | 160.5 ms |
| Idle RSS (ready + 0.2 s) | **21.0 MiB** (21,500 KiB) | 141.9 MiB (145,312 KiB) |
| RSS after warming `/api/model` | **21.2 MiB** (21,756 KiB) | 297.6 MiB (304,724 KiB) |
| `/api/info` latency (avg / p95) | **0.080 / 0.127 ms** | 1.932 / 5.126 ms |
| `/api/model` latency (avg / p95) | **0.099 / 0.158 ms** | 1.626 / 2.360 ms |
| Binary size | **34.0 MiB** (35,653,600 B) | 258.7 MiB (271,288,496 B) |
| Long-context workload wall (200K ctx, 8 × 256 KiB images, 8 parallel subagents; median of 3) | **358.8 ms** | 1,383.3 ms |
| Long-context workload peak RSS | **46.2 MiB** (47,348 KiB) | 547.9 MiB (561,040 KiB) |
| Long-context workload final RSS | **43.7 MiB** (44,720 KiB) | 518.0 MiB (530,420 KiB) |
| Long-context workload CPU | **80.0 ms** (50.0 user + 30.0 sys) | 2,370.0 ms (2,220.0 user + 150.0 sys) |

Startup is spawn → first authenticated `/api/info` 200 (5 ms poll); latency is client-observed wall time for new loopback connections; RSS is `/proc/<pid>/status` `VmRSS`. Long-context workload loads a project skill, local plugin, and local MCP server; measured context is 199,972 (Rust) vs 206,541 (official) tokens, with 8/8 concurrent subagents on both. Reproduce with `python3 scripts/bench-compare.py --official-bin /path/to/opencode`.

## Features

Providers (Go, OpenRouter, OpenAI-compatible, Vertex, Bedrock); sessions/tools with SQLite persistence; PTY; Space sync; Machine links (Noise XX over WS/QUIC/Iroh); artifacts; automation scheduler; blob/media store; MCP (stdio + remote HTTP); embedded QuickJS plugin host (local packages only, bounded Effect emulation).

Limitations: plugin host bounded/no OS sandbox (`docs/r47-waivers-final.md`); `OPENCODE_RUST_PROFILE=workerd` is a Rust substrate, not a JS isolate; live provider/voice/video paths are manual, never CI.

## Development

```sh
cargo test --locked                    # all suites
scripts/official-pass-rate.sh          # official suites; updates table above
python3 scripts/route-coverage.py      # docs/route-coverage.md
python3 scripts/bench-compare.py --official-bin /path/to/opencode  # README bench
```

License: MIT ([LICENSE](LICENSE)).

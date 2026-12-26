# opencode

Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server (v2.6.7): one native binary, OpenCode V2 HTTP API, no Bun/Node. Not affiliated with Anomaly/OpenCode.

> **Back up your official OpenCode TypeScript sessions first.** This server can read, migrate, remove, or otherwise alter your OpenCode session database. Keep a backup of your existing OpenCode data before running it, especially if you point it at the same data directory or database file.

It is designed as a drop-in replacement for the official TypeScript server: use the same `opencode` command name, the same `opencode.json` / `opencode.jsonc` / `.opencode/` config files, and the same `OPENCODE_*` environment variables without editing them.

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) ![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)

## Quick start

Requires Rust 1.91+.

```sh
cargo build --release
install -m 755 target/release/opencode-rust ~/.local/bin/opencode
opencode --port 4096
curl -s localhost:4096/api/info
```

Provider keys: `OPENCODE_API_KEY` (OpenCode Go), `OPENROUTER_API_KEY`.

Config env (defaults): `OPENCODE_PORT=4096` (env wins over `--port`), `OPENCODE_HOST=127.0.0.1`, `OPENCODE_DIRECTORY`=cwd, `OPENCODE_DB=$XDG_DATA_HOME/opencode/opencode.db`, `OPENCODE_PASSWORD` (Basic `opencode:<pw>` on `/api/*`; `OPENCODE_SERVER_PASSWORD` is also accepted), `OPENCODE_MAX_STEPS=50`. The legacy `OPENCODE_RUST_*` names remain accepted as fallbacks.

Config files use the official layout and names (`opencode.json`, `opencode.jsonc`, `.opencode/opencode.json`) with no server-specific rewrites.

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
| Cold startup → first `/api/info` 200 | **6.4 ms** | 153.6 ms |
| Idle RSS (ready + 0.2 s) | **20.9 MiB** (21,372 KiB) | 142.1 MiB (145,532 KiB) |
| RSS after warming `/api/model` | **21.1 MiB** (21,564 KiB) | 289.3 MiB (296,240 KiB) |
| `/api/info` latency (avg / p95) | **0.074 / 0.105 ms** | 1.678 / 4.402 ms |
| `/api/model` latency (avg / p95) | **0.081 / 0.139 ms** | 1.347 / 2.116 ms |
| Binary size | **34.0 MiB** (35,686,496 B) | 258.7 MiB (271,288,496 B) |
| Long-context workload wall (200K ctx, 8 × 256 KiB images, 8 parallel subagents; median of 3) | **232.3 ms** | 1,265.9 ms |
| Long-context workload peak RSS | **48.8 MiB** (49,976 KiB) | 558.7 MiB (572,148 KiB) |
| Long-context workload final RSS | **44.2 MiB** (45,220 KiB) | 535.5 MiB (548,312 KiB) |
| Long-context workload CPU | **70.0 ms** (40.0 user + 30.0 sys) | 2,210.0 ms (2,060.0 user + 150.0 sys) |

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

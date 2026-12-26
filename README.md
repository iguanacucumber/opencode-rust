# opencode

Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server (v2.6.7): a single native binary that implements the OpenCode V2 HTTP API without Bun or Node. Not affiliated with Anomaly/OpenCode.

> **Stop the official OpenCode server and back up your data first.** This server can read, migrate, remove, or otherwise change the OpenCode session database. If you point it at the same data directory or database file, keep a backup copy of that data before running it.

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)](Cargo.toml)

You can use it in place of the official TypeScript server. Install it as `opencode`, keep your `opencode.json`, `opencode.jsonc`, and `.opencode/` config files, and use the `OPENCODE_*` server aliases listed below without changing existing settings. Legacy `OPENCODE_RUST_*` names still work as fallbacks.

## Quick start

From a clone of this repository, you need Rust 1.91+ and a C toolchain (tested on Linux).

Build and install the binary as `opencode`:

```sh
cargo build --release
mkdir -p ~/.local/bin
install -m 755 target/release/opencode-rust ~/.local/bin/opencode
```

This overwrites `~/.local/bin/opencode` if it already exists. Make sure `~/.local/bin` is on your `PATH`, then start the server:

```sh
opencode --port 4096
```

From another terminal, check that it responds:

```sh
curl -s localhost:4096/api/info
```

A 200 response means the server is running. The JSON includes the server `version`, bound `urls`, `pid`, and `capabilities`. Stop the server with Ctrl-C.

For an isolated trial, keep the database and project files away from your real OpenCode data:

```sh
mkdir -p /tmp/opencode-trial/project
OPENCODE_DB=/tmp/opencode-trial/opencode.db OPENCODE_DIRECTORY=/tmp/opencode-trial/project opencode --port 4097
```

The server starts without provider keys. Set them before sending requests that call a provider. Common variables include `OPENCODE_API_KEY` for OpenCode Go and `OPENROUTER_API_KEY` for OpenRouter; other providers use their standard API key variables or entries in `opencode.json`.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `OPENCODE_PORT` | `4096` | Port to listen on. Takes precedence over `--port`. |
| `OPENCODE_HOST` | `127.0.0.1` | Address to bind. |
| `OPENCODE_DIRECTORY` | current directory | Project directory. |
| `OPENCODE_DB` | `$XDG_DATA_HOME/opencode/opencode.db` | SQLite database file. If `XDG_DATA_HOME` is unset, uses `$HOME/.local/share/opencode/opencode.db`. |
| `OPENCODE_PASSWORD` | unset | Basic auth password for `opencode:<pw>` on `/api/*`. `OPENCODE_SERVER_PASSWORD` is also accepted. |
| `OPENCODE_MAX_STEPS` | `50` | Maximum agent steps per run. |
| `OPENCODE_PROFILE` | `default` | Runtime profile: `default` or `workerd` (a Durable Object-style substrate). |

The server reads the `OPENCODE_*` name first and falls back to the older `OPENCODE_RUST_*` name, so existing `OPENCODE_RUST_PORT`, `OPENCODE_RUST_DB`, and similar settings continue to work.

Config files use the official names and layout: `opencode.jsonc` and `opencode.json` in the project directory (and its ancestors), `.opencode/opencode.jsonc` and `.opencode/opencode.json`, and global files in `$XDG_CONFIG_HOME/opencode` (default `~/.config/opencode`). JSONC comments and trailing commas are accepted. Later layers override earlier ones: global files load first, then project files from ancestors down to the project directory, then `.opencode/` files; within a directory, `.jsonc` loads before `.json`.

## Status

Parity target: OpenCode v2.6.7. All 214 V2 spec routes are registered, though full behavioral parity is not claimed: no ported tests are pending, seven upstream test files are not run, and some upstream-runner tests use compatibility shims. The pass-rate suite below ports upstream's v2.5.1 black-box tests, so 100% there does not mean every v2.6.7 behavior is verified. Details: [docs/UPSTREAM-TESTS.md](docs/UPSTREAM-TESTS.md), `scripts/official-full.sh`, and [docs/PORTING.md](docs/PORTING.md).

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

Measured on 2026-12-26 on Linux x86_64 (AMD Ryzen 7 7840HS, 16 logical CPUs). Figures are medians of 5 fresh launches (3 for the long-context workload), with isolated empty data directories, no external network, and Basic auth on both servers; latency figures use 100 sequential requests. The official binary was `opencode v2.6.7`. Lower is better in every row.

| Metric | Rust server | Official TypeScript server (v2.6.7) |
|---|---:|---:|
| Cold startup to first `/api/info` 200 | 6.4 ms | 153.6 ms |
| Idle RSS (ready + 0.2 s) | 20.9 MiB (21,372 KiB) | 142.1 MiB (145,532 KiB) |
| RSS after warming `/api/model` | 21.1 MiB (21,564 KiB) | 289.3 MiB (296,240 KiB) |
| `/api/info` latency (avg / p95) | 0.074 / 0.105 ms | 1.678 / 4.402 ms |
| `/api/model` latency (avg / p95) | 0.081 / 0.139 ms | 1.347 / 2.116 ms |
| Binary size | 34.0 MiB (35,686,496 B) | 258.7 MiB (271,288,496 B) |
| Long-context workload wall time (200K ctx, 8 × 256 KiB images, 8 parallel subagents; median of 3) | 232.3 ms | 1,265.9 ms |
| Long-context workload peak RSS | 48.8 MiB (49,976 KiB) | 558.7 MiB (572,148 KiB) |
| Long-context workload final RSS | 44.2 MiB (45,220 KiB) | 535.5 MiB (548,312 KiB) |
| Long-context workload CPU | 70.0 ms (40.0 user + 30.0 sys) | 2,210.0 ms (2,060.0 user + 150.0 sys) |

Startup runs from spawn to the first authenticated `/api/info` 200 (5 ms poll). Latency is client-observed wall time on new loopback connections; RSS comes from `/proc/<pid>/status` `VmRSS`. The long-context workload loads a project skill, local plugin, and local MCP server; measured context is 199,972 tokens for the Rust server and 206,541 for the official server, with 8 of 8 concurrent subagents on both. Reproduce with `python3 scripts/bench-compare.py --official-bin /path/to/opencode`.

## Features and limitations

Providers: Go, OpenRouter, OpenAI-compatible APIs, Vertex, and Bedrock. Sessions and tools persist in SQLite. The server also implements terminal (PTY) sessions, Space sync, Machine links for remote workers (Noise XX over WebSocket, QUIC, or Iroh), artifact and media storage, scheduled automations, MCP over stdio and remote HTTP, and a QuickJS plugin host for local packages with partial Effect API compatibility.

Known limits: the plugin host runs local packages in QuickJS with memory, stack, and time limits but no OS sandbox ([docs/r47-waivers-final.md](docs/r47-waivers-final.md)); `OPENCODE_PROFILE=workerd` (legacy `OPENCODE_RUST_PROFILE` still works) is a Rust substrate rather than a JavaScript isolate; and live provider, voice, and video paths are checked manually, not in CI.

## Development

Run these commands from the repository root:

```sh
cargo test --locked
cargo clippy --all-targets --locked
scripts/official-pass-rate.sh
python3 scripts/route-coverage.py
python3 scripts/bench-compare.py --official-bin /path/to/opencode
```

License: MIT ([LICENSE](LICENSE)).

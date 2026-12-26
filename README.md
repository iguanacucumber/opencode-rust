# opencode

**A fast, single-binary Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server.** Drop-in replacement for the official TypeScript server: same HTTP API, config files, and `OPENCODE_*` settings. No Bun or Node. Not affiliated with Anomaly/OpenCode.

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)](Cargo.toml)

> **Back up your data first.** Stop the official OpenCode server. Copy your data directory or database before running this server. It can read, migrate, change, or remove the OpenCode session database.

<p align="center">
  <img src="docs/readme-demo.svg" width="820" alt="Terminal demo: opencode starts in 6.4 ms with 20.9 MiB idle RSS and answers /api/info in 0.07 ms. Benchmark bars compare startup, idle memory, binary size, and long-context work against the official server.">
</p>
<p align="center"><i>One command to start. Sub-millisecond responses. Measured against the official TypeScript server v2.6.7.</i></p>

## Quick start

Requires Rust 1.91+ and a C toolchain. Tested on Linux.

Build and install as `opencode`:

```sh
cargo build --release
mkdir -p ~/.local/bin
install -m 755 target/release/opencode-rust ~/.local/bin/opencode
```

The install overwrites an existing `~/.local/bin/opencode`. Make sure `~/.local/bin` is on your `PATH`.

Start the server:

```sh
opencode --port 4096
```

Check it from another terminal:

```sh
curl -s localhost:4096/api/info
```

A 200 response confirms startup. The JSON includes `version`, `urls`, `pid`, and `capabilities`. Press Ctrl-C to stop the server.

For an isolated trial, use a scratch DB and project directory:

```sh
mkdir -p /tmp/opencode-trial/project
OPENCODE_DB=/tmp/opencode-trial/opencode.db OPENCODE_DIRECTORY=/tmp/opencode-trial/project opencode --port 4097
```

The server starts without provider keys. Set them before calling providers. Common keys are `OPENCODE_API_KEY` (OpenCode Go) and `OPENROUTER_API_KEY` (OpenRouter). Other providers use standard API key variables or `opencode.json` entries.

## Highlights

- Drop-in replacement: same `opencode` command, config files, and `OPENCODE_*` settings. Legacy `OPENCODE_RUST_*` names still work.
- Single native binary. No Bun or Node runtime.
- 24× faster startup, 5.4× faster long-context work, and 0.074 ms average `/api/info` latency.
- 6.8× less idle memory and a 7.6× smaller binary.
- Providers, SQLite sessions and tools, PTY, MCP, Space sync, Machine links, artifacts, media, automations, and local QuickJS plugins.

## Benchmarks

Measured on 2026-12-26 on Linux x86_64. CPU: AMD Ryzen 7 7840HS, 16 logical CPUs. Figures are medians.

Most figures use 5 fresh launches; long-context uses 3. Both servers used isolated empty data directories, no external network, and Basic auth. Latency uses 100 sequential requests.

The official binary was `opencode v2.6.7`. Lower is better in every row.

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

Startup runs from spawn to the first authenticated `/api/info` 200. Polling is every 5 ms. Latency is client-observed wall time on new loopback connections. RSS comes from `/proc/<pid>/status` `VmRSS`.

The long-context workload loads a project skill, local plugin, and local MCP server. Measured context is 199,972 tokens for Rust and 206,541 for the official server. Both ran 8 concurrent subagents. Reproduce with `python3 scripts/bench-compare.py --official-bin /path/to/opencode`.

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

The server reads the `OPENCODE_*` name first. It falls back to older `OPENCODE_RUST_*` names. Existing `OPENCODE_RUST_PORT`, `OPENCODE_RUST_DB`, and similar settings still work.

Config files use the official names and layout. Project files are `opencode.jsonc`, `opencode.json`, `.opencode/opencode.jsonc`, and `.opencode/opencode.json`. Global files live in `$XDG_CONFIG_HOME/opencode` (default `~/.config/opencode`). JSONC comments and trailing commas are allowed.

Later layers override earlier ones. Global files load first. Then project files load from ancestors down to the project directory.

Then `.opencode/` files load. Within a directory, `.jsonc` loads before `.json`.

## Status

Parity target: OpenCode v2.6.7. All 214 V2 spec routes are registered. Full behavioral parity is not claimed.

No ported tests are pending. Seven upstream test files are not run. Some upstream-runner tests use compatibility shims.

The pass-rate suite ports upstream v2.5.1 black-box tests. A 100% score there does not verify every v2.6.7 behavior. Details: [docs/UPSTREAM-TESTS.md](docs/UPSTREAM-TESTS.md), `scripts/official-full.sh`, and [docs/PORTING.md](docs/PORTING.md).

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

## Limitations

The plugin host runs local packages in QuickJS. It has memory, stack, and time limits. It has no OS sandbox ([docs/r47-waivers-final.md](docs/r47-waivers-final.md)).

`OPENCODE_PROFILE=workerd` (legacy `OPENCODE_RUST_PROFILE` still works) is a Rust substrate, not a JavaScript isolate. Live provider, voice, and video paths are checked manually, not in CI.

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

# `opencode-rust`

**A fast, single-binary Rust rewrite of the OpenCode server, drop-in replacement.**

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)](Cargo.toml)

> **Back up your OpenCode data first.** Stop the official server. This server can alter or remove the session database.

<p align="center">
  <img src="docs/demo.svg" width="1000" alt="Benchmark comparison of opencode-rust against the official TypeScript server on Bun: 44.8x less user CPU time, 13.3x faster startup, 7.0x less idle RAM, and 10.9x less long-context RAM.">
</p>

## Quick start

Requires Rust 1.91+ and a C toolchain. Tested on Linux.

Build the server:

```sh
cargo build --release
./target/release/opencode-rust
```

Start the server:

```sh
opencode --port 4096
```

## Highlights

- Drop-in replacement: same `opencode` command, config files, and `OPENCODE_*` settings.
- **100% pass rate of the official test suite. 444 / 444 tests.**
- Single native binary. No Bun or Node runtime.
- **13.3× faster** startup and **5.1× faster** long-context work.
- **7.0× less idle memory** and an **8.9× smaller binary**.

## Benchmarks

Measured on 2026-12-30 on Linux x86_64. CPU: AMD Ryzen 7 7840HS, 16 logical CPUs. Figures are medians.

Most figures use 5 fresh launches; long-context uses 3. Both servers used isolated empty data directories, no external network, and Basic auth.

The official TypeScript server was `opencode v2.7.0`, run with Bun. Lower is better in every row.

| Metric | Rust server | Official TypeScript server (v2.7.0, Bun) | Improvement |
|---|---:|---:|---:|
| Cold startup to first `/api/info` 200 | **10.6 ms** | 140.9 ms | **13.3× faster** |
| Idle RSS (ready + 0.2 s) | **20.4 MiB** | 142.2 MiB | **7.0× less** |
| RSS after warming `/api/model` | **20.5 MiB** | 286.2 MiB | **14.0× less** |
| Binary size | **29.6 MiB** | 262.0 MiB | **8.9× smaller** |
| Long-context workload wall time (200K ctx, 8 × 256 KB images, 8 parallel subagents; median of 3) | **214.9 ms** | 1,093.0 ms | **5.1× faster** |
| Long-context workload peak RSS | **46.3 MiB** | 505.0 MiB | **10.9× less** |
| Long-context workload final RSS | **41.9 MiB** | 488.2 MiB | **11.7× less** |
| Long-context workload CPU (user) | **40.0 ms** | 1,790.0 ms | **44.8× less** |

Startup runs from spawn to the first authenticated `/api/info` 200. Polling is every 5 ms. RSS comes from `/proc/<pid>/status` `VmRSS`.

The long-context workload loads a project skill, local plugin, and local MCP server. Measured context is 199,972 tokens for Rust and 205,225 for the official server. Both ran 8 concurrent subagents. Reproduce with `python3 scripts/bench-compare.py --official-bin /path/to/opencode`.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `OPENCODE_PORT` | `4096` | Port to listen on. Takes precedence over `--port`. |
| `OPENCODE_HOST` | `127.0.0.1` | Address to bind. |
| `OPENCODE_DIRECTORY` | current directory | Project directory. |
| `OPENCODE_MAX_STEPS` | `50` | Maximum agent steps per run. |
| `OPENCODE_PROFILE` | `default` | Runtime profile: `default` or `workerd`. |

## Plugin limitations

Local plugins run in QuickJS with memory, stack, and time limits. There is no OS sandbox.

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

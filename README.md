# `opencode-rust`

**A fast, single-binary Rust rewrite of the OpenCode server, drop-in replacement.**

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)](Cargo.toml)

> **Back up your OpenCode data first.** Stop the official server. This server can alter or remove the session database.

<p align="center">
  <img src="docs/demo.svg" width="1000" alt="Benchmark comparison of opencode-rust against the official TypeScript server: 51.5x less user CPU time, 24x faster startup, 6.8x less idle RAM, and 11.4x less long-context RAM.">
</p>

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

## Highlights

- Drop-in replacement: same `opencode` command, config files, and `OPENCODE_*` settings.
- **100% pass rate of the official test suite. 442 / 442 tests.**
- Single native binary. No Bun or Node runtime.
- **24× faster** startup and **5.4× faster** long-context work.
- **6.8× less idle memory** and a **7.6× smaller binary**.

## Benchmarks

Measured on 2026-12-26 on Linux x86_64. CPU: AMD Ryzen 7 7840HS, 16 logical CPUs. Figures are medians.

Most figures use 5 fresh launches; long-context uses 3. Both servers used isolated empty data directories, no external network, and Basic auth.

The official binary was `opencode v2.6.7`. Lower is better in every row.

| Metric | Rust server | Official TypeScript server (v2.6.7) |
|---|---:|---:|
| Cold startup to first `/api/info` 200 | **6.4 ms** | 153.6 ms |
| Idle RSS (ready + 0.2 s) | **20.9 MiB** | 142.1 MiB |
| RSS after warming `/api/model` | **21.1 MiB** | 289.3 MiB |
| Binary size | **34.0 MiB** | 258.7 MiB |
| Long-context workload wall time (200K ctx, 8 × 256 KB images, 8 parallel subagents; median of 3) | **232.3 ms** | 1,265.9 ms |
| Long-context workload peak RSS | **48.8 MiB** | 558.7 MiB |
| Long-context workload final RSS | **44.2 MiB** | 535.5 MiB |
| Long-context workload CPU (user) | **40.0 ms** | 2,060.0 ms |

Startup runs from spawn to the first authenticated `/api/info` 200. Polling is every 5 ms. RSS comes from `/proc/<pid>/status` `VmRSS`.

The long-context workload loads a project skill, local plugin, and local MCP server. Measured context is 199,972 tokens for Rust and 206,541 for the official server. Both ran 8 concurrent subagents. Reproduce with `python3 scripts/bench-compare.py --official-bin /path/to/opencode`.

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

# `opencode-rust`

**A fast, single-binary Rust rewrite of the OpenCode server, drop-in replacement.**

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)](Cargo.toml)

> **Back up your OpenCode data first.** Stop the official server. This server can alter or remove the session database.

<p align="center">
  <img src="docs/demo.svg" width="1000" alt="Benchmark comparison of opencode-rust against the official TypeScript server: 31.6x less CPU time, 24x faster startup, 6.8x less idle RAM, and 11.4x less long-context RAM.">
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
- **100% pass rate** of the official test suite.
- Single native binary. No Bun or Node runtime.
- **24× faster** startup, **5.4× faster** long-context work, and **0.074 ms** average `/api/info` latency.
- **6.8× less idle memory** and a **7.6× smaller binary**.

## Benchmarks

Measured on 2026-12-26 on Linux x86_64. CPU: AMD Ryzen 7 7840HS, 16 logical CPUs. Figures are medians.

Most figures use 5 fresh launches; long-context uses 3. Both servers used isolated empty data directories, no external network, and Basic auth. Latency uses 100 sequential requests.

The official binary was `opencode v2.6.7`. Lower is better in every row.

| Metric | Rust server | Official TypeScript server (v2.6.7) |
|---|---:|---:|
| Cold startup to first `/api/info` 200 | **6.4 ms** | 153.6 ms |
| Idle RSS (ready + 0.2 s) | **20.9 MiB** (21,372 KiB) | 142.1 MiB (145,532 KiB) |
| RSS after warming `/api/model` | **21.1 MiB** (21,564 KiB) | 289.3 MiB (296,240 KiB) |
| `/api/info` latency (avg / p95) | **0.074 / 0.105 ms** | 1.678 / 4.402 ms |
| `/api/model` latency (avg / p95) | **0.081 / 0.139 ms** | 1.347 / 2.116 ms |
| Binary size | **34.0 MiB** (35,686,496 B) | 258.7 MiB (271,288,496 B) |
| Long-context workload wall time (200K ctx, 8 × 256 KiB images, 8 parallel subagents; median of 3) | **232.3 ms** | 1,265.9 ms |
| Long-context workload peak RSS | **48.8 MiB** (49,976 KiB) | 558.7 MiB (572,148 KiB) |
| Long-context workload final RSS | **44.2 MiB** (45,220 KiB) | 535.5 MiB (548,312 KiB) |
| Long-context workload CPU | **70.0 ms** (40.0 user + 30.0 sys) | 2,210.0 ms (2,060.0 user + 150.0 sys) |

Startup runs from spawn to the first authenticated `/api/info` 200. Polling is every 5 ms. Latency is client-observed wall time on new loopback connections. RSS comes from `/proc/<pid>/status` `VmRSS`.

The long-context workload loads a project skill, local plugin, and local MCP server. Measured context is 199,972 tokens for Rust and 206,541 for the official server. Both ran 8 concurrent subagents. Reproduce with `python3 scripts/bench-compare.py --official-bin /path/to/opencode`.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `OPENCODE_PORT` | `4096` | Port to listen on. Takes precedence over `--port`. |
| `OPENCODE_HOST` | `127.0.0.1` | Address to bind. |
| `OPENCODE_DIRECTORY` | current directory | Project directory. |
| `OPENCODE_MAX_STEPS` | `50` | Maximum agent steps per run. |
| `OPENCODE_PROFILE` | `default` | Runtime profile: `default` or `workerd`. |

## Limitations

The plugin host runs local packages in QuickJS. It has memory, stack, and time limits. It has no OS sandbox ([docs/r47-waivers-final.md](docs/r47-waivers-final.md)).

`OPENCODE_PROFILE=workerd` is a Rust substrate, not a JavaScript isolate. Live provider, voice, and video paths are checked manually, not in CI.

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

# `opencode-rust`

A fast, single-binary Rust rewrite of the OpenCode server, targeting the OpenCode **v2.7.0** V2 HTTP API. Unofficial project; not affiliated with Anomaly or OpenCode.

[![Official test suite](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml/badge.svg)](https://github.com/iguanacucumber/opencode-rust/actions/workflows/official-tests.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust 1.91+](https://img.shields.io/badge/Rust-1.91%2B-orange)](Cargo.toml)

> **Back up your OpenCode data first.** Stop the official server before switching. This server can alter or remove the session database.

## Quick start

Requires Rust 1.91+ and a C toolchain. Tested on Linux.

```sh
cargo build --release --locked
./target/release/opencode-rust --port 4096
```

The server listens on `127.0.0.1:4096` by default. A bare invocation (`./opencode-rust` or `./opencode-rust serve`) starts the server too.

Check that it is running:

```sh
curl -s http://127.0.0.1:4096/api/info
```

The same binary includes a small CLI client for a running server:

```sh
./target/release/opencode-rust info
./target/release/opencode-rust models
./target/release/opencode-rust sessions
./target/release/opencode-rust new "my session"
./target/release/opencode-rust chat <sessionID> "hello"
./target/release/opencode-rust run "hello"
```

Run `./target/release/opencode-rust client --help` for client flags.

## Features

- Drop-in OpenCode server surface: all 175 paths / 216 operations from the v2.7.0 OpenAPI spec are registered.
- Complete HTTP API: sessions, messages, inbox, fork, revert, diffs, permissions, forms, agents, commands, skills, tools, MCP, automations, blobs/media, PTY, VCS, worktrees, machine links, and the workerd runtime profile.
- Built-in tools, agents, skills, commands, Code Mode, plugin hooks/RPC, local and remote MCP runtimes, and provider support for OpenAI-compatible, Anthropic, Google, OpenRouter, OpenCode Go, AWS Bedrock, and Vertex AI.
- Single native binary. No Bun or Node runtime is required.

## Configuration

Provider credentials come from the environment (`OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, and standard provider keys) or from the credential API. Project configuration uses the same `opencode.json` files as OpenCode.

| Variable | Default | Purpose |
|---|---|---|
| `OPENCODE_PORT` | `4096` | Listen port. Takes precedence over `--port`. |
| `OPENCODE_HOST` | `127.0.0.1` | Address to bind. |
| `OPENCODE_DIRECTORY` | current directory | Project directory to serve. |
| `OPENCODE_DB` | `$XDG_DATA_HOME/opencode-rust/opencode-rust.db` | SQLite database path. |
| `OPENCODE_PASSWORD` | unset | Require Basic auth (`opencode:<password>`) on `/api/*`. `OPENCODE_SERVER_PASSWORD` is also accepted. |
| `OPENCODE_MAX_STEPS` | `50` | Maximum provider/tool-loop iterations per run. |
| `OPENCODE_PROFILE` | `default` | Runtime profile: `default` or `workerd`. |
| `OPENCODE_VERSION` | `2.7.0` | Version reported by `/api/info`. |
| `OPENCODE_CHANNEL` | unset | Flag-default channel (`dev` or `latest`). |

Legacy `OPENCODE_RUST_*` spellings for these settings remain accepted as fallbacks. Additional `OPENCODE_RUST_*` knobs exist for test/harness parity.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked
cargo test --locked
scripts/official-pass-rate.sh
python3 scripts/route-coverage.py --check
scripts/package-release.sh --tar
```

## Documentation

- [Porting notes](docs/PORTING.md) — architecture and implementation map
- [Parity contract](docs/PARITY-CONTRACT.md) — parity rules and known bounded differences
- [CI](docs/CI.md) — test workflow and suite layout
- [Route coverage](docs/route-coverage.md) — generated OpenAPI vs. router report
- [OpenAPI spec](docs/spec/openapi.json)

## Plugin limitations

Local plugins run in QuickJS with memory, stack, and time limits. There is no OS sandbox.

## License

MIT ([LICENSE](LICENSE)).

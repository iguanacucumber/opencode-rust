# opencode-rust

Unofficial Rust rewrite of the [OpenCode](https://github.com/anomalyco/opencode) server (v2.5.1): one native binary, OpenCode V2 HTTP API, no Bun/Node. Not affiliated with Anomaly/OpenCode.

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

212/212 V2 spec operations registered; behavioral parity incomplete — 3 ported tests pending, 7 upstream files NOT-RUN, some upstream-runner legs shim-assisted. Details: [docs/UPSTREAM-TESTS.md](docs/UPSTREAM-TESTS.md), `scripts/official-full.sh`, [docs/PORTING.md](docs/PORTING.md).

<!-- BENCH:START -->
### CI release benchmark (auto-updated)

_Auto-updated by CI (`bench` job, `scripts/bench-release.sh`) on 2026-12-17 — commit `02a8468`, binary sha256 `88d5253dea79…`, host Linux x86_64 (2 CPUs). CI runners vary; treat as a trend signal, not comparable to the local measurements above._

| Metric | CI release bench |
|---|---:|
| Cold startup → first `/api/info` (50 ms poll) | 80.7 ms |
| Idle RSS (ready + 0.2 s, pre-refresh) | 30.9 MiB (31644 KiB) |
| `/api/model` latency (n=100, sequential curl) | 0.509 ms avg (p95 1.020) |
| `/api/info` latency (n=100, sequential curl) | 0.365 ms avg (p95 0.375) |
| Binary size | 29.0 MiB (30,394,384 B) |
<!-- BENCH:END -->

<!-- OFFICIAL-TESTS:START -->
### Official test suite pass rate: **100.0%** (431/431 active tests pass, 3 pending)

_Auto-updated by CI (`official-tests` workflow) on 2026-12-17. Suites port upstream `packages/server/test` (v2.5.1) black-box; real upstream `bun test` A-class results are in `docs/upstream-shim.md`._

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 18 | 0 | 0 |
| official_events | 81 | 0 | 2 |
| official_experimental | 67 | 0 | 1 |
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
| official_session_stream | 7 | 0 | 0 |
| **Total** | **431** | **0** | **3** |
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

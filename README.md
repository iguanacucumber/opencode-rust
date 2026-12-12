# opencode-rust

Unofficial Rust rewrite of the OpenCode server — 1:1 V2 HTTP API parity, faster and lower memory than the TypeScript server.

Not affiliated with Anomaly / OpenCode.

## Status

In progress. Providers first (OpenCode Go + OpenRouter), then full V2 surface (212 ops).

## Run

```sh
export OPENROUTER_API_KEY=...        # for openrouter models
export OPENCODE_API_KEY=...          # for opencode-go models (personal/service key)
cargo run --release -- --port 4096
curl localhost:4096/api/info
curl localhost:4096/api/model
```

Env: `OPENCODE_RUST_PORT`, `OPENCODE_RUST_HOST` (default 127.0.0.1), `OPENCODE_RUST_DB`, `OPENCODE_RUST_DIRECTORY`.

## Official test suite pass rate

<!-- OFFICIAL-TESTS:START -->
### Official test suite pass rate: **100.0%** (193/193 active tests pass, 61 pending)

_Auto-updated by CI (`official-tests` workflow) on 2026-12-12. Suites port upstream `packages/server/test` (v2.5.1) black-box; real upstream `bun test` A-class results are in `docs/upstream-shim.md`._

| Suite | Pass | Fail | Pending |
|---|---:|---:|---:|
| official_config | 15 | 0 | 0 |
| official_events | 33 | 0 | 14 |
| official_experimental | 9 | 0 | 12 |
| official_mcp | 20 | 0 | 13 |
| official_providers | 7 | 0 | 1 |
| official_pty | 35 | 0 | 17 |
| official_r10 | 3 | 0 | 0 |
| official_r10b | 4 | 0 | 0 |
| official_r10c | 2 | 0 | 0 |
| official_security | 20 | 0 | 2 |
| official_session | 10 | 0 | 0 |
| official_session2 | 35 | 0 | 2 |
| **Total** | **193** | **0** | **61** |
<!-- OFFICIAL-TESTS:END -->

## License

MIT

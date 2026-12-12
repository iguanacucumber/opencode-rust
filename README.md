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

## License

MIT

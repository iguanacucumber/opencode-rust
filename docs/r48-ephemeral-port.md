# R48 — Ephemeral port 0 parity

Date: 2026-12-15. Base commit `dfdf83f`.

## Change

Upstream `ServerOptions` accepts `port: 0` (`options.ts:62`, pinned by
`options.test.ts:7-9`) and the listener exposes the OS-assigned port.
Rust previously rejected port 0 as a deliberate standalone-binary
divergence. Now:

- `src/options.rs::decode_port` accepts `0..=65535` (still rejects
  negatives, `65536+`, empty, and non-numeric input); `decode_options`
  error text reflects the upstream range.
- `src/main.rs` binds `0`, reads the actual port from
  `TcpListener::local_addr()`, reserves that port for the tunnel shim,
  logs `opencode-rust listening on http://<host>:<bound_port>`, and stores
  it in `AppState::bound_port` (a shared `OnceLock<u16>`).
- `GET /api/info` reports the actual bound port (`urls`), falling back to
  `OPENCODE_RUST_PORT`/4096 only before the bind cell is populated.

Remaining non-representable embedder-only fields (`app`, `events.persist`,
`cors`, embedder `fetch`) are unchanged and still documented as outside
the standalone `{port, host}` options shape.

## Verification

- `cargo test --locked --bin opencode-rust options::tests`: **8 passed, 0
  failed**, including `port_zero_accepted_as_ephemeral` and updated
  invalid-port cases.
- `cargo test --locked --test official_experimental options_schema`:
  **1 passed, 0 failed** — valid-port server check plus a real port-0
  spawn that parses the logged bound port, polls `GET /api/info` on that
  port, and asserts the `urls` body contains
  `http://127.0.0.1:<bound_port>`.

No upstream-runner file moved out of NOT-RUN (`options.test.ts` remains a
direct TS schema unit); its upstream-accepted port-zero behavior is now
implemented and black-box covered in Rust.

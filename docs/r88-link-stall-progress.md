# R88 — Machine-link send-stall bufferedAmount progress watchdog

Date: 2026-12-16. Base commit `0aeb4f1`.

Closes the documented deviation in `docs/r63-link-stall-watchdog.md`:
upstream's carrier `send` (`handlers/machine.ts`) re-checks
`bufferedAmount` progress across successive 60s `STALL` windows — a
slow-progressing huge frame survives, only a whole window with no
progress terminates the socket. Rust previously timed out any single
send exceeding one window.

## Changes

- `src/tunnel_ws.rs`:
  - `CountingIo<T>` wraps the upgraded IO and counts bytes accepted by
    the stream (`poll_write`/`poll_write_vectored`) into a shared
    `AtomicU64` — the Rust analogue of `bufferedAmount` decrease.
  - `LinkSocket` unifies the run loop over the legacy axum `WebSocket`
    (unit harness) and a counted `tokio-tungstenite` stream (production
    route). Axum hides its tungstenite sink with no progress API, so
    the production machine-link upgrade now terminates on hyper's raw
    `OnUpgrade` and builds the counted stream directly
    (`machine_link_ws_upgraded`), with the upstream `MAX_FRAME` cap.
  - `link_send_with_progress`: races the send future against stall
    windows; on each elapsed window, continued byte progress resets
    the window, no progress returns `Stalled` (callers drop the socket
    with no close frame, upstream `transport.terminate()`). Sends
    with no progress counter (axum harness fallback) keep the former
    single-window timeout. Errors still return `Failed`.
  - `machine_link_websocket_accept`: RFC 6455 accept computation
    (base64(SHA-1(key + GUID))) for the manual 101 response.
- `src/routes_misc/artifact.rs`: machine-link upgrade validates
  `Sec-WebSocket-Key`/version (missing → 400, as the axum extractor
  did), answers 101 itself, and spawns the counted-stream handler.
  The machines-flag 404, handshake-permit 503 and auth behavior are
  unchanged.
- `Cargo.toml`/`Cargo.lock`: direct deps on already-compiled crates
  (`hyper`, `hyper-util` tokio feature, `sha1`, `tokio-tungstenite`
  without default features) — lockfile adds only root edges, no new
  packages.
- `tests/official_events.rs` (test speed/isolation): spawned servers
  now use ephemeral ports with a private per-server `XDG_CACHE_HOME`
  instead of fixed port 14216 under a SERIAL lock. This parallelizes
  the slowest suite at `--test-threads=8` and stops the host model
  cache (which a live-refreshing test server had overwritten with a
  catalog lacking the fallback `:free` model) from leaking into test
  children.

## Tests

- `link_send_progress_extends_across_stall_windows`: a send lasting
  ~4 windows with steady byte progress returns `Sent`.
- `link_send_progress_stalls_after_progressless_window`: progress then
  a blocked send stalls after one progressless window.
- `link_send_without_progress_keeps_single_window_fallback`: no-counter
  path keeps single-window timeout; errors map to `Failed`.
- `counting_io_accounts_written_bytes`: duplex write counted exactly.
- `machine_link_websocket_accept_matches_rfc6455_example`: RFC example
  nonce/accept pair.
- Existing R63 wire mirror
  `link_stalled_send_terminates_socket_on_wire` unchanged.

## Verification

- Targeted (8 jobs): progress/counting/accept tests pass;
  `tunnel_ws::` 59/59; `official_experimental machine_link` 14 passed /
  1 ignored; `official_events` at `--test-threads=8` 69 passed / 2
  ignored in 67.17s standalone (54.50s inside the full run; was 98.73s
  and failing on the poisoned host cache under the fixed-port SERIAL
  lock).
- `cargo test --locked --tests` at `CARGO_BUILD_JOBS=8`,
  `RUST_TEST_THREADS=8` with a fresh isolated `XDG_CACHE_HOME`:
  **1868 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r88b-cargo-tests.log`); suite-duration sum 164.7s
  vs 213.7s for the R87 run at 2 threads.
- Debug build `CARGO_BUILD_JOBS=8 cargo build --locked` exit 0.
- Upstream harness had been lost with tmpfs and was restored per
  `docs/r19-harness-restore.md` (clone `v2.5.1` `d98c6c1`, sparse
  `packages`+`patches`, `bun install --frozen-lockfile` 1383 packages,
  `docs/r48-shim.diff` applied clean). Runners exit 0: A **64/64**
  (`/tmp/opencode/r88a-upstream-a.log`), B **42/42**
  (`/tmp/opencode/r88a-upstream-b.log`), C **82/82**
  (`/tmp/opencode/r88a-upstream-c.log`).

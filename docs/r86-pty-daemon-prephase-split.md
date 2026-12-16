# R86 — PTY daemon pre-phase split + raced sends (blocked-send residual)

Date: 2026-12-16. Base commit `346f613`.

Closes the last documented PTY daemon residual from r59: "a blocked
handshake/pending send in the pre-phase can still delay close
noticing for its few frames."

## Change (`src/pty_ws.rs`, `ws_handler_daemon`)

- The daemon subscribe bridge now splits the WebSocket **before** the
  pre-phase (`let (mut pre_sink, mut pre_stream) = ws.split()`) instead
  of after it. The live phase reuses the same halves (`write_half =
  pre_sink`, input task reads `pre_stream`).
- New `DaemonPreSend` + `daemon_pre_send(sink, stream, close_rx,
  queued, message)`: races one pre-phase `SinkExt::send` against
  `close_rx` (registry close) and `stream.next()` (client Close/EOF/
  read error). The blocked send future is dropped on close notice,
  matching the live pump's `raceFirst` cancellation semantics.
  Non-close client frames read while a send is blocked are preserved
  (bounded queue of 64) and prepended to the live input stream, so
  post-drain input is not lost.
- Pre-phase `attached` / replay / `replay_complete` / pending
  outputs / pending events are built as one ordered outbound sequence
  and sent through `daemon_pre_send`. `exited` handling (`exited_sent` +
  break before live phase) and all registry-close/client-close/
  write-failure cleanup flags are preserved. Pre-phase close/refusal/
  tail sends are bounded to 500 ms per frame so a non-reading peer
  cannot wedge cleanup.
- Zero-timeout pre-attach input drain now polls `pre_stream.next()`.

## Tests (`daemon_layout_tests` in `src/pty_ws.rs`)

- `daemon_pre_send_interrupts_blocked_send_on_client_close` — custom
  `TestSink` whose flush blocks forever + stream delivering
  `Message::Close` after the send starts; helper returns `ClientClosed`.
- `daemon_pre_send_interrupts_blocked_send_on_registry_close` — same
  blocked sink, registry close 1012 arrives; returns
  `RegistryClosed(Some(1012))`.
- `daemon_pre_send_preserves_input_frames_read_while_sending` — input
  frame queued while sending is retained in the queued list and the
  send outcome is `Sent`.

## Verification

- Targeted: `daemon_pre_send` 3/3; `official_pty_socket` 15/15;
  `official_pty` 80/80.
- `cargo test --locked --tests`: **1860 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r86a-cargo-tests.log`).
- Debug build `CARGO_BUILD_JOBS=2 cargo build --locked` exit 0, then
  upstream runners A **64/64**
  (`/tmp/opencode/r86a-upstream-a.log`), B **42/42**
  (`/tmp/opencode/r86a-upstream-b.log`), C **82/82**
  (`/tmp/opencode/r86a-upstream-c.log`) — no harness errors.

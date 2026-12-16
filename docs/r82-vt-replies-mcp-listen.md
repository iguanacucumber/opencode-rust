# R82 — VT query reply forwarding and modern MCP listen auto-relist

Date: 2026-12-16. Base commit `ca6d67b`.

Two documented product residuals closed:

- **VT parser query replies forwarded to child stdin**
  (`src/pty_ws.rs`): `VtFeed` now uses a `VtEventProxy` listener that
  captures `Event::PtyWrite` replies (DA `\x1b[c` → `\x1b[?6c`, DSR
  `\x1b[6n` → cursor report, mode/status reports, split across
  chunks) in a bounded 64 KiB queue instead of dropping them via
  `VoidListener`. `PtyHandle` output reader threads drain replies
  after each chunk and write them to the child stdin outside the
  output lock; manual `PtyHandle::append_output` does the same;
  store-only persistent sessions drain/discard replies (no child).
  Tests: `vt_query_replies_collect_drain_and_bound_across_chunks`
  (unit: DA/DSR/chunk split/OutputBuffer drain/64 KiB cap) and
  `hub_forwards_vt_query_replies_to_child_stdin` (live PTY child
  `printf '\033[c'; dd bs=1 count=5` receives and echoes the DA
  reply).
- **Modern MCP `subscriptions/listen` auto-relist**
  (`src/mcp_runtime.rs`): modern (2026-07-28) handshakes now open a
  bounded listener for advertised tools/resources/prompts
  `listChanged` capabilities instead of relying only on the initial
  handshake list.
  - Local stdio: `handle_line` routes matching
    `subscriptions/acknowledged`, list_changed notifications
    (matching `subscriptionId`), `notifications/cancelled`, and the
    listen response to the listener channel before legacy handling;
    unmatched/absent subscription ids fall through.
  - Remote HTTP: dedicated `remote_listen_stream_loop` opens the
    matching SSE stream with configured headers + MCP session id and
    protocol version, bounded open timeout, 50 ms cancellation slices,
    and routes ack/change/close/error frames.
  - Worker: ack resets backoff and relists all subscribed catalogs
    (also closing the handshake→listen gap); list_changed marks the
    kind dirty and refreshes through existing `refresh_dirty_catalogs`
    paths; JSON-RPC refusals stop permanently; close/cancel/failure
    reopen with jittered exponential backoff (1 s base, 30 s cap);
    disconnect/stop/Drop cancel and (local) send
    `notifications/cancelled` for the listen id.
  - Tests: capability/filter parsing, `list_listen_process_json`
    routing (ack/change/terminal/mismatch), bounded jittered backoff,
    modern stdio fake-server relist/reopen/cancel, and in-process
    remote SSE listen relist/reopen/cancel.
- Also single-load staging of policy documents for
  `/api/integration` and per-server `mcp.use` checks
  (`src/routes_misc/integrations.rs`).

## Verification

- Targeted: `listen` filter **6/6** (including all new MCP tests);
  VT reply unit + live hub tests **pass**.
- `cargo test --locked --tests`: **1855 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r82a-cargo-tests.log`).

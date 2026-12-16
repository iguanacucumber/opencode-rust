# R63 — Machine-link send-stall watchdog (60s carrier stall)

Date: 2026-12-16. Base commit `ec8d539`.

Upstream WS carrier (`handlers/machine.ts:248-258`): each
`send` must be *taken* by the socket within `STALL` (60s) with
buffer progress across windows, else `transport.terminate()`.
Rust link sends were unbounded `ws.send().await` — a peer that
stops reading wedged the run loop forever.

Implementation in `src/tunnel_ws.rs`:

- `LINK_STALL_SECS = 60` (prod), threaded like `ping_interval`
  (`machine_link_ws_with_ping_and_stall`; zero → default in the
  run loop; production route keeps 60s via
  `machine_link_ws_with_permit`).
- `link_ws_send`: every run-loop send (keepalive ping, pong,
  relay-outbound data, responder replies, first ping) races
  `tokio::time::timeout`. Timeout → `Stalled` → caller drops the
  socket with **no close frame** (upstream `terminate()`
  semantics; peer observes 1006). Transport errors keep former
  handling (1008 close attempt where present).
- `close_machine_link` close-frame send bounded to 5s (upstream
  terminate is immediate; a non-reading peer must not wedge
  refusal paths).

Documented deviation: upstream re-checks `bufferedAmount`
progress across successive windows (a slow-progressing huge
frame survives); here a single send exceeding one whole window
is terminal. Equivalent for the link layer's ≤64KiB–256KiB
frames at 60s; stricter for giant frames.
(R88 update: closed — production machine-link sends count accepted
IO bytes and re-check progress per window, terminal only on a
progressless window; see `docs/r88-link-stall-progress.md`.)

Mirror leg `link_stalled_send_terminates_socket_on_wire`
(in-crate harness, stall shortened to 200ms): a writer task
floods complete Frames messages (echo stand-in replies same
size) without reading echoes; loopback buffers absorb tens of
MiB, so the flood is unbounded rather than one huge message.
Asserts: socket drops (EOF, no close frame) within deadline,
drained bytes < flooded bytes, registry drains. Harness gains
`spawn_link_harness_with_stall`.

Remaining deferred machine-link product gaps (from r62):
5s close-grace drain on Link close, per-read vs total handshake
deadline boundary. TestClock/TS-object legs stay structural
waiver (r62).

## Verification

- `cargo test --locked --bin opencode-rust -- link_stalled_send_terminates_socket_on_wire link_keepalive_pings_and_drops_silent_peer_on_wire link_second_connection_replaces_first_same_machine_on_wire`: pass.
- `cargo test --locked --tests`: **1819 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r63a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r63a-a.log`, `r63a-b.log`, `r63a-c.log`).

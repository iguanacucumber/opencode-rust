# R57 — Ordinary PTY two-task pump (blocked-drain race fix, phase 1 of pump port)

Date: 2026-12-16. Base commit `6dcbc59`.

Upstream `runPtySocket` races drain vs read fibers (`raceFirst`): a
drain blocked in `write` is interrupted when the read side settles.
Rust PTY websocket handlers were single-task `select!` loops whose arm
bodies `await ws.send()`, so a blocked send starved close/read
noticing (recorded in `docs/r55-space-store-waiver.md`).

This slice ports the design to the **ordinary** handler
(`ws_handler_ordinary`, `/api/pty/{id}/connect`):

- New primitives in `src/pty_ws.rs`: `PumpOutcome` (first-terminal
  taxonomy incl. `RegistryClose(u16)`), `PumpTerminal`
  (watch-cell, `send_if_modified` first-wins), `send_unless_stopped`
  / `send_input_unless_stopped` (send vs terminal race; in-flight
  frame dropped on interrupt, matching `raceFirst` cancellation),
  `DetachOnce` guard, `stopped_outcome`.
- Handler: pre-loop handshake unchanged (single-task, incl. replay +
  cursor-meta sends). Live loop split via `ws.split()`: output task
  owns the sink half (10ms tick verbatim: `read_range` → sequential
  send → exit check → normal close 1000), input task owns the stream
  half (serial delivery; resize / fatal-UTF8 binary gating verbatim;
  `RegistryClose` peer-drain ≤500ms preserved). Supervisor triggers
  the terminal cell from `close_rx` or first task completion, joins
  both pumps with a 2s grace (abort backstop), then sole-site detach.
- Bug caught by `pty_transport_closes_1012_when_location_reloads`:
  the idle output task must poll the terminal cell each tick, not
  only when bytes flow — fixed before commit.
- Acceptance leg `pty_socket_blocked_drain_interrupted_by_client_close`
  (`tests/official_pty.rs`): unbounded `yes` flood unread for 3s,
  then client Close — connection terminates within 5s and a fresh
  attach reaches the surviving shell. Previously excluded as flaky.
  Honest scope: ordinary attach has no externally observable
  subscriber state, so strict server-side detach-timing proof rides
  the attached-phase promotion leg (next slice).

Remaining phases (same pattern, helpers shared): attached handler
(framed input, events receiver lifetime, exited tail — with
promotion-observable blocked-drain leg), daemon handler (pre-phase
mini-loop + pending preseed), classic handler (currently unwired;
only if helper proves generic). (r58 update: attached phase done;
its tests exposed a supervisor JoinHandle-await hang that also
silently skipped this handler's detach/unregister — fixed in both.
See `docs/r58-pty-pump-attached.md`.) pty-socket{,.property} stay NOT-RUN
waivers — this closes the product gap, does not un-waive them.

## Verification

- `cargo test --locked --test official_pty --test official_pty_socket`:
  **80 + 13 passed** (`/tmp/opencode/r57b-pty-suites.log`).
- `cargo test --locked --tests`: **1811 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r57a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r57a-a.log`, `r57a-b.log`, `r57a-c.log`).
- No new clippy warnings in inserted ranges (1870–2010, ordinary
  handler); pre-existing pedantic warnings elsewhere unchanged.

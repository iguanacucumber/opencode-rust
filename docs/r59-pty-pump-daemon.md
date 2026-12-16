# R59 — Daemon PTY two-task pump (final pump phase)

Date: 2026-12-16. Base commit `2e3a40c`.

`ws_handler_daemon` (daemon-root persistent attach over the protocol-9
subscribe bridge) ported to the same two-task split as r57/r58:

- **Pre-phase (supervisor, unsplit socket):** biased select over
  `close_rx` / client frames / bridge messages until the daemon
  `attached` frame, preserving the former pending semantics
  byte-for-byte: pre-attach output/events queue in order, pre-attach
  input is dropped, fallback size updates from the attached info,
  zero-timeout buffered-input drain before the attached/replay/
  replay_complete sends, pending outputs then events flush (pending
  `exited` ends with the normal-close tail, no terminate calls —
  matching the former loop). Every pre-phase exit falls into the
  former shared cleanup (unregister, exited→1000 / client-close→500ms
  flush / otherwise close-none unless a close was already sent).
- **Live phase:** output task owns sink half + bridge receiver
  (binary/event sends raced against the terminal cell; visible
  `exited` keeps the daemon terminate + local meta calls before the
  normal-close tail; duplicate `attached` frames dropped
  defensively — the reader thread emits exactly one per subscribe).
  Input task owns stream half with the former op conversions
  verbatim (`control`/`input`/`resize`, `persistent_select` before
  each forward); the fallback size is immutable post-attach, so no
  shared watch is needed. `send_input_unless_stopped` generalized
  over channel item type (daemon `Value` ops vs hub `Vec<u8>`).
  No peer drain on registry close (former daemon behavior).
- Supervisor: same select/grace/drop-handles pattern as r58 (the
  JoinHandle-await hang fix applies).

Documented residual, unchanged from the former loop: a blocked
handshake/pending send in the pre-phase can still delay close
noticing for its few frames; the live flood gets full `raceFirst`.
(R86 update: closed — pre-phase now splits the socket and races each
send against client/registry close; see
`docs/r86-pty-daemon-prephase-split.md`.)

**Acceptance leg** `daemon_blocked_drain_controller_close_detaches_despite_unread_flood`
(`tests/official_pty_socket.rs`, daemon-root server): `yes` flood
unread 3s over the bridge, client Close, fresh controller attach
succeeds (polls through refusals) — daemon-side detach proven while
the bridge drain was blocked.

Classic handler (`ws_handler`, no route caller in `src/`) remains
single-task by deferral: unwired dead code path, same helper would
apply if it gains a caller. All three wired PTY handlers now run
the upstream `raceFirst` pump shape. (r60 update: classic ported
too, with first direct socket-level test. See
`docs/r60-classic-pump.md`.)

## Verification

- `cargo test --locked --test official_pty_socket`: **15 passed**
  (`/tmp/opencode/r59a-pty-socket.log`); `--test official_pty`:
  **80 passed** (`/tmp/opencode/r59a-pty.log`).
- `cargo test --locked --tests`: **1813 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r59b-cargo-tests.log`; first run hit one unrelated
  `oauth_callback` fixed-port bind flake, passes alone and in rerun).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r59a-a.log`, `r59a-b.log`, `r59a-c.log`).

# R58 — Attached PTY two-task pump (phase 3) + JoinHandle supervisor fix

Date: 2026-12-16. Base commit `b3ed693`.

Same two-task split as r57 for `ws_handler_attached`
(`/api/experimental/persistent-pty/{id}/connect`):

- Pre-loop handshake unchanged, including the zero-timeout
  pre-attach input drain on the unsplit socket; the
  `client_close_received || ended_early` immediate-exit path keeps
  its exact detach/flush/close behavior before the split.
- Output task: 10ms tick verbatim (broadcast events drained under a
  short `Arc<Mutex<Receiver>>` lock — supervisor clone outlives the
  tasks so the hub cannot lazy-drop the receiver and double-bump
  generation before detach — then binary output, title, foreground,
  exited), every send raced against the terminal cell; loop-top
  terminal check included from the start (r57 lesson).
- Input task: framed/unframed delivery verbatim (`attach_control`,
  `persistent_select`, `^D` close-stdin, resize), sends raced.
- Supervisor: sole detach site after bounded grace; meta-terminate
  on `ProcessExited` preserved after detach.

**JoinHandle bug found and fixed (both handlers):** the r57
supervisor awaited `JoinHandle`s already polled to Ready inside
`tokio::select!`, which hangs forever — detach/unregister never ran
(ordinary tests could not observe it; attached generation/promotion
tests exposed it immediately). Fixed by dropping handles after the
grace loop (finished-or-aborted) instead of awaiting. Diagnosed via
temporary file-append instrumentation (removed before commit);
5 previously-failing attached tests pin the fix.

**Strict acceptance leg** `blocked_drain_controller_close_detaches_despite_unread_flood`
(`tests/official_pty_socket.rs`): controller floods `yes` unread for
3s, sends WS Close; a fresh controller attach (polling through 4404
refusals) succeeds with generation 3 — server-side detach proven
while the drain was blocked. Under the old single-task loop the
Close is never read and the attach refuses until deadline.

Remaining pump phase: daemon handler (pre-phase mini-loop + pending
preseed, M–L) and classic (unwired; only if generic). pty-socket
waivers unchanged. (r59 update: daemon phase done — all three wired
handlers now pump `raceFirst`-style; classic remains deferred dead
code. See `docs/r59-pty-pump-daemon.md`.)

## Verification

- `cargo test --locked --test official_pty_socket --test official_pty`:
  **14 + 80 passed** (`/tmp/opencode/r58c-pty-suites.log`).
- `cargo test --locked --tests`: **1812 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r58a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64** (persistent-pty 7/7),
  B **42/42** (pty-transport 2/2), C **77/77**
  (`/tmp/opencode/r58a-a.log`, `r58a-b.log`, `r58a-c.log`).

# R73 — Pty-socket handler-replacement seam (pty-socket{,.property} Rust-served)

Date: 2026-12-16. Base commit `fe32266`.

`pty-socket.test.ts` (4 tests) and `pty-socket.property.test.ts`
(300 fast-check runs) import `runPtySocket` directly with fake
Effect Sockets — zero wire surface, so no `createRoutes` bridge
can reach them. The only honest run path (r55 assessment §b) is
replacing the handler implementation in the shimmed
`handlers/pty-socket.ts` with an adapter that relays operations
to a Rust pump state machine; the test-owned closures
(onOpen/onMessage/detach) and fake-socket latencies stay TS-side
(r52-style labeled divergence).

**Adapter** (gate `RUST_SHIM_PTY_SOCKET=1`, original body kept as
`runPtySocketUpstream`): synchronous reader/onOpen prefix first
(preserves upstream `startImmediately` ordering for the interrupt
unit leg), then dials `${RUST_TEST_URL}/__rust_shim/pty_socket_pump`.
Drain/read tasks are native forked Effects; commands are consumed
from **buffered per-kind queues** (a single-slot pending map
dropped `take` commands issued mid-write and wedged the drain).

**Rust seam** (`shim_pty_socket_pump`, test-seams router): the
pump gate — serial single-flight pull/deliver/write, pulls only
after `open_end`, FIFO outbound queue, first-terminal-wins exit
taxonomy (void on close/drain-done, die SocketReadError on read
error, die SocketWriteError on write error, die generic on
deliver/take errors, interrupted on interrupt report). After
sending the exit command it waits (bounded 2s) for the adapter's
close instead of dropping into it: Bun WebSocket clients
sometimes discard the final message when FIN lands in the same
batch, which wedged ~6% of property scenarios (exit never
observed, fiber never completes). Exit reproduction in the
adapter maps die kinds back to real `Socket.SocketError`
defects; interruption discards any late Rust exit (Effect
semantics) and exits interrupted.

Wire identity note: the drain writes its locally taken original
item (the Rust echo is the ordering token) because the property
verify compares written chunks by `===` against offered items.

Runner: both files join upstream-c (27 files, C 77 → 82 tests);
seams env + `RUST_SHIM_PTY_SOCKET=1` per-file branch.

NOT-RUN 9 → 7. Remaining waivers: event-feed/sse-failure
(in-process instances; wire legs flipped r53), space-store
(recordedSql/Deferred gates), options (sync schema unit), and
the machine-link/workerd cluster (TestClock/JS-object SUTs).

## Verification

- `scripts/upstream-c.sh pty-socket pty-socket.property`:
  **4/4 + 1/1 PASS** (property run twice more, PASS both times;
  50-run local wedge repro loop clean after the exit-drain fix).
- `cargo test --locked --tests`: **1832 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r73a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **82/82**
  (`/tmp/opencode/r73a-a.log`, `r73a-b.log`, `r73a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 27 / NOT-RUN 7. Shim snapshot regenerated
  (11 files, `handlers/pty-socket.ts` added).

# R55 — Space-store permanent waiver + machine-iroh ported flip

Date: 2026-12-16. Base commit `f50c89a`.

## space-store.test.ts: permanent waiver (NOT-RUN stays 9)

Assessed 2026-12-16 (19 `it.live` tests, zero HTTP). The test builds
`SpaceStore` directly via `LayerNode.compile` over a `recordedSql`
bun `:memory:` SQLite client shared across `boot()`s. Load-bearing legs
are in-process SUT assertions, not harness: `recordedSql`
statement-length counts (tests 12/13), `hold()` Deferred gates
straddling commit→delivery→subscribe (8/9/10), custom paused `attach`
senders (16/17), raw `SpaceRows.remove/purge(limit)/floor` + direct
table reads (4/5/12/19), Fiber lock-order concurrency (9/11).

Options considered:

- **SQL-execution seam** (forward recorded SQL to a Rust-owned SQLite):
  would pass, but the SpaceStore logic under test would remain pristine
  TS — a hollow PASS ("storage Rust-executed; logic upstream"), rejected
  under the project rule that tests must not be weakened into fake
  passes.
- **Full service-replacement seam** (Rust owns write/sync/catchup via
  per-instance sync delegation): L–XL and fragile — statement counts
  and raw-SQL legs bypass the service entirely, and `spawnSync`
  delegation blocks the bun loop under the Fiber-interleaving tests.
- **Permanent waiver (chosen)**: the semantics are already covered
  Rust-side — `space.test.ts` runs in upstream-b; wire legs cover
  paged snapshot→delta (`space_store_paged_sync_wire_leg`), purge/floor
  (`space_purge_floor_wire_leg`, scaled to the real 10k limit), cursor
  matrix/garbage-cursor/reset (9 legs in `official_events.rs`), and
  subscribe lifecycle (`space_sse`, live-write streaming).

Row updated in `scripts/official-full.sh`.

## machine-iroh ported placeholder flipped

`machine_iroh_ignored` (panic-only placeholder in
`tests/official_experimental.rs`) replaced with
`machine_iroh_add_join_wire_leg`: machines-enabled add returns a join
whose reach preserves the caller URL entry and appends
`{type:"iroh"}` (Rust-served since r44; upstream file 12/12 in
upstream-c since r54). Carrier-level legs stay upstream-c only.

Pending ported official tests: 4→3 (live-xAI entitlement, generated
Effect-client SSE propagation, workerd WebSocketPair). Active official
attrs: 399 − 3 = 396.

## pty-socket{,.property}.test.ts: permanent waivers (assessed same pass)

Both files import `runPtySocket` directly with fake Effect Sockets —
100% in-process, zero wire legs (4 unit tests + 300-run fast-check
property). The only literal run path is a full handler-replacement
adapter in the shimmed `handlers/pty-socket.ts` (L effort, high flake
risk: 300 dials against in-process yield/setImmediate latencies; the
interrupt leg is the hardest). The `runPtySocket` contract
(serial one-by-one drain stopping after a close frame, reader serial
behind `onOpen`, first-terminal-wins `raceFirst`, detach exactly once,
success/die/interrupt exit taxonomy) is already wire-ported and active
in `tests/official_pty_socket.rs` (incl. the flood leg in
`official_pty.rs`). Known real gap, recorded not hidden: Rust WS loops
are single-task `select!`, so a blocked send delays read-failure
noticing vs upstream `raceFirst` cancellation — product fix candidate,
does not block the waiver. (r57: ordinary handler ported to a
two-task pump; attached/daemon phases remain — `docs/r57-pty-pump.md`.) Rows updated in `scripts/official-full.sh`.

## Verification

- `cargo test --locked --test official_experimental -- machine_iroh_add_join_wire_leg`: **1 passed**.
- `cargo test --locked --tests`: **1810 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r55a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r55a-a.log`, `r55a-b.log`, `r55a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).

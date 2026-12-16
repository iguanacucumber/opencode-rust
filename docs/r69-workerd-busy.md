# R69 — ML10 busy keeper in the pair loop

Date: 2026-12-16. Base commit `bdce9e7`.

Upstream keeper (`workerd-machine-link.ts:298-322`): while a
machine has work in flight the socket is marked busy — the
attachment is cleared (nothing resumable), a pending timer holds
the Durable Object awake (`keepingAwake()`), and a wake
mid-work closes the socket 1008 instead of resuming it
(`workerd-machine-link.test.ts:565`, ML10).

Rust pair loop (`src/workerd.rs`, CR emulation — not wired into
the binary link path):

- `AttachmentKeeper` gains `busy` + stored last snapshot:
  `persist` only records state; `write_out` decides — busy →
  deduped clear; idle + state → serialize (failure → clear +
  latch, r67 semantics preserved); idle + no state → clear.
  `set_busy` transitions re-run `write_out`, so idle→busy clears
  and busy→idle re-attaches the last state.
- `PairMachineLinkServer::set_machine_busy(bool)` /
  `keeping_awake()` over a `watch` channel (CR seam: the binary
  pair path has no Machines driver process work to source busy
  from yet). The loop syncs keeper state at loop top and wakes
  on `busy_rx.changed()` (`PairWait::BusySync`); suspend also
  syncs first so a busy flip racing the park cannot save a
  resumable attachment.
- No timer task is spawned: upstream's interval exists only to
  pin the DO; `keeping_awake()` reads the busy state directly
  (documented CR simplification).

Mirror `serve_machine_link_pair_busy_keeper_clears_and_wake_mid_work_closes`:
(1) busy → attachment null + keeping awake; idle → attachment
restored (`v:1`, machine `gpu`), not awake. (2) busy → park →
attachment null at park → `reconcile` refuses 1008, endpoint
closed 1008.

Remaining r66-deferred mirrors: ML11 claims/routing, ML1 pair
file-plane dispatch, W8 attached-workspace FS routing.

## Verification

- Targeted: busy keeper new + park/resume + all pair tests pass.
- `cargo test --locked --tests`: **1829 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r69a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r69a-a.log`, `r69a-b.log`, `r69a-c.log`).

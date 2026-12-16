# R67 — ML17 attachment keeper dedup in the pair loop

Date: 2026-12-16. Base commit `21e9521`.

Upstream `keeper` (`workerd-machine-link.ts:298-322`) dedups
attachment clears with a `cleared` flag: while busy (or stateless)
the attachment is cleared at most once per busy stretch, so a
multi-frame transfer never produces consecutive
`serializeAttachment(null)` writes (ML17 leg,
`workerd-machine-link.test.ts:790`). The Rust pair loop called
`update_link_attachment` after every inbound message; mid-message
continuation pieces have no resumable snapshot, so each piece
cleared the attachment again — consecutive null writes.

Fix: `AttachmentKeeper { cleared }` in `src/workerd.rs` owns the
persist path in `run_pair_link_loop` (both the per-message and
suspend call sites): snapshot present → serialize (failure →
clear+latch); snapshot absent → clear only if not already
cleared. Mirrors upstream `attach` returning false → `cleared`.

Test observability: `#[cfg(test)] attachment_writes` log on
`EndpointState` records serialize(true)/clear(false) calls.
Mirror test
`serve_machine_link_pair_attachment_clears_dedup_across_pieces`:
one 200KB message across continuation pieces; asserts ≤4 null
writes, never consecutive, and the final attachment still
describes the live link (`v:1`, machine `gpu`). Pre-fix behavior
cleared on every continuation piece.

Scope note (CR-labelled, `src/workerd.rs` pair emulation — not
wired into the binary link path, per r66): this closes ML17 in
the emulation; the binary WS path has no hibernation attachments.

## Verification

- Targeted: 4 pair tests pass (dedup new + binaryType/echo +
  garbage codes + protocol-2 hint).
- `cargo test --locked --tests`: **1827 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r67a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r67a-a.log`, `r67a-b.log`, `r67a-c.log`).

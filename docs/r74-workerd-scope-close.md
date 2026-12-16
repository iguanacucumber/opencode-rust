# R74 — ML3 scope-close mid-handshake releases the place

Date: 2026-12-16. Base commit `fe32266`.

Upstream ML3 (`workerd-machine-link.test.ts:211`): closing the
serve scope while the handshake waits on the peer's third
message closes the socket 1008 and completes the release
callback (the handshake place is freed).

The Rust pair loop already closed 1008 on that path (suspend
while not open), but `outcome.handshake_released` stayed false
— it was only set on the open transition. Fix: set
`handshake_released = true` on the suspend-abort branch and on
the message-error/refusal branch (the place is released on any
handshake termination: admit, abort, or refuse), matching the
upstream release semantics.

Mirror
`serve_machine_link_pair_scope_close_mid_handshake_releases_and_closes_1008`:
drive the handshake to waiting-on-third (msg1 out, msg2 in),
fire suspend, assert Finished (not parked) with close_code
1008, `handshake_released`, attachment cleared, and the peer
observing the 1008 close. CR-labelled (pair emulation, not
binary-served) per r66.

Remaining workerd-machine-link legs without mirrors: ML9
cold-boot resume (crypto-structural; ML6/ML15 throwing-socket
faults closed in r78, `docs/r78-workerd-socket-faults.md`).
ML16 accept-throw permit closed in r75
(`docs/r75-workerd-accept-permit.md`); ML8 maker gate (404/503)
closed in r76 (`docs/r76-workerd-maker-gate.md`); ML7
`isUpgrade` closed in r77 (`docs/r77-workerd-is-upgrade.md`).
All other ML legs are mirrored CR or BB.

## Verification

- Targeted: ML3 new + 8 prior pair tests pass.
- `cargo test --locked --tests`: **1833 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r74a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **82/82**
  (`/tmp/opencode/r74a-a.log`, `r74a-b.log`, `r74a-c.log`).

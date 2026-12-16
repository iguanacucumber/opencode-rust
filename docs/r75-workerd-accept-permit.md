# R75 — ML16 fallible-accept releases the handshake permit

Date: 2026-12-16. Base commit `0780bf2`.

Upstream ML16 (`workerd-machine-link.test.ts:755`): when
`acceptWebSocket` throws (with `socket.close` also throwing in
cleanup), each failed upgrade attempt must release its
handshake permit — after 40 failures the next successful
accept still gets the link (101), never a permanent 503 from
leaked places.

Rust fix (`src/workerd.rs`): `WebSocketEndpoint::accept()`
gained a cfg(test) fault-injection counter
(`set_accept_failures(n)` refuses the next n accepts, mirroring
the throwing-JS-object form as closely as the pair emulation
allows). `prepare_machine_link_pair_claimed` now checks
`is_accepted()` right after `accept()` and refuses with
`MachineLinkRefused` **before** claiming — a failed accept
takes no `PairClaims` entry, so the permit/place is never
leaked. Production (non-test) `accept()` is unchanged.

Mirror
`serve_machine_link_pair_accept_failures_release_permit`:
40 failing prepares → all `Err`, zero claims held; next
prepare succeeds, claims exactly one entry, carries a full
Noise handshake + hello/ping echo, and releases the claim at
link end. CR-labelled (pair emulation, cfg(test) fault
injection; binary pair path unwired per r66).

Remaining workerd-machine-link legs without mirrors: ML6/ML15
(throwing send/serialize JS-object faults — structural), ML8
scope-closed 503 in scope/Pair-class form (wire 404 half is
BB-covered), ML9 cold-boot resume (crypto-structural). ML3
(r74) and ML16 (this slice) are closed. ML8 pair-level gate
closed in r76 (`docs/r76-workerd-maker-gate.md`).

## Verification

- Targeted: **9/9** `serve_machine_link_pair*` tests pass
  (incl. new ML16 + r74 ML3).
- `cargo test --locked --tests`: **1834 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r75a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **82/82**
  (`/tmp/opencode/r75a-a.log`, `r75a-b.log`, `r75a-c.log`).

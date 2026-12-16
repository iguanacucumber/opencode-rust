# R76 — ML8 maker gate: 404 machines-off, 503 scope-closed

Date: 2026-12-16. Base commit `161416c`.

Upstream ML8 (`workerd-machine-link.test.ts:320`): calling the
handler returned by `WorkerdMachineLink.make()` answers **404**
while `experimental.machines` is off, and **503** once the
make-time scope has closed (`workerd-machine-link.ts:227-231` —
enabled is checked first, then the closed-scope/permit 503
branch, all before any pair is created).

The binary route already answers the 404 half on the wire
(`machine_link_upgrade`: `!machines_enabled` → empty 404,
BB-covered per r66) and the permit-full 503 half in
`tunnel_ws` (33rd handshake refused, wire-covered). The
pair-level maker had no gate at all. This slice adds it in
`src/workerd.rs`:

- `PairLinkScope` — the make-time scope (`close()` terminal
  and idempotent, `is_closed()`).
- `PairUpgradeRefusal` — `MachinesOff` (404), `ScopeClosed`
  (503), `Prepare(MachineLinkRefused)` (post-gate ML16
  failure; no HTTP status — upstream defects, the pair serve
  maps it to a 1008 close).
- `PairLinkMaker::upgrade` — enabled → scope → prepare, in
  upstream's order; refused upgrades never accept and never
  claim.

Mirror
`serve_machine_link_pair_maker_404_off_503_scope_closed`:
off→404 (untouched endpoint, no claim); open+enabled→prepared
server that serves a full handshake and releases its claim at
link end; scope closed→503 (untouched, no claim); off still
wins over closed; double-close stays 503. CR-labelled
(pair-level maker gate).

Remaining workerd-machine-link legs without mirrors: ML6/ML15
(throwing send/serialize JS-object faults — structural), ML7
`isUpgrade` same-site/path matching (in-process form; binary
route shape covered), ML9 cold-boot resume
(crypto-structural). ML3 (r74), ML16 (r75), ML8 (this slice)
are closed.

## Verification

- Targeted: **10/10** `serve_machine_link_pair*` tests pass
  (incl. new ML8 + r74 ML3 + r75 ML16).
- `cargo test --locked --tests`: **1835 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r76a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **82/82**
  (`/tmp/opencode/r76a-a.log`, `r76a-b.log`, `r76a-c.log`).

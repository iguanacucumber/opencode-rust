# R78 — ML6/ML15 throwing-socket fault tolerance in the pair emulation

Date: 2026-12-16. Base commit `3c00437`.

Upstream legs:

- **ML6** (`workerd-machine-link.test.ts:282-296`): when a pair
  socket's `send` throws, the carrier closes cleanly (1008 to the
  peer) and its receive side ends `Closed` instead of defecting.
- **ML15** (`workerd-machine-link.test.ts:698-753`): throwing
  `serializeAttachment` / `close` during disconnect teardown still
  finishes the 1008 close and releases the machine's place; waking
  dead sockets whose `serializeAttachment`, `deserializeAttachment`,
  `send`, and `close` all throw does not crash (a throwing
  deserialize reads as no attachment; throwing closes on CLOSING /
  OPEN sockets are no-ops).

Rust pair emulation (`src/workerd.rs`, CR-labelled — not wired into
the binary link path per r66): production `WebSocketEndpoint`
methods are already non-panicking on closed sockets. To exercise
the throwing-object paths directly, this slice adds a `#[cfg(test)]`
fault-injection counter (`set_fault_injection(send, serialize,
deserialize, close)`) to `EndpointState`: each positive counter
makes that operation fail (decrementing) instead of taking effect —
send/serialize return `WebSocketError`, deserialize returns
`Value::Null`, close is a no-op. Production behavior is unchanged.

Mirrors:

- `serve_machine_link_pair_send_fault_closes_cleanly` (ML6): after
  the handshake, arming a send fault makes the next server reply
  close the pair with 1008; the peer observes the close and the
  claim is released. The socket send error is caught by the loop's
  existing error branch, which uses the same clean-close taxonomy.
- `serve_machine_link_pair_faults_survive_teardown_and_wake`
  (ML15): (1) serialize+close faults during a bad-message teardown
  still finish 1008 and free the claim; (2) parking an open link,
  arming all faults, and reconciling reads no attachment and refuses
  1008 with the attachment cleared; (3) CLOSING and OPEN endpoints
  with every operation faulting never panic — a throwing close
  leaves readyState untouched, and deserialize/serialize/send return
  null/error.

With ML6/ML15 closed, every workerd-machine-link leg except ML9
(cold-boot resume, crypto-structural: snow transport keys are not
exportable into hibernation attachments) has a CR or BB Rust mirror.
R87 update: ML9 is now closed too (`docs/r87-workerd-cold-boot-resume.md`)
— raw split keys export into the upstream Resumable attachment and a
key-carrying `Transport::restore` rebuilds both AES-GCM CipherStates.

## Verification

- Targeted: **12/12** `workerd::tests::serve_machine_link_pair`
  tests pass (incl. both new ML6/ML15 mirrors).
- `cargo test --locked --tests`: **1839 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r78a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **82/82**
  (`/tmp/opencode/r78a-a.log`, `r78a-b.log`, `r78a-c.log`).

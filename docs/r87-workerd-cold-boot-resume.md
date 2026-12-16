# R87 — ML9 cold-boot resume: exportable Noise transport keys + key-carry restore

Date: 2026-12-16. Base commit `3f2e0c1`.

Closes the last documented workerd-machine-link residual: ML9
cold-boot resume (`workerd-machine-link.test.ts:531-563`). Snow 0.10's
`TransportState` cannot export live keys, but `HandshakeState` can
return the initial split keys with `dangerously_get_raw_split` (the
`risky-raw-split` feature, already in the cached crate). Rust now owns
the AES-GCM transport CipherStates, so snapshots carry keys and nonces
and cold boot can rebuild the transport from its attachment.

## Changes

- `Cargo.toml` / `Cargo.lock`: direct `aes-gcm = 0.10` with
  `default-features = false, features = ["aes"]` (the exact package and
  feature set snow already compiled; Cargo.lock adds only the root
  dependency line). Snow gains the `risky-raw-split` feature.
- `src/machine_noise.rs`:
  - `Handshake` records its role; `into_transport_with_rekey_interval`
    takes `(initiator_to_responder, responder_to_initiator)` raw split
    keys, still validates handshake completion through snow's
    `into_transport_mode`, and builds an owned AES-GCM `Transport`
    (Noise §12.3 nonce `0^32 || BE64`, §4.2 rekey = first 32 bytes of
    encrypting 32 zeros under `2^64-1`, nonce kept). Existing wire
    vectors and rekey tests pin byte-for-byte parity with snow/upstream.
  - `TransportSnapshot` carries `send_key`/`receive_key` plus nonces
    and counters (manual Debug redacts keys); `Transport::snapshot`
    refuses failed ciphers and spent nonces; new `Transport::restore`
    rebuilds state byte-for-byte, rejecting the reserved nonce
    (`InvalidNonce`, upstream `BadNonce`), zero interval and mismatched
    counters.
- `src/tunnel_ws.rs`:
  - `LinkResumeSnapshot` carries both keys and nonces;
    `to_attachment`/`from_attachment[_with_rekey_interval]` implement
    upstream `Link.Resumable` attachment JSON: `{v:1, machine, hello
    (processes:[], links omitted), key?, transport:{send:{key:
    base64url, nonce:"decimal"}, receive:{...}}}`.
  - `MachineLinkResponder::resume(config, snapshot)` restores both
    CipherStates via `Transport::restore` with no live transport, no
    handshake and no wire output. Counters seed from restored nonces
    (`nonce % interval`, upstream `Frames.rekeying`).
- `src/workerd.rs`:
  - `AttachmentKeeper` serializes the upstream attachment shape (keys
    updated on every message boundary, cleared mid-multi-frame and
    while busy).
  - `MachineLinkParked` no longer holds the live responder/transport:
    parked state is only socket + attachment + outcome + store binding
    + configured rekey interval + claims. `resume` reconstructs the
    responder from attachment keys/nonces; invalid/refused attachments
    clear and close 1008.

## Tests

- `src/machine_noise.rs`:
  `restored_transport_carries_on_byte_for_byte_before_and_after_rekey`
  (upstream `machine-noise.test.ts:429-467`: restored copy matches the
  live transport byte-for-byte across automatic/manual rekeys);
  `restore_refuses_spent_nonce_and_spent_snapshot_is_wrong_step`
  (`:469-491`: reserved nonce `InvalidNonce`, spent nonce snapshot is
  `WrongStep`, failed cipher snapshot is `WrongStep`).
- `src/tunnel_ws.rs`:
  `link_resume_snapshot_boundary_and_key_carry_resume` drops the live
  responder/transport, resumes from captured keys/nonces, continues
  frames, and refuses a tampered spent nonce.
- `src/workerd.rs`:
  `pair_link_cold_boot_resumes_across_two_wakes_and_rekeys` (CR mirror
  ML9): verifies attachment shape/keys/nonces, parks and cold-resumes
  twice with zero wire output, exchanges frames across rekey thresholds
  (interval 3), advances attachment nonces and releases the claim.

Remaining `workerd-machine-link`/`workerd.test.ts` file-level waivers
stay structural (in-memory JS WebSocketPair/ServiceGraph/TestClock SUT;
the binary workerd profile still has no DO socket hibernation for the
`configLocation`-skip wake leg). Remaining documented product residual
list shrinks to machine-link bufferedAmount progress, voice dynamic
credential-derived catalog, and revert staging boundary.

## Verification

- Targeted: `machine_noise` **19/19**, `tunnel_ws::` **54/54**,
  `workerd::tests::` **30/30**.
- `cargo test --locked --tests`: **1863 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r87a-cargo-tests.log`).
- Debug build `CARGO_BUILD_JOBS=2 cargo build --locked` exit 0
  (`/tmp/opencode/r87-build.log`).
- Upstream runners, exit 0 each: A **64/64**
  (`/tmp/opencode/r87a-upstream-a.log`), B **42/42**
  (`/tmp/opencode/r87a-upstream-b.log`), C **82/82**
  (`/tmp/opencode/r87a-upstream-c.log`).

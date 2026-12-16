# R62 — Machine-link re-assessment: waiver stands, live-gap mirrors + oversized fix

Date: 2026-12-16. Base commit `a9e7ed1`.

Fresh leg-by-leg re-assessment of `machine-link.test.ts` (25 tests:
14 `it.live`, 11 `it.effect`). Verdict: **file-level permanent
waiver stands**, but the prior blanket-XL reasoning was partly
stale — the 12 live wire legs are bridgeable in principle, while
11 TestClock legs and 5 direct-`carrier()/upgrade()/keepalive()`
legs are structural:

- `waits("Link.serve", …)` counts TS `Effect.sleep` begun in a span;
  bridged to Rust the count stays 0 and `until()` hangs. No seam
  short of fabricating TS objects/virtual clock in Rust fixes it.
- `made()/sockets/most()/waits()` counters, `readyState`,
  `bufferedAmount`, logger fiber annotations: TS-object assertions
  with no wire surface.
- Direct legs (`pair()` short-frame drop, `controlled()` carrier
  order/stall/keepalive boundaries) exercise the pre-Noise
  `Transport` interface; Rust ingress is Noise-first and would
  refuse raw carrier frames at handshake.

Chosen path (c): keep the waiver, close the named live-behavior
gaps with mirrors in `tests/official_experimental.rs` (all reuse
the existing black-box Noise helpers):

1. `machine_link_oversized_first_message_too_big_leg` (:616) —
   **product fix**: link upgrade now sets
   `max_message_size(65_535)` (upstream `ws` maxPayload), so a
   65536-byte first message is refused at the WS layer. Wire
   outcome is prompt EOF (1006) rather than an explicit 1009
   close frame — upstream tolerates either at this leg; pre-fix
   behavior was a 1008 Noise refusal, which the leg rejects.
2. `machine_link_reconnect_flag0_and_spent_secret_leg` (:407) —
   invite spends on first admission (hello-accept persists
   pairing); same key flag-0 reconnect welcomed; fresh key with
   the spent secret refused bare 1008.
3. `machine_link_stranger_flag0_refused_leg` (:435) — unknown key
   flag-0 refused 1008, machine stays `unpaired`.
4. Impostor rows appended to `machine_link_nonupgrade_404_shape_matrix`
   (:65-67 plus query/case rows): `//evil.example…` and
   `/x/../…` paths 404, `?from=worker` upgrades 101,
   `Connection: keep-alive, UPGRADE` upgrades 101.
5. `machine_link_embedded_no_password_shape` (:517 embedded half):
   plain GET 404, upgrade 101 without credentials.

Deferred, recorded as product gaps (not mirrors): send-stall 60s
termination (upstream carrier bufferedAmount watchdog; Rust
`ws.send().await` unbounded — L, needs a split-pump progress
watchdog), 5s close-grace drain on Link close, per-read vs total
handshake deadline boundary. (r63 update: send-stall watchdog
implemented — `docs/r63-link-stall-watchdog.md`.)

Also fixed en route (r61, same session): `find_shim_global_dir`
selection was walk-order dependent on mtime ties (CI flake) —
configured and empty candidates now tracked separately, config
preferred.

Official attrs: 399 → 406 total, 396 → 403 active, 3 pending
unchanged (new legs are +4 active, no ignores added).

## Verification

- Targeted: 6 machine-link legs pass (`/tmp/opencode/r62a` targeted
  run in commit history: oversized/reconnect/stranger/embedded/
  matrix/interop).
- `cargo test --locked --tests`: **1818 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r62a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r62a-a.log`, `r62a-b.log`, `r62a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).

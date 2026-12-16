# R52 — Persistent-PTY handoff seam in Rust

Date: 2026-12-16. Base commit `d1b71c2`.

`persistent-pty-handoff.test.ts` (was NOT-RUN, 11 tests) drives
`makePersistentPtyHandoff` in-process with fake prepare/discard/pty
closures and `TestClock`: begin-before-prepare ordering, failure
clear+retry, clear-before-discard, cap matrix (explicit/null/default by
prepare result), single-flight, shutdown reset. Rust mirrors already
existed for the HTTP path; this slice adds per-instance decisions:

- Rust seam `POST /__rust_shim/pty_handoff` over per-instance state:
  `make` (timeout kind), `begin` (leader/follower/cached),
  `prepared` (capMs + exact timeout message), `complete`
  (success caches / failure resets), `shutdown` (reset).
- Shim `handlers/persistent-pty-handoff.ts` (env-gated
  `RUST_SHIM_PTY_HANDOFF=1`, default-off pristine): sync curl transport
  (auth precedent, TestClock-safe); choreography begin→local signal
  begin→local prepare→seam cap→local pty under `Effect.timeoutOrElse`
  failing with the Rust message→seam complete; failure resets
  clear-before-discard locally then reports failure. Local
  `cachedInvalidateWithTTL` kept (single-flight/TTL).

Accepted divergence: `prepare`/`pty` closures and the local signal
execute TS-side (test-owned; cannot remote-execute); Rust owns
begin/cap/reset decisions. Transport failure throws loud.

Test: `official_pty.rs::pty_handoff_seam_decisions`.

NOT-RUN 12→11, C runner 53→64 (23 files).

## Verification

- `scripts/upstream-c.sh persistent-pty-handoff`: **11 pass / 0 fail**
  (43 expects).
- `cargo test --locked --tests`: **1805 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r52a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **64/64**
  (`/tmp/opencode/r52a-a.log`, `r52a-b.log`, `r52a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 23 / NOT-RUN 11.

# R48 — RemoteAccessDenied seam (ServerProcess leg)

Date: 2026-12-16. Base commit `cbc74d8`.

## Change

`remote-access.test.ts` leg 3 calls `ServerProcess.start` in-process and
asserts its returned `remoteAccessDenied` equals the upstream policy
message (so the CLI skips tunnel setup). Legs 1–2 (pair deny/allow over
HTTP) were already Rust-served. Leg 3 previously ran `startRealServerBoot`
(real TS graph computing `RemoteAccess.make`) because `upstream-c.sh`
clears `RUST_SHIM_PROCESS`; with the process shim enabled, the shim
hardcoded `remoteAccessDenied: Effect.succeed(undefined)`.

Now, with `RUST_SHIM_PROCESS=1` for this file (same per-file gate as
client-mcp):
- Rust seam `POST /__rust_shim/remote_access_denied` returns
  `{"denied": <message|null>}` computed by
  `pairing::remote_access_denied_message` over
  `config::policy_documents(&s.directory)` — the identical source the
  pair gate uses in `pair_create`.
- Shim `process.ts` spawns the dedicated child with `testSeams: true`,
  probes the seam eagerly (Basic auth when a password is configured),
  and reports the probed value; probe failure stops the child and falls
  back to the real boot instead of synthesizing an answer.

Test: `official_security.rs::remote_access_denied_seam_reports_policy`
(deny → exact message, allow → null, seams-off → 405 fallback).

## Verification

- `scripts/upstream-c.sh remote-access`: **3 pass / 0 fail** (12 expects).
- `cargo test --locked --tests`: **1797 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48k-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48k-a.log`, `r48k-b.log`, `r48k-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).

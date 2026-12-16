# R51 — Auth + defect-response seams in Rust

Date: 2026-12-16. Base commit `f24ae2f`.

## Auth

`auth.test.ts` (was NOT-RUN) drives the synchronous `ServerAuth` pure
functions in-process (authorized/required, session issue/verify, file
tickets, empty/non-canonical rejection). The Rust `pairing` port was
already exact; a new pure `pairing::authorized` plus the env-gated seam
`POST /__rust_shim/auth` expose each op statelessly with per-request
config. The shim (`auth.ts`, default-off) delegates synchronously via
`Bun.spawnSync(curl)` with a temp-file body (spawnSync stdin proved
unreliable); transport failure throws — no silent local fallback.

Test: `official_security.rs::auth_seam_cases`.

## Defect-response

`defect-response.test.ts` (was NOT-RUN) induces real SQLite defects on
the server's own connection (page cap → SQLITE_FULL on prompt write;
TEMP shadow table → generic 500; log redaction of credential query
params). Now:

- Fixture `serveRoutes` gated branch (`RUST_SHIM_DEFECT_RESPONSE=1`)
  spawns a dedicated Rust per boot (dies without one — no shared-server
  fallback) and provides a fake `Database.Service` whose `run(sql)`
  reports to the seam.
- Rust seam `POST /__rust_shim/defect` allowlist-executes the three
  statements on Rust's own connection (page cap; TEMP `sessions` shadow
  + arm flag; drop + clear) and computes redacted routes via the
  production `defect_redacted_route`. `get_session` DB-reads only while
  the shadow is armed, so the failure is real SQL surfaced through the
  existing defect middleware.
- Leg 3 log bridge: fixture handler, on a 500 with a ref and a
  test-supplied `Logger.CurrentLoggers` context, re-emits
  `request failed` annotated `{ref, route}` (route from the Rust seam)
  into the test logger before returning the untouched response.
  Accepted divergence (r50 precedent): log emission stays TS-side;
  Rust owns body/ref/redaction and also logs to its own stdout.

Test: `official_security.rs::defect_seam_shadow_and_page_cap`.

NOT-RUN 15→13, C runner 44→51 (21 files).

## Verification

- `scripts/upstream-c.sh auth`: **4 pass / 0 fail**.
- `scripts/upstream-c.sh defect-response`: **3 pass / 0 fail**.
- `cargo test --locked --tests`: **1803 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r51a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **51/51**
  (`/tmp/opencode/r51a-a.log`, `r51a-b.log`, `r51a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 21 / NOT-RUN 13.
- Shim snapshot regenerated incl. `auth.ts` (8 files).

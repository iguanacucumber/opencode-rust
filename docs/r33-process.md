# R33-2 process.test.ts gated reverify (post raw-guard)

Scope: docs only. New file this doc; **no edits** to shim (`process.ts`),
`src/`, tests, or `scripts/upstream-a.sh`. Reverify of
`docs/r32-process.md` after the raw-target guard landed in HEAD
`64152f0` (`feat(parity): noise link transport, raw-target guard, handoff`).
`bun` always `nice -n 10`; cargo only under flock because binary was stale
(`target/debug/opencode-rust` 17:20 < `src/main.rs` 17:26:07, HEAD commit
17:26:17; `flock -w 1800 /tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2
nice -n 10 cargo build`, 9.86s → binary 17:27:35).

## Counts

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| Ungated baseline (`RUST_SHIM_PROCESS` unset) | 4 | 0 | 147 | 1.54s (bun 1439ms) |
| Gated `RUST_SHIM_PROCESS=1`, shared `RUST_TEST_URL=http://127.0.0.1:14378` | **4** | **0** | **147** | 0.88s (bun 794ms) |
| r32 gated (for delta) | 3 | 1 | 144 | 0.79s |

Commands (cwd `/home/user/projects/opencode-rust` for shared server, then
`/tmp/opencode/upstream/packages/server`; logs
`/tmp/opencode/r33-process/{ungated,gated,t1,t2,t3,t4}.log`):

```bash
# shared Rust server: OPENCODE_RUST_PORT=14378, temp DB /tmp/opencode/r33-process/shared.db
# (/api/info 200 before each run set; killed after)
env -u RUST_SHIM_PROCESS -u RUST_TEST_URL -u RUST_BIN \
  nice -n 10 bun run ../core/script/test.ts test/process.test.ts
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14378 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
  RUST_SHIM_DEBUG=1 nice -n 10 bun run ../core/script/test.ts test/process.test.ts
# per-test: same gated env + `-t '<name substring>'`
```

## Eligibility (unchanged from r32)

`shimEligible` (`process.ts:71-79`, upstream checkout) requires gate env,
`!transform`, `!remoteURLs`, loopback host, port `undefined|0`, DB
`undefined|:memory:|absolute`, and a `Scope`. Ineligible → real TS boot
(`process.ts:79`); dedicated-spawn failure → TS fallback (`process.ts:97`).
Eligible starts spawn per-start Rust (`spawnDedicatedRust`, `fetch.ts:358`
debug line) on ports 14601+ with temp DB — shared URL on 14378 is routes-shim
fallback only, never used for these tests' starts. No fallback occurred below
(both eligible tests logged spawn + listening).

## Per-test verdicts

Gated full run spawned exactly 2 dedicated Rust processes (14601 = T2,
14602 = T4). Isolated gated runs confirm attribution; expect() counts sum
117+23+2+5 = 147 = full-run total.

| # | Test (`process.test.ts`) | Gated | expect() | Spawn evidence | Classification |
| --- | --- | --- | ---: | --- | --- |
| 1 | `authenticates API requests behind the frontend transform…` (:9) | PASS | 117 | **none** (isolated log: no `[rust-shim]` line) | **TS-boot vacuous** — `transform` arg (:22-29) fails `!transform` (`process.ts:73`); transform is the SUT (r32 §3, structural) |
| 2 | `pairing links sign in browsers with a cookie and API clients with a token` (:172) | PASS | 23 | `spawning … on http://127.0.0.1:14601` + `opencode-rust listening on http://127.0.0.1:14601` | **Rust-served via dedicated spawn** |
| 3 | `server info lists remote URLs…` (:245) | PASS | 2 | **none** (isolated log: no `[rust-shim]` line) | **TS-boot vacuous** — `remoteURLs` closure (:252) fails `!remoteURLs` (`process.ts:74`); callback is the SUT (r32 §3, structural) |
| 4 | `rejects raw path-traversal ticket smuggling…` (:287) | PASS | 5 | `spawning … on http://127.0.0.1:14601` + `listening …:14601` (isolated); 14602 in full run | **Rust-served via dedicated spawn** — all 5 raw legs pass |

Spawn evidence (gated full run, `gated.log:4-7`):

```
[rust-shim] spawning /home/user/projects/opencode-rust/target/debug/opencode-rust for /tmp/opencode/upstream/packages/server on http://127.0.0.1:14601 (db /tmp/oc-…/opencode-rust-shim-db-Bea68S/opencode-rust.db)
INFO opencode_rust: opencode-rust listening on http://127.0.0.1:14601 db=…
[rust-shim] spawning … on http://127.0.0.1:14602 (db /tmp/oc-…/opencode-rust-shim-db-FvL799/opencode-rust.db)
INFO opencode_rust: opencode-rust listening on http://127.0.0.1:14602 db=…
```

Isolated runs reproduce the same pattern per test: T2 and T4 each log one
spawn+listening pair on 14601; T1 and T3 log none. Ungated all 4 pass on real
TS boot (147 expect) — identical expect total to gated, so no leg is skipped
under gate this time (r32 gated reached only 144 behind the T4 leg-2 abort).

## T4 raw legs: guard landed in 64152f0, now passes

Rust now has the `rawRequestURL` equivalent r32 §4 prescribed:
`is_malformed_origin_path` (`src/main.rs:2137`, `//` prefix, `[;#\\]`/control
bytes or malformed `%` in pre-`?` pathname, dot segments via
`is_dot_segment` :2098), `is_non_origin_form_target` (:2087, absolute/
authority/asterisk forms), applied in `cors_and_site_middleware` (:2283
comment, :2326 marks `MalformedRawTarget`; SPA fallback 404s marked requests
:1688) after the cross-site check, so cross-site malformed targets still get
403. Unit matrix `raw_target_classification_matches_upstream` (`main.rs:2712+`)
and in-crate raw-`TcpStream` mirrors `raw_target_guard_password_server` /
`raw_target_guard_no_password_server` (`tests/official_security.rs:1236,1348`;
r32 §4 step 4, landed in HEAD) pin the same legs independently.

Result: T4 isolated gated PASS, 5 expect() = all 5 legs — 401 (`;` ticket
smuggle), 401 (`%2e%2e` traversal), 401 (`//a:b/api/info` no auth), 404
(`//a:b/api/info` auth), 403 (`//api/info` auth cross-site navigate)
(`process.test.ts:287-320`). This closes r32's first failure (test:307
Expected 401 Received 200 SPA HTML).

## T2 pairing: still Rust-served; mirror status changed since r32

T2 isolated gated PASS (23 expect) via dedicated spawn — browser redeem
302 + `Set-Cookie: opencode_session_<port>=…; Max-Age=34560000; Path=/;
HttpOnly; SameSite=Lax`, reuse/tamper/cross-origin 401s, API token redeem
(r32 §3 leg table unchanged). Mirror status at HEAD, vs r32 §3/§7.3:

- **Cookie-verify legs now mirrored in-crate:**
  `session_cookie_hmac_auth_matches_upstream`
  (`tests/official_experimental.rs:2869`) — known-token cookie 200,
  same-origin 200, cross-origin 401, tampered 401, wrong-port 401,
  token-as-Basic 200. (r32 §3 checked only `official_security.rs`.)
- **API redeem legs mirrored** (pre-existing): `official_security.rs:783`,
  `official_mcp.rs:788,801`.
- **Browser-redeem wire legs still not HTTP-mirrored:** the 302 `Location: /`
  + `Set-Cookie` attributes on `Accept: text/html` redeem and the reused-code
  401 text (`opencode pair`, `pairing.rs:138`) are pinned only at unit level
  (`session_set_cookie` format `pairing.rs:286,1127-1131`; failed-message
  assert `pairing.rs:1192`). No in-crate test drives that branch over HTTP;
  this gated T2 pass remains their only wire evidence.

## What is Rust-served under gate, in one line

T2 + T4 fully (28 of 147 expect); T1 + T3 zero Rust coverage (119 of 147
expect, TS-boot passes). Gated 4/4 overstates Rust evidence 2:1 in test
count — read as 2 genuine Rust passes, 2 vacuous TS passes.

## Recommendation: stay NOT-RUN in A runner (one blocker left)

No runner edits made. Per r32 §7 criteria, evaluated against HEAD:

1. **r32 §7.2 (raw guard + in-crate mirror): DONE.** `main.rs:2087-2148,2283+`
   landed in 64152f0; T4 gated pass verified above; raw-socket mirrors at
   `official_security.rs:1236,1348`. The file-level FAIL blocker is gone.
2. **r32 §7.3 (port T2 browser-cookie legs to in-crate mirror): PARTIAL.**
   Verify legs mirrored (`official_experimental.rs:2869`), but browser-redeem
   mint legs (302/Location/Set-Cookie attrs/reuse-text over HTTP) remain
   unit-only. This was a stated precondition ("only then" add, r32 §7.4), and
   it is the one remaining item — S–M, single test in `official_security.rs`
   driving `Accept: text/html` redeem + cookie reuse.
3. **Vacuous-leg credit (r32 §5/§7.4):** adding `process` to `FILES` in
   `scripts/upstream-a.sh` would report file PASS and +4 pass in totals/
   baseline JSON, of which T1/T3 are TS-boot (119/147 expect). A header
   comment annotation does not change those totals, which are quoted as Rust
   parity evidence in round summaries — the false credit r32 warned against,
   now with a green file hiding it instead of a red one exposing it.

**Flip condition:** land r32 §7.3's remaining browser-redeem HTTP mirror,
then add annotated per r32 §7.4 — expected gated 4/0/147, with runner-doc
annotation: *"process.test.ts: T2/T4 Rust-served via dedicated spawn;
T1/T3 vacuous under gate (transform/remoteURLs TS-boot, structural)"*.
Until then the gated evidence above stands as the record; re-running this
probe costs <1s gated.

T1/T3 classification is permanent/structural (r32 §3): no eligibility tweak
makes them Rust-backed without losing the callback-under-test.

## Verification

- Ungated 4/0/147 (`ungated.log`); gated 4/0/147, spawns 14601+14602
  (`gated.log:4-7`); isolated gated T1 1/0/117 no-spawn, T2 1/0/23 spawn,
  T3 1/0/2 no-spawn, T4 1/0/5 spawn (`t1.log`–`t4.log`).
- Delta vs r32 gated 3/1/144: T4 leg-2 failure gone, gated expect back to
  full 147. Binary rebuilt under flock before runs (stale vs HEAD, see Scope).
- No leaks: shared 14378 (pids from both run sets) killed; no listeners on
  14378/146xx after runs (`ss` check). Own changes: only this new doc.

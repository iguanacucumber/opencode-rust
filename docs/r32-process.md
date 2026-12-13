# R32-5 process.test.ts probe

Scope: docs only. New file this doc; **no edits** to upstream `process.ts`
(candidate tweak assessed in §6, rejected; default no-edit stands), no runner
edits. `bun` always `nice -n 10`; cargo only under flock because binary stale
(`target/debug/opencode-rust` 16:58 < `src/main.rs` 17:04 at start;
`flock -w 1800 /tmp/opencode/cargo-bench.lock env CARGO_BUILD_JOBS=2 nice -n 10 cargo build`, 9.26s incremental).

## Counts

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| Ungated baseline (`RUST_SHIM_PROCESS` unset) | 4 | 0 | 147 | 1.33s |
| Gated `RUST_SHIM_PROCESS=1`, shared `RUST_TEST_URL=http://127.0.0.1:14379` | 3 | 1 | 144 | 0.79s |

Commands (cwd `/tmp/opencode/upstream/packages/server`, logs `/tmp/opencode/r32-process/{ungated,gated}.log`):

```bash
env -u RUST_SHIM_PROCESS -u RUST_TEST_URL -u RUST_BIN nice -n 10 bun run ../core/script/test.ts test/process.test.ts
RUST_SHIM_PROCESS=1 RUST_TEST_URL=http://127.0.0.1:14379 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust RUST_SHIM_DEBUG=1 \
  nice -n 10 bun run ../core/script/test.ts test/process.test.ts
# per-test: same gated env + `-t '<name substring>'`
```

Shared server: fresh pid 1445308 on 14379, temp DB `/tmp/opencode/r32-process/shared.db`,
`/api/info` 200. Note process shim does **not** use shared URL for eligible
starts: `spawnDedicatedRust` (`fetch.ts:266`) spawns per-start Rust on ports
14601+ with temp DB when `database.path=":memory:"` (`dbPath=undefined`,
`process.ts:70`, `fetch.ts:297-304`), password/version via env
(`fetch.ts:338-340`); shared URL is only routes-shim fallback. Dedicated-spawn
failure would fall back to TS boot (`process.ts:97`) — no fallback occurred
(both eligible tests logged `[rust-shim] spawning … listening`, and T4 failure
below is Rust-shaped `200` HTML, see §4).

## Eligibility map (current shim, `process.ts:71-79`)

`shimEligible` requires gate env, `!transform`, `!remoteURLs`, loopback host,
port `undefined|0`, DB `undefined|:memory:|absolute`, and a `Scope`.
Ineligible or dedicated-failure → `startRealServerBoot(startUpstream(...))`
(real TS graph in the bun process, `process.ts:79,97`).

| # | Test (start shape) | Eligible? | Why |
| --- | --- | --- | --- |
| 1 | `authenticates API requests behind the frontend transform…` (test:9; transform arg test:22-29) | **No** | `!transform` fails (`process.ts:73`) |
| 2 | `pairing links sign in browsers with a cookie and API clients with a token` (test:172; plain start test:174-182) | **Yes** | No transform/remoteURLs, loopback, port 0, `:memory:` |
| 3 | `server info lists remote URLs…` (test:245; remoteURLs arg test:252) | **No** | `!remoteURLs` fails (`process.ts:74`) |
| 4 | `rejects raw path-traversal ticket smuggling…` (test:287; plain start test:289-294) | **Yes** | Same shape as T2 |

Gated full run spawned exactly 2 dedicated Rust processes (14601, 14602) —
T2 and T4. Per-test isolated gated runs confirm attribution (spawn line only
for T2/T4; none for T1/T3).

## Per-test verdicts

| # | Test | Gated | Classification | First failure / note |
| --- | --- | --- | --- | --- |
| 1 | frontend-transform auth/CORS/preflight/SSE-fallback | PASS | **TS-boot vacuous** (no spawn) | Transform callback is the SUT (structural, §3) |
| 2 | pairing cookie + token | PASS | **Rust-served via dedicated spawn** | Real Rust evidence (§3) |
| 3 | remote URLs in `/api/info` | PASS | **TS-boot vacuous** (no spawn) | `remoteURLs` closure is the SUT (structural, §3) |
| 4 | raw `node:net` smuggling | FAIL | **Rust-served via dedicated spawn** | test:307 leg 2: expected 401, received 200 (§4) |

Ungated all 4 pass on real TS boot (147 expect). Gated 144 expect = 147 − 3
unreached T4 legs behind the leg-2 abort.

## 3. T1/T3 structural; T2 pairing legs now Rust-served

**T1 (structural).** Test passes a frontend `transform` (test:22-29): paths
`/api`, `/api/**`, `/openapi.json` delegate to the API app
(`yield* api`), everything else returns `raw(fallback)` (1 KB text). The
exclusion is load-bearing, not conservative: shim return stubs
`updateAvailable`/`updated` as `Effect.void` (`process.ts:112-113`), so the
SSE legs (test:109-112, `installation.update-available`/`updated` via Bus
publish, `process.ts:248-250` upstream) cannot pass against Rust; the
`/missing` leg expects `content-encoding: br` + `vary: accept-encoding`
(test:123-127) from in-process `HttpMiddleware.compression()` around the
transform (`process.ts:182-186`), which a dedicated spawn never builds;
`cors:[…]` origins (test:17) are also dropped by `spawnDedicatedRust` (no
cors parameter — localhost origins would pass Rust-side via
`main.rs:1704`, configured `192.168.1.10:3001`/`example.com` would not).
Gated PASS is honest upstream-TS evidence only.

**T3 (structural).** 4th arg `() => remote.urls` (test:252) closes over a
mutable array the test rewrites between requests (test:263-264); `/api/info`
`urls` must reflect it per-request. Rust `info` urls are static
`[http://127.0.0.1:{port}]` (`main.rs:154`). Callback cannot cross the
process boundary; gated PASS is TS-boot only.

**T2 (Rust-served, all legs pass).** Direct-`ServerAuth` use in this file is
constant-only: `ServerAuth.SESSION_COOKIE_SECONDS` (test:212). The r19 HMAC
parity (`src/pairing.rs:181-216` mirroring `auth.ts:54-65,87-110`) is what
now serves the wire legs — specifically the browser-cookie mint/verify pair
plus tamper/cross-origin rejection:

| Leg (test lines) | Rust mechanism |
| --- | --- |
| unauth `POST /api/pair` → 401 + `www-authenticate: Basic realm="Secure Area"` (:195-197) | auth gate + challenge when `sec-fetch-mode` absent (`main.rs:2073-2088`) |
| `/api/info` + `sec-fetch-mode: cors` unauth → 401, no challenge (:199-201) | same, mode ≠ navigate/absent (`main.rs:2081-2087`) |
| pair → 200 `{code, expires_in:300}` (:187-192,204) | `pair_create` (`main.rs:76-81`), `PairingStore::create_at` (`pairing.rs:364`) |
| browser redeem (`Accept: text/html`) → 302 `Location: /` + `Set-Cookie: opencode_session_<port>=…; Max-Age=34560000; Path=/; HttpOnly; SameSite=Lax` (:205-212) | `pair_connect` browser branch (`main.rs:96-101`), `issue_session` HMAC (`pairing.rs:181-188`), `session_set_cookie` (`pairing.rs:286-291`) |
| reused browser code → 401 text contains `opencode pair` (:215-217) | `pair_connect_failed(true)` (`main.rs:106,112-119`; message `pairing.rs:138`) |
| cookie → `/api/info` 200; cookie + same origin 200 (:219-220) | `session_cookie_authorized` + `verify_session` (`pairing.rs:200-216,263-273`; gate `main.rs:2067-2072`) |
| cookie + `Origin: http://127.0.0.1:1` → 401 (:221) | origin-host ≠ request-host reject (`pairing.rs:254-272`) |
| tampered cookie (`${cookie}x`) → 401 (:222) | HMAC mismatch (`pairing.rs:214-215`) |
| API redeem (no html Accept) → 200 `{token}`, token-as-Basic-password → 200 (:224-231) | `redeem` random hex token retained in store (`pairing.rs:395-403`), accepted via `validate_token` (`main.rs:1843-1853`) |
| reused API code → 401; unknown code → 401 (:232-233) | every redeem error → 401 (`main.rs:103-107`) |

Caveats, neither exercised by this file: (a) Rust API token is store-random
hex (400-day in-store TTL), upstream's is the HMAC session token itself —
same-process Basic use passes either way; cross-restart portability is
covered only by in-crate `pairing.rs` unit tests mirroring
`auth.test.ts`. (b) `models:{fetch:false}` (test:181) is dropped by the
shim (no parameter); Rust pair handlers read managed policy from the
dedicated server dir (`main.rs:77,84`). Passes here; silent-drop hazard
noted in §6.

API-token and pair-shape legs already have in-crate mirrors
(`tests/official_security.rs:783` token-as-password, `tests/official_mcp.rs:788,823`
shape/unknown-401); browser-cookie legs (302/attrs/tamper/cross-origin/reuse
text) have **no** in-crate mirror — this gated T2 pass is currently their
only Rust evidence.

## 4. T4 raw `node:net` legs: parsing parity, not cross-spawn smuggling

`rawHttpStatus` (test:268-285) opens a fresh TCP connection per leg and
writes the request-target **literally** (`GET {rawTarget} HTTP/1.1`,
`Connection: close`), capturing only the status line. No pipelining, no
second request on the connection, no cross-boundary reuse — nothing is
smuggled *between* dedicated spawns. What it asserts is pre-router
request-target parsing parity: `fetch`/WHATWG-URL would normalize `//`,
`%2e%2e`, and `;` before sending, so only a raw socket can present them.
Upstream defenses under test: `rawRequestURL` (`process.ts:347-354`) —
reject (→ `undefined` → dispatch requires auth, else 401, `process.ts:330-339`)
when target doesn't start `/`, starts `//`, pathname (pre-`?`) contains
`[;#\\]`, or any segment is `.`/`..`/`%2e`-form — plus `RequestSite`
slash-collapse (`request-site.ts:26-34`) feeding the cross-site 403.

Rust has no `rawRequestURL` equivalent: auth gate keys on
`req.uri().path()` starting exactly `/api/` (`main.rs:2047`), ticket
exemption on exact route equality (`main.rs:2028-2036`), and unmatched
non-`/api` GET/HEAD falls through to SPA fallback HTML 200
(`main.rs:1674-1699`). Direct raw probe (same binary, password-protected
instance on 14380, all 5 legs + controls; `/tmp/opencode/r32-process/rawprobe.py`):

| Leg | Target / headers | Upstream | Rust (probe) | Match? |
| --- | --- | --- | --- | --- |
| 1 (:300) | `/api/experimental/machine/file/read;path=…&a=/../read?ticket=1`, no auth | 401 | 401 `UnauthorizedError` | ✓ (coincidence: `/api/` prefix + exact-route ticket miss, not `;` rejection) |
| 2 (:305) | `/x/%2e%2e/api/experimental/machine/file/read?…&ticket=1`, no auth | 401 | **200 SPA HTML fallback** | ✗ **first gated failure (test:307)** |
| 3 (:308) | `//a:b/api/info`, no auth | 401 | **200 SPA HTML** | ✗ (masked by leg-2 abort in bun run) |
| 4 (:309) | `//a:b/api/info`, Basic auth | 404 | **200 SPA HTML** | ✗ (masked) |
| 5 (:312-318) | `//api/info`, auth + `Sec-Fetch-Site: cross-site` + `navigate` | 403 | 403 `ForbiddenError` | ✓ (`request_pathname` slash-collapse, `main.rs:1860-1891,2093`) |

Controls: `/api/info` no-auth 401, auth 200 JSON; canonical
machine-file-read with `ticket=1` → 401 "File ticket is invalid…" — leg 2's
200 is fallback HTML, not file content or a lenient ticket accept. Still a
real parity/security-relevant divergence: malformed targets that upstream
forces through auth (and 404s when authorized) get unauthenticated 200 HTML
from Rust, and any future non-`/api`-prefixed route would inherit the hole.

**Recipe for Rust owner (record only, `src/main.rs` middleware; S–M):**
1. Add raw-target guard mirroring `process.ts:347-354` on the undecoded
   `req.uri().path()` (hyper preserves `//`/`%2e` verbatim, per probe):
   empty/not-`/`/`//`-prefixed, `[;#\\]` in pre-`?` pathname, or segment
   matching `^(?:\.|%2e){1,2}$` (case-insensitive) ⇒ malformed.
2. Malformed ⇒ require auth exactly as upstream dispatch: unauthorized →
   401 `UnauthorizedError` (challenge rule as `main.rs:2081-2087`);
   authorized → must reach 404, i.e. bypass SPA fallback (mark via request
   extension checked in `fallback`, `main.rs:1682`).
3. Ordering: keep cross-site rejection effective for malformed targets
   (leg 5; upstream `RequestSite` wraps dispatch). Run guard after
   `is_cross_site_api_request` (`main.rs:2093`) or exempt its 403 path, so
   unauth cross-site `//api/…` stays 403 not 401.
4. Mirror: raw-`TcpStream` legs in-crate (pattern
   `tests/official_pty_socket.rs`) asserting statuses 401/401/401/404/403.

## 5. What is Rust-served under gate, in one line

T2 fully; T4 legs 1+5 pass, 2/3/4 fail (only leg 2 visible in bun run);
T1/T3 zero Rust coverage (TS-boot passes). Gated 3/4 "pass" overstates Rust
evidence 2:1 — read as 1 genuine pass, 1 genuine fail, 2 vacuous.

## 6. Optional one-line shim tweak: none applied (candidates rejected)

| Candidate | Verdict |
| --- | --- |
| Drop `!transform` (`process.ts:73`) | Reject: converts honest TS pass to Rust fail at SSE `updateAvailable` stub (`process.ts:112`) / `br` compression legs; transform is SUT |
| Drop `!remoteURLs` (`process.ts:74`) | Reject: Rust info urls static (`main.rs:154`); first assert (test:262) fails immediately; callback uncrossable |
| Add `!options.models` / `!options.cors` / `!options.fetch` exclusions | Reject: no test in this file needs it; `!options.models` would *lose* T2's genuine Rust pass (`models:{fetch:false}` dropped-but-harmless). Record hazard: shim silently drops `cors`/`models`/`fetch`/`simulation` options generally — audit per-file, don't blanket-exclude |
| Fix T4 in `process.ts` | Impossible by construction: dedicated spawn bypasses TS `dispatch`/`rawRequestURL` entirely; fix belongs in Rust middleware (§4 recipe) |

Probe proves no eligibility tweak is needed or safe; `process.ts` untouched.

## 7. Recommendation: stay NOT-RUN (do not add to A runner)

1. **Now:** keep `process.test.ts` out of `scripts/upstream-a.sh`. Adding it
   gated today yields file FAIL (T4 leg 2) — honest signal, but the 3
   passes misreport (2 vacuous TS-boot), and A-runner green would block on a
   Rust middleware fix that belongs to `src/main.rs`, not the shim.
2. **First:** land §4 raw-guard recipe (S–M, `src/main.rs`), verified by
   in-crate raw-socket mirror legs.
3. **Also:** port T2 browser-cookie legs into `tests/official_security.rs`
   mirror (S–M; API-token/shape legs already mirrored) so cookie evidence
   survives independent of upstream-file status.
4. **Only then** optionally add to A runner — expected gated 4/0, but with
   runner-doc annotation "T1/T3 vacuous under gate (transform/remoteURLs
   TS-boot)". Permanent classification of T1/T3 legs: structural.

## Verification

- Ungated 4/0/147 (`ungated.log`); gated 3/1/144, first failure test:307
  Expected 401 Received 200 (`gated.log`); isolated gated runs reproduced
  per-test attribution (spawn only T2/T4).
- Direct raw probe on password instance: legs 1,5 pass; 2,3,4 → 200 SPA
  HTML (`rawprobe.py` output §4).
- No leaks: shared 14379 + probe 14380 killed; no listeners on
  14379/14380/146xx after runs. Own changes: only this new doc
  (parallel sessions were editing `src/`/`tests/` concurrently; probe runs
  used the 17:07 flock-built binary).

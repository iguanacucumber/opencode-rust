# Round 10 — security audit: auth middleware, pairing, location gates

Static, read-only audit. No server run, no real credentials used, no
`auth.json`/`service.json` read (code search in `src/` finds no reference
to either file). Snapshot: `src/main.rs` md5
`a72e4b890563764e6ecc018e482a54cf` (1706 lines) at audit time;
`src/main.rs` was edited by parallel workers during the audit
(1322 → 1706 lines), so re-check by symbol name after r10-3 settles.

## Status note — cross-site check (r10-3 PENDING)

Per brief, r10-3 is **in progress**. At audit start the new helpers
(`decode_basic_credential`, `credential_authorized`,
`is_cross_site_api_request`, `request_pathname`) existed in `main.rs`
but were **not wired** into `cors_and_site_middleware`; during the audit
the wiring landed (middleware now calls them). This audit did **not**
run the server or tests (docs-only constraint), so r10-3 is recorded as
**pending verification**, not closed: integrator must re-run the
`official_security` request-site cases and the `official_r10`
cross-site pin (`tests/official_r10.rs:485-506`) once r10-3 settles,
and re-verify the line refs below. Residual gaps in the landed logic
are finding F6.

## How auth actually works (`cors_and_site_middleware`, `src/main.rs:1280-1378`)

- Server password: `OPENCODE_RUST_PASSWORD` only, read once at startup,
  empty treated as unset (`src/main.rs:1448`). Stored as
  `AppState.password: Option<String>` (`src/main.rs:55`).
- Gate (only when password is `Some`): raw URI path `== "/api"` or
  starts with `"/api/"`, case-sensitive, minus preflight
  (`src/main.rs:1289-1292`). The `!path.starts_with("/auth/")` exclusion
  is dead code for routing purposes — `/auth/connect/{code}` is not
  under `/api/` anyway (`src/main.rs:1468`).
- Accepted credentials, via `credential_authorized`
  (`src/main.rs:1150-1157`): username exactly `opencode` **and**
  password equals the server password **or** is a live pairing token
  (`pairing.validate_token`).
- Two credential sources (`src/main.rs:1293-1312`):
  1. `?auth_token=<base64>` query value — **wins over** the header;
     an invalid query token shadows a valid header (fail-closed).
  2. `Authorization: Basic …` decoded by `decode_basic_credential`
     (`src/main.rs:1131-1145`): case-insensitive scheme, any whitespace
     run, padding-optional/urlsafe base64 (`b64_decode`), split at
     first `:` (passwords may contain `:`).
- Rejection: `401 {"_tag":"UnauthorizedError",...}`
  (`src/main.rs:1313-1318`), with `WWW-Authenticate: Basic
  realm="Secure Area"` only for non-browser/navigate requests
  (`src/main.rs:1321-1327`) — intentional upstream parity, fetch gets
  no challenge.
- No rate limiting, lockout, or attempt counting anywhere in the
  middleware (whole function `src/main.rs:1280-1378`).

## Endpoints reachable unauthenticated

Default bind is loopback (`OPENCODE_RUST_HOST` default `127.0.0.1`,
`src/main.rs:1397`); exposure depends on that override (F1).

### Password set (`OPENCODE_RUST_PASSWORD` non-empty)

| Endpoint | Reachable unauth? | Evidence |
|---|---|---|
| All `/api`, `/api/*` (main router `src/main.rs:1465-1509` + `routes_misc::router()` merged at `:1509`) except preflight | No — 401 without valid Basic/query token | `src/main.rs:1289-1331` |
| `GET /auth/connect/{code}` | **Yes** (by design, redeem) | `src/main.rs:1468`, handler `:71-107` |
| `OPTIONS` preflight on `/api/*` (`Origin` + `Access-Control-Request-Method`) | **Yes** — 204; disallowed origin still 204 but no ACAO | `src/main.rs:1291`, `:1336-1367` |
| `GET` any unmatched non-`/api` path (fallback HTML) | **Yes** | `src/main.rs:1054-1056`, `:1510` |
| Unmatched `/api/*` GET | No — middleware 401s before fallback when unauthenticated | `src/main.rs:1292`, `:1510` |

### Password unset / empty / set under another env name

- **Every** `/api/*` route is unauthenticated: the whole gate is inside
  `if let Some(pw)` (`src/main.rs:1289`). That includes session
  creation/prompt/shell, fs read/write/list, PTY create +
  connect-token (self-mintable ticket), credential list/create,
  pairing create, debug/location. Router evidence:
  `src/main.rs:1465-1512`.
- Exceptions are per-handler, not auth-equivalent:
  - `POST /api/debug/heap-dump` always runs `heap_authorized`
    (`src/routes_misc.rs:3666-3680`, handler `:3844-3855`) — see F7.
  - `machine_file_read`/`machine_file_list` check Basic only when
    `server_password()` returns `Some` (`src/routes_misc.rs:6811-6818`,
    `:7216-7234`, `:7263-7270`). `server_password()` also reads
    `OPENCODE_SERVER_PASSWORD`/`OPENCODE_PASSWORD`, which the **main**
    gate ignores — setting only those names leaves `/api/*` open while
    appearing configured.
  - Feature flags are not auth: env-secrets 403 when disabled
    (`src/routes_misc.rs:3483-3486`), machines gate
    (`src/routes_misc.rs:6798-6807`).

## Pairing acceptance

- Create: `POST /api/pair` → `pair_create` (`src/main.rs:67-69`,
  `:1467`) → `PairingStore::create_at` (`src/pairing.rs:159-180`).
  6-digit code (`% 1_000_000`, `src/pairing.rs:89-94`), TTL 600 s
  (`src/pairing.rs:41`). Behind the Basic gate when a password is set.
- Redeem: `GET /auth/connect/{code}` (unauthenticated by design,
  `src/main.rs:1468`) → `redeem_at` (`src/pairing.rs:195-220`):
  single-use (marks `redeemed` under lock `:206-208`), expired removed
  on sight (`:200-203`), issues 16-byte hex token (128-bit,
  `src/pairing.rs:97-105`) retained 600 s from redeem
  (`src/pairing.rs:47`, `:216`). All failures now map to a uniform
  401 (`src/main.rs:78-105`: JSON or browser plain-text by `Accept`) —
  no unknown/expired/used oracle in status/body at this snapshot.
- Acceptance: token works **only** as the Basic/query password with
  user `opencode`, and only when a server password is configured at
  all (`src/main.rs:1156`, `:1289`). `validate_at` is a hashmap lookup
  + expiry check (`src/pairing.rs:250-252`). `revoke_token`
  (`src/pairing.rs:264-266`) exists but no route exposes it.
- Entropy source: `/dev/urandom`, falling back to splitmix64 seeded
  with time+pid+counter if urandom fails (`src/pairing.rs:65-86`).

## Location gates

- Resolution: `request_dir` (`src/main.rs:149-160`) — non-empty
  `location[directory]` query > percent-decoded `x-opencode-directory`
  header > server directory; absolutized by
  `config::resolve_location_dir` (`src/config.rs:3273-3281`,
  lexical absolutize at `:3258-3266`). **No allowlist, no confinement
  to the server directory.**
- Gate: `loc_gate` (`src/main.rs:162-164`) → `config::location_error`
  (`src/config.rs:3289-3299`): 404 unless the path currently exists as
  a directory (`Path::is_dir`, follows symlinks). Applied in:
  `location` (`src/main.rs:166-178`), `list_models` (`:233`),
  `default_model`, `list_providers`, `get_provider`, `get_config`
  (`:312`), `list_agents`, `get_agent`, `list_commands`, `list_skills`,
  `permission_list_for_session` and integration list/get
  (`src/routes_misc.rs:1299-1301`, `:5591-5612`).
- **Not** applied where it matters most:
  - `fs_list`/`fs_read`/`fs_find`/`fs_write` use `request_dir` as the
    confine root (`src/routes_misc.rs:739`, `:949`, `:1070+`); `confine`
    (`src/routes_misc.rs:601-646`) correctly confines paths *inside the
    chosen root* (incl. symlink-ancestor check) — but the root itself
    is attacker-chosen, so confinement to "any existing directory".
  - `list_flags_out` (`src/routes_misc.rs:62`) loads flags for any dir.
  - Session handlers mostly ignore location or take it from the body
    (`create_session` `src/main.rs:437`, `session_import` body
    location) — existence is not re-gated there.
- Side effects: `request_dir` registers the dir in the process-wide
  tracker **before** any gate (`src/main.rs:158`;
  `src/location_tracker.rs:50-62`, cap 64 FIFO). `GET
  /api/debug/location` lists visited absolute paths
  (`src/routes_misc.rs:83-85`); behind Basic auth only when a password
  is set. `prune_missing` exists (`src/location_tracker.rs:77-89`) but
  `debug_locations` does not call it.
- `location_error` echoes the absolute path in the 404 body
  (`src/config.rs:3293-3298`) — filesystem-layout disclosure to any
  caller who can reach a gated handler.

## Credentials route — does it leak? Yes (F2)

- `GET /api/credential` returns the raw store clone, including
  `value` (e.g. `{"type":"key","key":…}`):
  `credential_list` (`src/routes_misc.rs:407-410`), entries built at
  `:492-498`. `POST /api/credential` echoes the stored entry incl.
  `value` (`src/routes_misc.rs:477-510`, return at `:510`).
- Contrasting safe patterns in the same file prove the leak is
  unintentional shape, not policy:
  - env secrets: `secret_summary` strips `_value`
    (`src/routes_misc.rs:3455-3471`); list/set return summaries only
    (`:3515`, `:3607`); reserved names incl. `OPENCODE_PASSWORD`
    rejected (`:3549-3555`).
  - `integration_info` connections expose only
    `type/id/label/method` (`src/routes_misc.rs:5512-5533`).
  - `integration_connect_key` stores the key but returns bare 204
    (`src/routes_misc.rs:545-577`).
- Anyone who passes the middleware (password holder, pairing-token
  holder, or — with no password — anyone on the bind address) can
  harvest every stored integration key via `GET /api/credential`.
- Store is in-memory only (`src/routes_misc.rs:89`); no code in `src/`
  reads `auth.json`/`service.json`.

## Cross-site check (r10-3, pending verification — see status note)

Landed logic at snapshot: `is_cross_site_api_request`
(`src/main.rs:1238-1278`), called at `:1333-1335` **after** auth.
Rejects (403) when `Sec-Fetch-Site` is `cross-site`/`same-site`,
normalized path (`request_pathname`, `:1164-1195`: percent-decode,
slash-collapse, cut at `?`/`;`/`#`, no dot-segment resolution) is under
`/api`, and (mode=navigate **or** disallowed `Origin`). Allowed origins:
same-host, localhost/127.0.0.1 prefixes, `oc://renderer*`,
tauri hosts, `*.opencode.ai`, config extras (`src/main.rs:1060-1093`).

Residual gaps (F6): no `Sec-Fetch-Site` ⇒ pass (native clients, by
design `:1233-1235`); cross-site without `Origin` ⇒ pass (media,
`:1274-1277`); artifact-view exemption now correctly scoped
(`:1257-1265`) but still exempts those GET views cross-site by design;
auth gate uses the **raw** path (`:1290-1292`) while cross-site uses
the normalized path — encoded/double-slash/case variants diverge
(currently fail-safe only because axum routing is also raw/case-
sensitive and falls back to HTML); `oc://renderer` prefix has no host
delimiter (`:1064`); same-host check trusts the `Host` header
(`:1085-1091`, relevant under DNS-rebinding if bound non-loopback).

## Ranked findings

| # | Sev | Finding | Evidence |
|---|---|---|---|
| F1 | **High** (Critical if `OPENCODE_RUST_HOST` non-loopback) | No password configured ⇒ entire API unauthenticated, incl. shell/fs-write/PTY/credential routes. Default loopback bind (`src/main.rs:1397`) is the only mitigation. Alt env names (`OPENCODE_SERVER_PASSWORD`, `OPENCODE_PASSWORD`) do not engage the main gate — false sense of configuration. | `src/main.rs:1448`, `:1289-1292`, `:1465-1512`; `src/routes_misc.rs:6811-6818` |
| F2 | **High** | `GET`/`POST /api/credential` return stored plaintext `value.key` to any middleware-passing caller. Safe patterns (secret_summary, integration_info) exist in-file. | `src/routes_misc.rs:407-410`, `:492-510` vs `:3455-3471`, `:5512-5533` |
| F3 | **High** | Pairing: 6-digit code, 10-min window, unlimited redeem attempts, no lockout/rate-limit on unauthenticated `GET /auth/connect/{code}` (~1e6 space ⇒ ~1667 guesses/s average within window). Token accepted on **all** `/api/*` incl. `POST /api/pair` ⇒ token holder can mint a fresh code→token forever, defeating the 10-min TTL; no scoping (token ≡ password). No route to revoke. | `src/pairing.rs:41`, `:89-94`, `:195-220`; `src/main.rs:1156`, `:1467-1468`; revoke `src/pairing.rs:264-266` unexposed |
| F4 | **Med-High** | Location parameter is an arbitrary-directory authorizer: any existing directory via query/header; `loc_gate` checks existence only, and fs handlers confine to the *chosen* root. Token/no-password caller ⇒ read any directory tree reachable by the process, plus per-project config (which may embed provider `apiKey` in `opencode.json` settings) via `GET /api/config`. | `src/main.rs:149-164`, `:312`; `src/config.rs:3273-3299`; `src/routes_misc.rs:601-646`, `:739`, `:949` |
| F5 | **Med** | Timing: password check is plain `==` on `String` (early-exit) — `password == expected_password` and username compare; same in `basic_auth_matches` (`decoded == format!(...)`). The constant-time-ish helpers `tokens_match`/`verify` exist (`src/pairing.rs:490-520`) but are **unused** by `main.rs`/`routes_misc.rs`; no `subtle` dep in `Cargo.toml`. No online-guess throttling compounds this (F11). Note: pairing-token validation itself is a hashmap lookup (`src/pairing.rs:250-252`), not a prefix oracle. | `src/main.rs:1150-1157`; `src/routes_misc.rs:3682-3693`; `src/pairing.rs:490-520` |
| F6 | **Med** | Cross-site (r10-3 pending): landed logic correct for the pinned cases, but no-`Sec-Fetch-Site`/no-`Origin` pass-throughs, raw-vs-normalized path divergence between auth gate and site check, `oc://renderer` prefix looseness, Host-header trust. Browser CSRF defense-in-depth only — never a substitute for F1's password. | `src/main.rs:1060-1093`, `:1164-1195`, `:1238-1278`, `:1290-1292`, `:1333-1335` |
| F7 | **Med** | Heap shim default credential: with no password env, `heap_dump` requires `Basic opencode:secret` — a published source constant — and writes a snapshot into a caller-chosen absolute directory (`create_dir_all` at `src/routes_misc.rs:3856-3876`). Empty password env ⇒ authorized outright (`:3670-3672`). (For tests; still a live unauthenticated-known-cred file-write when F1 applies.) | `src/routes_misc.rs:3666-3680`, `:3844-3890` |
| F8 | **Low** | `?auth_token=` credential in URL (wins over header): leaks to logs/history/`Referer`; upstream parity but worth documenting as the weaker transport. Invalid query token shadows valid header (fail-closed). | `src/main.rs:1293-1312` |
| F9 | **Low** | Pairing secrets plaintext in memory (`pub` maps, `src/pairing.rs:121-127`, `:209-217`); code travels in a GET URL path; expired tokens pruned only on next create (`:161`); urandom fallback is time/pid-seeded splitmix (`:65-86`). | as cited |
| F10 | **Low** | Location tracker registers pre-gate (incl. nonexistent dirs), `debug_locations` lists without pruning; `location_error` echoes absolute paths. Info disclosure to middleware-passing callers. | `src/main.rs:158`; `src/routes_misc.rs:83-85`; `src/config.rs:3293-3298`; `src/location_tracker.rs:77-89` |
| F11 | **Low** | No rate limiting/lockout on Basic guessing or pairing-create flooding (each create adds a live code; prune only expired, `src/pairing.rs:159-180`). Stale comment claims tokens "not minted here" — pairing does mint (`src/main.rs:1286-1288`). | `src/main.rs:1280-1378`; `src/pairing.rs:159-180` |

## Positive notes

- Uniform 401 for all pairing-redeem failures (`src/main.rs:78-105`).
- Single-use redeem under one lock hold; 128-bit tokens; strict
  `now < expires_at` boundaries (`src/pairing.rs:195-220`, `:250-252`).
- Env-secret and integration-info responses strip secret values
  (`src/routes_misc.rs:3455-3471`, `:5512-5533`); `confine` handles
  lexical escapes and symlink ancestors correctly *within* the root
  (`src/routes_misc.rs:601-646`).
- Fail-closed malformed-credential handling everywhere checked:
  bad base64 / missing colon / wrong user ⇒ 401, never 200/500
  (`src/main.rs:1131-1157`, `:1313-1331`).

## Integrator checklist (no code changed by this audit)

1. After r10-3 settles: re-run request-site + Basic/pairing pins
   (`tests/official_security.rs`, `tests/official_r10.rs:485-506`)
   with a throwaway password only; refresh line refs in this file.
2. F2: strip `value` from credential list/create responses to match
   `integration_info` shape.
3. F5: route password comparison through `pairing::tokens_match` (or
   `subtle`); apply in `basic_auth_matches` too.
4. F3/F11: attempt budget on redeem + Basic failures; deny
   token-as-password on `POST /api/pair` (password-only endpoint) or
   scope tokens; expose revoke.
5. F6: use one normalized-path predicate for both auth gate and
   cross-site gate.

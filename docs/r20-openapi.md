# R20-7 — OpenAPI conformance drift: spec ops vs registered routes

Round 20, subagent 7. **Scope: this doc only.** No route registration
fix was needed (see §3), so `src/main.rs` / `src/routes_misc.rs` are
untouched, no cargo build ran (per MEMORY: builds only under flock
when a route fix is required), and no binary probe ran (there is no
newly added route to probe; see §5).

HEAD at measurement: `fcaf08a9309adc60f22c67f7faa8f77855f6bfb0`
(feat(parity): session streaming, catalog memory, pairing cookies).

## 1. One-screen answer

| | Ops | Distinct paths |
|---|---:|---:|
| Spec (`docs/spec/openapi.json`, OpenAPI 3.1.0, 171 paths) | 212 | 171 |
| Registered (`.route(` in `src/main.rs` + `src/routes_misc.rs:router()`) | 234 | 178 |
| **Missing (in spec, not registered)** | **0** | 0 |
| **Extra (registered, not in spec)** | **22** | 7 new paths + extra methods on spec paths |

Every one of the 212 spec operations is registered. The 22 extras are
deliberate-looking aliases/shims, itemized in §4 — none is a spec op
shadowed or renamed.

By method:

| Method | Spec | Registered | Diff |
|---|---:|---:|---:|
| GET | 93 | 103 | +10 |
| POST | 76 | 81 | +5 |
| DELETE | 24 | 30 | +6 |
| PUT | 10 | 10 | 0 |
| PATCH | 9 | 9 | 0 |
| HEAD | 0 | 1 | +1 (explicit only; see §2) |
| OPTIONS / TRACE | 0 | 0 | 0 |
| **Total** | **212** | **234** | **+22** |

Registered breakdown by file: `src/main.rs` 44 ops (40 `.route(`
calls: GET 23, POST 16, PATCH 2, DELETE 3); `src/routes_misc.rs`
190 ops (138 `.route(` calls: GET 80, POST 65, DELETE 27, PUT 10,
PATCH 7, HEAD 1). 40 + 138 = 178 distinct path patterns, matching
the 178 registered distinct paths — no path is registered twice, and
no (method, path) op is duplicated.

## 2. Method

- **Spec side**: every `(method, path)` under `paths` in
  `docs/spec/openapi.json` whose key is an HTTP method
  (get/post/put/patch/delete/head/options/trace) → 212 ops over
  171 paths.
- **Router side**: every `.route(` call in `src/main.rs` (router at
  `src/main.rs:2168-2218`, merged with `routes_misc::router()` at
  `:2215`) and in `routes_misc::router()` (`src/routes_misc.rs:13105-13320`).
  Parsing is balanced-paren aware, so multiline `.route(\n "/path",\n
  get(...).delete(...),\n)` entries and chained builders
  (`.route(p, get(a).post(b))`, `.route(p, put(a).delete(b))`) count
  every method. 178 `.route(` calls → 234 ops.
- **Normalization** (both sides): path parameters `{name}` →
  `{}`, and axum wildcards `{*name}` → `*` to match the spec's
  OpenAPI `/*` spelling. After wildcard normalization, parameter
  *names* also match exactly for all 209 non-wildcard matched ops —
  the only spelling differences are the 3 wildcards in §3.1.
- **Not counted**: the `.fallback(fallback)` handler
  (`src/main.rs:2216`); implicit HEAD that axum may serve for GET
  routes (only the explicit `.head(fs_read)` counts, hence HEAD = 1);
  the doc-comment example `.route("/api/experimental/space/{op}", …)`
  at `src/space.rs:1767`, which is not a live `Router` (it is the only
  other `.route(` text under `src/`).
- Re-running the parse twice during the round gave identical counts.

## 3. Missing operations: none

| Method | Spec path | Registered path | Handler location |
|---|---|---|---|
| — | *(none)* | — | — |

0 of 212 spec ops are missing. There is therefore no missing-op
recipe to write and no trivial registration fix to apply (the
contingency in the brief — handler exists elsewhere / stub parity —
was not triggered).

### 3.1 Wildcard spelling (matched, not missing)

These 3 ops match only after `{*path}` → `*` normalization; they are
axum-vs-OpenAPI syntax for the same wildcard route, not drift:

| Method | Spec path | Registered path | Location |
|---|---|---|---|
| GET | `/api/fs/read/*` | `/api/fs/read/{*path}` | `src/routes_misc.rs:13163` |
| GET | `/api/experimental/skill/{skillID}/file/*` | `/api/experimental/skill/{skillID}/file/{*path}` | `src/main.rs:2183` |
| GET | `/api/experimental/artifacts/{artifactID}/view/*` | `/api/experimental/artifacts/{artifactID}/view/{*path}` | `src/routes_misc.rs:13221` |

## 4. Extra operations (registered, not in spec): 22

Grouped as (a) extra methods on spec paths (12 ops) and
(b) ops on entirely non-spec paths (10 ops on 7 paths).

### 4a. Extra methods on spec paths

| Method | Path | Spec has | Handler(s) | Location |
|---|---|---|---|---|
| POST | `/api/fs/list` | GET only | `fs_list` (same handler as GET) | `src/routes_misc.rs:13161` |
| HEAD | `/api/fs/read/{*path}` | GET only | `fs_read` (same handler as GET) | `src/routes_misc.rs:13163` |
| GET | `/api/experimental/space/reset` | POST only | `space_any_method` | `src/routes_misc.rs:13254-13257` |
| DELETE | `/api/experimental/space/reset` | POST only | `space_any_method` | `src/routes_misc.rs:13254-13257` |
| GET | `/api/experimental/space/write` | POST only | `space_any_method` | `src/routes_misc.rs:13258-13261` |
| DELETE | `/api/experimental/space/write` | POST only | `space_any_method` | `src/routes_misc.rs:13258-13261` |
| GET | `/api/experimental/space/sync` | POST only | `space_any_method` | `src/routes_misc.rs:13262-13265` |
| DELETE | `/api/experimental/space/sync` | POST only | `space_any_method` | `src/routes_misc.rs:13262-13265` |
| GET | `/api/experimental/space/subscribe` | POST only | `space_any_method` | `src/routes_misc.rs:13266-13269` |
| DELETE | `/api/experimental/space/subscribe` | POST only | `space_any_method` | `src/routes_misc.rs:13266-13269` |
| GET | `/api/experimental/space/unsubscribe` | POST only | `space_any_method` | `src/routes_misc.rs:13270-13273` |
| DELETE | `/api/experimental/space/unsubscribe` | POST only | `space_any_method` | `src/routes_misc.rs:13270-13273` |

The five space paths each register
`post(<op>).get(space_any_method).delete(space_any_method)`, i.e. a
method-agnostic shim behind the spec'd POST. `/api/fs/list` POST and
`/api/fs/read` HEAD reuse the GET handler directly.

### 4b. Ops on paths absent from the spec

| Method | Path | Handler(s) | Location |
|---|---|---|---|
| POST | `/api/codemode/fetch` | `codemode_fetch` | `src/routes_misc.rs:13107` |
| GET | `/api/experimental/artifacts/{artifactID}/view` | `artifact_view_bare` | `src/routes_misc.rs:13222` |
| GET | `/api/experimental/artifacts/{artifactID}/view/` | `artifact_view_empty` | `src/routes_misc.rs:13223` |
| GET | `/api/experimental/machine/workspace` | `machine_workspace_list` | `src/routes_misc.rs:13228-13231` |
| POST | `/api/experimental/machine/workspace` | `machine_workspace_create` | `src/routes_misc.rs:13228-13231` |
| GET | `/api/experimental/machine/workspace/{name}` | `machine_workspace_get` | `src/routes_misc.rs:13232` |
| GET | `/api/experimental/persistent-pty` | `persistent_list_all` | `src/routes_misc.rs:13274-13277` |
| POST | `/api/experimental/persistent-pty` | `persistent_create_no_session` | `src/routes_misc.rs:13274-13277` |
| POST | `/api/debug/location/evict` | `debug_location_evict` | `src/routes_misc.rs:13318` |
| DELETE | `/api/debug/location/evict` | `debug_location_evict` | `src/routes_misc.rs:13318` |

Notes: the two `/view` extras are bare/trailing-slash companions to
the spec'd `/view/*` (`:13221`); `/api/debug/location/evict` is an
alias path for the handler also bound to spec'd
`DELETE /api/debug/location` (`:13317`); `/api/codemode/fetch` is the
internal codemode self-fetch endpoint (cf. `docs/r18-createroutes.md`
§3.3). Whether these extras should be added to the spec, or removed,
is a spec-owner decision — they are recorded here, not changed.

## 5. Verification

- **No route was added**, so per the brief the binary-probe step
  ("probe the debug binary for any newly added route; status not
  404/405") has nothing to probe, and per MEMORY no cargo build was
  run (the flock exception applies only when a fix is needed).
- A probe would in any case have measured a stale binary:
  `target/debug/opencode-rust` mtime 2026-12-13 10:53:53 +0400 vs
  `src/main.rs`/`src/routes_misc.rs` at HEAD `fcaf08a`
  2026-12-13 11:00:31 +0400. Source-level registration parsing (§2)
  is therefore the verification of record for this round.
- Cross-checks that passed: 40 + 138 = 178 `.route(` calls = 178
  distinct registered paths; 212 matched + 22 extra = 234 registered;
  spec path count 171 + 7 entirely-new extra paths = 178; per-method
  diffs sum to +22 (10 GET + 5 POST + 6 DELETE + 1 HEAD).
- Files changed by this round: only `docs/r20-openapi.md` (new).
  Middleware/auth regions untouched.

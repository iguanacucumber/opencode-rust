# R3 usage limits — shape mapping + routes_misc wiring spec

Subagent 8/12. Owner of the mapping: `src/providers/mod.rs`
(re-exported from `src/catalog.rs`). This file is the spec for the
owner of `src/routes_misc.rs`; that file was **not** edited here.

## Upstream contract

`GET /api/experimental/usage/limits` (`docs/spec/openapi.json`):

- 200 body: `{location: {directory}, data: UsageLimits.Info | null}`
  (`additionalProperties: false` everywhere below).
- Description: "Return the OpenCode Go allowance and Console budgets
  of the OpenCode Console workspace the location is signed in to, or
  null when it isn't signed in."
- Upstream `usage.test.ts` is class C (service-injected
  `UsageLimits.Service`), so black-box only the wrapper + `data`
  shape is reachable (`tests/official_providers.rs::usage_limits_shape`).

### `UsageLimits.Info` (from openapi.json via python)

| field | required | shape |
|---|---|---|
| `workspace` | yes | `{id: string, usageURL: string, name?: string}` |
| `go` | no | `UsageLimits.Go` |
| `budgets` | yes | `UsageLimits.Budget[]` |

`UsageLimits.Go`: `{rolling, weekly, monthly}` — all required.

`UsageLimits.Meter`: `{percent: number 0..100, limited: boolean,
resetsAt: number}` (all required; `resetsAt` = epoch **ms**).

`UsageLimits.Budget` (required): `id`, `limit`/`spent`
(`Money.USD` = number), `scope` (`each`|`combined`), `per`
(`set`|`model`), `coverage` (`all`|`models`), `models`
(`{providerID, modelID, name, spent?}[]`), `vendors: string[]`,
`picked`, `shared`, `resetsAt` (optional: `inputPriceAtLeast`).

## Go input shape

`GET .../v1/usage` with the bearer Go key
(`GoProvider::fetch_usage` in `src/providers/go.rs` already GETs
`{inference_root(base_url)}/v1/usage`):

```json
{"usage": {
  "rolling": {"status": "ok",           "percent": 42,  "resetsAt": "2026-09-02T15:00:00Z"},
  "weekly":  {"status": "ok",           "percent": 61,  "resetsAt": "2026-09-07T00:00:00Z"},
  "monthly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-09-30T00:00:00Z"}}}
```

## Mapping implemented

`pub fn usage_limits_from_go(v: &Value) -> Value` and
`pub fn empty_usage_limits() -> Value` in `src/providers/mod.rs`
(also `crate::catalog::{usage_limits_from_go, empty_usage_limits}`).

| Go | `UsageLimits.Info` |
|---|---|
| `usage.{rolling,weekly,monthly}` (bare object / `data.usage` / `usage.meters` also accepted) | `go.{rolling,weekly,monthly}` |
| window `percent` | `percent`, clamped `0..=100`; alternate keys `percentage`/`usedPercent`/`utilization` and numeric strings tolerated; whole values stay integers (`42`, not `42.0`) |
| window `limited` bool, else `status`: `ok`/`available`/`active` → false, any `*limit*`/`exceeded`/`blocked`/`denied` → true, else `percent >= 100` | `limited` |
| window `resetsAt` ISO-8601 string (hand-rolled parser: optional fraction/zone-offset, date-only = UTC midnight) or number (epoch **seconds** if `< 1e10`, else epoch ms) or numeric string | `resetsAt` epoch **ms** (invalid/missing → `0`) |
| `workspace` obj/string or `workspaceID`/`orgID`, at top level or under `usage` | `workspace {id, name?, usageURL}` — unknown keys dropped; defaults `{"id": "", "usageURL": ""}` (bearer usage endpoint carries no Console workspace) |
| — (not in Go payload) | `budgets: []` (Console budgets need the signed-in Console workspace; unavailable on this path) |

Fallbacks: missing/non-object window → zero meter
`{percent: 0, limited: false, resetsAt: 0}` (all three windows are
schema-required under `go`). Absent/malformed `usage`
(null, `{}`, `"x"`, …) → `empty_usage_limits()`:

```json
{"workspace": {"id": "", "usageURL": ""}, "budgets": []}
```

i.e. minimal valid `Info` (only `workspace`+`budgets` are required),
with **no `go` key** — no meter data was received, so none is claimed.

Unit tests (in `src/providers/mod.rs`): full Go fixture → exact
`Info` (ISO resets converted to epoch ms), empty/malformed →
`empty_usage_limits()`, partial windows + seconds/offset+fraction
resets, clamping + odd-field tolerance + workspace passthrough.

## routes_misc wiring spec (subagent 1)

Current stub (`src/routes_misc.rs`, line 47, keep the handler name so
the route registration at line 947 is unchanged):

```rust
stub_get!(usage_limits, json!({"meters":[]}));
```

Replace that line with an explicit handler. Notes:

- `Registry` holds `Arc<dyn Provider>` (trait-erased, no downcast),
  so `fetch_usage` is unreachable via `s.registry.get("opencode-go")`;
  construct `GoProvider::from_env()` per request instead (same env
  vars `build_registry` used: `OPENCODE_API_KEY`/`OPENCODE_GO_API_KEY`,
  `OPENCODE_GO_BASE_URL`, `OPENCODE_ORG_ID`).
- No key configured = not signed in → `data: null` (openapi semantics
  above; also keeps the no-key black-box test fast, since
  `fetch_usage` bails before any network call).
- Key present but fetch fails/times out → `data: empty_usage_limits()`
  (valid `Info`, windows absent) — never 503, so
  `usage_limits_shape` keeps passing. Cap the wait: `fetch_usage`'s
  client timeout is 600s, far too long for this route.
- Response stays `located(&s.directory, data)` (`{location, data}`).

```rust
async fn usage_limits(State(s): State<crate::AppState>) -> Json<Value> {
    let provider = crate::providers::go::GoProvider::from_env();
    let has_key = provider
        .api_key
        .as_deref()
        .is_some_and(|key| !key.is_empty());
    if !has_key {
        return Json(located(&s.directory, Value::Null));
    }
    let fetched = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.fetch_usage(),
    )
    .await;
    let data = match fetched {
        Ok(Ok(go_usage)) => crate::providers::usage_limits_from_go(&go_usage),
        _ => crate::providers::empty_usage_limits(),
    };
    Json(located(&s.directory, data))
}
```

(`GoProvider.api_key` is a pub field; borrow it before the move into
`fetch_usage` — `has_key` above does. `tokio` is already a dependency.)

Caveat: `fetch_usage` derives its URL from the configured inference
base (`{root}/v1/usage`); canonical public docs show
`https://opencode.ai/zen/go/v1/usage`. If the integrator knows the
former 404s in production, fixing that URL belongs in
`src/providers/go.rs` (not owned here) — the mapping above is
URL-independent.

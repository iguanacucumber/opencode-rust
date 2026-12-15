# Startup: blocking catalog refresh before bind

Status: **IMPLEMENTED — historical design record.** §§1–8 are the
original pre-implementation proposal (their line refs describe the tree
at proposal time, not current HEAD); §§9–11 are dated verification
records that supersede it in order. The bind-first background refresh
has landed: `catalog::refresh_loop` (`src/catalog.rs:1637`) is spawned
from `src/main.rs:3059-3061` before the listener binds
(`src/main.rs:3132`); `Registry.models` is `RwLock<Vec<ModelInfo>>`
(`src/providers/mod.rs:248`, `models_snapshot` `:811`,
`replace_models` `:814`); `models_json` is `Arc<RwLock<String>>`
(`src/main.rs:63`, prebuilt `:3032`, replaced on install in
`src/catalog.rs:1688-1691`); the disk cache loads at startup
(`catalog::load_cached_models`, `src/catalog.rs:1778`, called at
`src/main.rs:2992`). Remaining gap (§10.4, §11): the `try_refresh`
split is still absent (`catalog::refresh`, `src/catalog.rs:1001`,
conflates live success with fallback-on-error; the length guard at
`src/catalog.rs:1665` substitutes).

Scope: `src/main.rs` `main()` (`src/main.rs:731-817`), `src/catalog.rs`
`refresh`/`fetch_live_models` (`src/catalog.rs:446-469`), the
`Registry` type (`src/providers/mod.rs:9-13`), and bench data in
`docs/PERF.md` / `scripts/bench-release.sh`.

## 1. Current flow

`main()` (all line refs to the current tree):

1. Init tracing, parse env/args (`OPENCODE_RUST_PORT`/`--port`, host,
   directory), resolve DB path, `Db::open` (`src/main.rs:731-759`) —
   local, fast.
2. `providers::build_registry()` (`src/main.rs:761`,
   `src/providers/mod.rs:434-444`): two env-constructed providers,
   static `infos`, and `models = catalog::fallback_models()` — the
   curated 3-model catalog (`src/catalog.rs:33-91`:
   `muse-ember-1.1-free` + `deepseek-v4.1-flash` on `opencode-go`,
   `meta/muse-ember-1.1:free` on `openrouter`).
3. **Blocking live refresh** (`src/main.rs:762-765`):

   ```rust
   match tokio::time::timeout(Duration::from_secs(3),
                              catalog::refresh(&registry.models)).await {
       Ok(models) if !models.is_empty() => registry.models = models,
       _ => {}
   }
   ```

   `catalog::refresh` (`src/catalog.rs:460-469`) ignores its
   `_existing` argument and calls `fetch_live_models`
   (`src/catalog.rs:446-455`): build a **fresh** `reqwest::Client`
   via `http_client()` (`src/main.rs:29-35`, 600 s client timeout),
   `GET https://models.dev/api.json`, `error_for_status()`,
   `.json::<Value>()` (parse the whole payload into a generic
   `serde_json::Value` tree), then `parse_models_dev`
   (`src/catalog.rs:290-308`) keeps only `opencode-go` +
   `openrouter` and synthesizes `ModelInfo`s. On any error/empty,
   `refresh` itself returns `fallback_models()`, so the `main` guard
   only matters for the 3 s timeout arm (keep pre-refresh fallback).
4. `registry.merge_config(&config::load(&directory).raw)`
   (`src/main.rs:766`): upsert config provider infos + models on top
   of live/fallback (`src/providers/mod.rs:574-584`). Order is an
   invariant — the `build_registry_with_config` doc
   (`src/providers/mod.rs:446-450`) warns config must be merged
   *after* assigning refreshed models or the refresh overwrites it.
5. `Arc::new(registry)`, `EventBus`, `Engine::new`, `AppState`
   (incl. empty `models_json: OnceLock`, `src/main.rs:767-777`),
   router build (`src/main.rs:779-811`).
6. **Only now**: `TcpListener::bind(...).await?` (`src/main.rs:813`),
   log "listening", `axum::serve` (`src/main.rs:814-815`).

Consequences of the ordering:

- Nothing is served during step 3 — not even `/api/info`, which needs
  no catalog. Clients/harnesses polling the port get
  `ECONNREFUSED` until `bind` runs. `scripts/bench-release.sh:93-106`
  polls with `--max-time 2` every 50 ms for up to ~30 s.
- The registry is immutable after step 4 (`Arc<Registry>`, `&mut self`
  only used pre-`Arc`). That immutability is what makes the
  `models_json: OnceLock<String>` fast path in `list_models`
  (`src/main.rs:139-149`) safe today: serialize once on first
  unfiltered request, serve forever. **Any background-swap design
  must replace this cache discipline (§4, §5).**

## 2. Measured cost

- Release bench (`docs/PERF.md:156-163`, `scripts/bench-release.sh
  --skip-build`, sha `6500c773…`): **startup 591 ms**
  (launch → first OK `/api/info`; poll granularity adds ≤50 ms,
  `bench-release.sh:89-113`), idle RSS 88,652 KiB, `/api/model`
  415 models / 258,054-byte payload (round-4 probe,
  `docs/PERF.md:111-116`), `/api/info` 0.15 ms avg.
- Independent single-sample probe of the refresh URL on this host
  (2026-12-12, `curl` write-out, fresh process):

  | Point | Cumulative | Derived segment |
  |---|---|---|
  | DNS (`time_namelookup`) | 332 ms | DNS resolution |
  | TCP connect (`time_connect`) | 378 ms | +46 ms |
  | TLS done (`time_appconnect`) | 379 ms | +1 ms (sample) |
  | TTFB (`time_starttransfer`) | 481 ms | +102 ms (server/CDN) |
  | Total (`time_total`) | 734 ms | +253 ms (6,951,669-byte body) |

  Payload verified: **6,951,669 bytes (~6.9 MB)**, 330 providers;
  only `opencode-go` (49) + `openrouter` (366) = **415 models**
  survive the filter — matching PERF. Single-sample and
  CDN/cache-dependent (this download-only 734 ms already exceeds
  the 591 ms whole-process bench on that run), which is itself the
  point: the network segment varies run to run and dominates.
- JSON parse: the 6.9 MB body is parsed into a generic `Value`
  tree for **all 330 providers**, then ~99% is discarded by
  `parse_models_dev`. Python's C JSON parser loads the same file
  in ~81 ms (proxy only, not serde); serde_json release parse is
  the same order (10² ms), plus per-model allocation in
  `to_model_info`/`capabilities_for`/`variants_for`
  (`src/catalog.rs:129-283`) for the retained 415. In a debug
  (`opt-level 0`) build this is several× worse. Retained payload
  (415 `ModelInfo`, 258 KiB serialized) is permanent RSS;
  `docs/PERF.md:166-167` already flags "startup catalog parse
  retention … revisit with lazy catalog loading".
- Fresh `reqwest::Client` per refresh (`src/catalog.rs:447`):
  rebuilds TLS/pool config each attempt; no connection reuse to
  amortize (single GET anyway). Minor vs DNS+transfer, but the
  background retry should reuse one client.

Breakdown vs the 591 ms bench: local work (exec, tokio runtime,
tracing, `Db::open`, fallback build, config load, router, bind) is
the unmeasured minority; the refresh (DNS + TCP + TLS + TTFB +
6.9 MB transfer + `Value` parse + 415-model synthesis) is the
variable majority, capped at **3,000 ms** by the outer timeout
(§3). Note the timeout only bites at await points; the synchronous
parse/filter after `.json()` runs to completion inside the future.

## 3. Risks

| Risk | Mechanism | Impact |
|---|---|---|
| Offline/slow startup | DNS blackhole, captive portal, slow CDN, trickling body: `main` awaits up to the full 3 s before `bind` | Server unusable for 3 s although the 3-model fallback + config would serve immediately. Supervisors/readiness probes time out or retry-spawn. |
| Stale catalog, permanently | Refresh is one-shot at startup; failure → fallback (3 models) for the life of the process. No retry, no periodic refresh, no disk cache. | A transient outage at boot silently degrades `/api/model`, default-model resolution, and generation until restart. Conversely a long-lived process never sees new/deprecated models or cost/limit changes. |
| Slow-but-working > 3 s | Timeout drops the future mid-transfer; fallback kept | Worse than offline: wasted 3 s *and* stale catalog, even though the live catalog was seconds away. |
| Peak memory churn | 6.9 MB text → full `Value` tree (several× expansion) for 330 providers, freed after filtering | Transient RSS/allocator arena retention on top of the retained 415-model catalog; matters for the low-memory goal (`docs/PERF.md:166-167`). |
| Invariants that break under a naive background swap | (a) config-after-refresh ordering (`src/main.rs:766`, `src/providers/mod.rs:449-450`); (b) `OnceLock` `models_json` assumes immutable registry (`src/main.rs:45,141-143`) | (a) Installing raw `refresh()` output drops config-defined models ~0.5 s after boot. (b) Leaving `OnceLock` in place serves the fallback 3-model body forever after a swap. Both must be handled explicitly (§5). |

Transient-semantics note for the fallback window: fallback ids
(`muse-ember-1.1-free`, `deepseek-v4.1-flash`,
`meta/muse-ember-1.1:free`) also exist in the live catalog, and
fallback-first is `muse-ember-1.1-free`/`opencode-go`, so the
default model (`Engine::default_model`, `src/session.rs:164-174`;
`src/main.rs:165-171`) is stable across the swap. A config default
pointing at a live-only model resolves to fallback-first during
the window (or `503` in the generate path,
`src/routes_misc.rs:3967-3976`) — acceptable for <1 s, and no
worse than today's connection-refused window.

## 4. Recommendation

**Bind first, refresh in the background, serve fallback until ready.**

1. Build registry from `fallback_models()` + synchronous
   `merge_config` (local file IO only), build state/router,
   **`TcpListener::bind`**, then `tokio::spawn` the refresh, then
   `axum::serve`. Startup becomes network-independent and
   deterministic; the socket's backlog accepts connections as soon
   as `serve` starts.
2. Spec change: `Registry.models: Vec<ModelInfo>` →
   `RwLock<Vec<ModelInfo>>` (`std::sync`, since every accessor is
   sync and guards are never held across `.await` — clones leave
   the lock, see §5). The background task computes the new `Vec`
   entirely off-lock (network + parse + config merge), then swaps
   under the write lock. `merge_config` stays `&mut self`
   startup-only (it also mutates `infos`); the refresh task uses
   the pure `catalog::config_models` + `catalog::merge_models`
   instead, preserving config-on-top ordering.
3. `models_json: OnceLock<String>` → `Arc<RwLock<String>>`,
   prebuilt at startup from fallback+config, **rebuilt and
   replaced by the refresh task on install** (eager invalidation —
   no lazy recompute races in `list_models`).
4. Add `catalog::try_refresh() -> anyhow::Result<Vec<ModelInfo>>`
   so the task can distinguish live success from fallback-on-error
   (`refresh()` currently conflates them, `src/catalog.rs:460-469`)
   and retry with backoff until first success. Raise the
   background attempt timeout (e.g. 10 s): decoupled from startup,
   a slow-but-working CDN should win over fallback-forever.
5. Expected effect: online startup drops by the refresh duration
   (typically ~0.5 s of the measured 591 ms; up to the full 3 s
   worst case offline) to local-work-only, with collapsed
   variance; offline startup becomes identical to online.

## 5. Code sketch (exact intended diff, not applied)

### 5.1 `src/providers/mod.rs` — `Registry.models` spec change

```rust
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub struct Registry {
    pub providers: Vec<Arc<dyn Provider>>,
    pub infos: Vec<ProviderInfo>,
    pub models: RwLock<Vec<ModelInfo>>, // was: Vec<ModelInfo>
}
```

`build_registry` (`src/providers/mod.rs:434-444`):

```rust
Registry {
    providers,
    infos: provider_infos(),
    models: RwLock::new(crate::catalog::fallback_models()),
}
```

Accessors/installers on `impl Registry` (guards never held across
an await; poison recovered exactly like the codebase's
`lock().unwrap()` style):

```rust
fn models_read(&self) -> RwLockReadGuard<'_, Vec<ModelInfo>> {
    self.models.read().unwrap_or_else(|e| e.into_inner())
}
fn models_write(&self) -> RwLockWriteGuard<'_, Vec<ModelInfo>> {
    self.models.write().unwrap_or_else(|e| e.into_inner())
}
#[must_use] pub fn models_snapshot(&self) -> Vec<ModelInfo> { self.models_read().clone() }
#[must_use] pub fn model_count(&self) -> usize { self.models_read().len() }
#[must_use] pub fn first_model(&self) -> Option<ModelInfo> { self.models_read().first().cloned() }

/// Atomically install a fully-built catalog (background refresh).
/// Caller must build `models` off-lock (config already merged in).
pub fn replace_models(&self, models: Vec<ModelInfo>) {
    *self.models_write() = models;
}
```

`merge_config` (startup-only; signature `&mut self` unchanged,
only the models line changes, `src/providers/mod.rs:582-583`):

```rust
let extra = crate::catalog::config_models(cfg);
let mut models = self.models_write();
let cur = std::mem::take(&mut *models);
*models = crate::catalog::merge_models(cur, extra);
```

`filtered_models` / `model` (`src/providers/mod.rs:590-611`) —
bodies unchanged except the lock is taken first and the guard
replaces `self.models`:

```rust
#[must_use]
pub fn filtered_models(&self, types: &[String]) -> Vec<ModelInfo> {
    let wanted = normalize_model_types(types);
    let models = self.models_read();
    if wanted.is_empty() { return models.clone(); }
    let wanted: HashSet<String> = wanted.into_iter().collect();
    models.iter()
        .filter(|m| wanted.contains(&m.model_type.to_ascii_lowercase()))
        .cloned().collect()
}

pub fn model(&self, provider_id: &str, model_id: &str) -> Option<ModelInfo> {
    self.models_read().iter()
        .find(|m| m.provider_id == provider_id
               && (m.id == model_id || m.model_id == model_id))
        .cloned()
}
```

Callers of `.model()` / `.get()` / `.infos` need **no** change
(`src/providers/mod.rs:665`, `src/session.rs:874-875`,
`src/routes_misc.rs:3852,3890,3967`) — the lock is inside the
method. Optional constructor `Registry::new(providers, infos,
models)` to shrink the test literals in §6.

### 5.2 `src/catalog.rs` — distinguish live success from fallback

```rust
/// Live fetch only; error/empty is Err (background refresh path).
pub async fn try_refresh() -> anyhow::Result<Vec<ModelInfo>> {
    let models = fetch_live_models().await?;
    anyhow::ensure!(!models.is_empty(), "models.dev returned no supported models");
    Ok(models)
}

/// Fallback-tolerant wrapper (existing callers/tests unchanged).
pub async fn refresh(_existing: &[ModelInfo]) -> Vec<ModelInfo> {
    match try_refresh().await {
        Ok(models) => models,
        Err(err) => {
            tracing::warn!("models.dev refresh failed ({err}); using fallback catalog");
            fallback_models()
        }
    }
}
```

### 5.3 `src/main.rs` — bind first, spawn, cache invalidation

`AppState` field (`src/main.rs:43-45`):

```rust
/// Pre-serialized full model list; rebuilt + replaced atomically
/// with `registry.models` when the background refresh installs.
pub models_json: Arc<std::sync::RwLock<String>>,
```

`list_models` fast path (`src/main.rs:139-149`) — drop
`get_or_init`, read the prebuilt string; slow path uses a snapshot:

```rust
if types.is_empty() && dir == s.directory {
    let body = s.models_json.read().unwrap_or_else(|e| e.into_inner()).clone();
    return axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
}
let mut models = if dir == s.directory {
    s.registry.models_snapshot() // was: s.registry.models.clone()
} else { /* unchanged */ };
```

`default_model` fallback (`src/main.rs:169`):
`s.registry.first_model()` instead of `s.registry.models.first().cloned()`.

`main()` tail — replaces `src/main.rs:761-766` and reorders
bind/spawn/serve (`src/main.rs:813-815`):

```rust
let mut registry = providers::build_registry(); // fallback catalog
registry.merge_config(&config::load(&directory).raw);
let registry = Arc::new(registry);
let bus = EventBus::new();
let engine = Arc::new(session::Engine::new(registry.clone(), bus.clone(), db, directory.clone()));
let models_json = Arc::new(std::sync::RwLock::new(
    serde_json::to_string(&json!({
        "location": {"directory": directory},
        "data": registry.models_snapshot()
    })).unwrap_or_default(),
));
let state = AppState {
    registry: registry.clone(), engine, bus, directory: directory.clone(),
    models_json: models_json.clone(),
    pty_hub: Arc::new(pty_ws::PtyHub::default()),
};
// ... router build unchanged ...
let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
// Socket is listening; serve fallback+config catalog immediately.
spawn_catalog_refresh(registry.clone(), models_json.clone(), directory);
tracing::info!("opencode-rust listening on http://{host}:{port} db={}", db_path.display());
axum::serve(listener, app).await?;
```

Background task (new fn in `src/main.rs`):

```rust
fn spawn_catalog_refresh(
    registry: Arc<Registry>,
    models_json: Arc<std::sync::RwLock<String>>,
    directory: String,
) {
    tokio::spawn(async move {
        for attempt in 0..4 {
            // Reload config per attempt so config-on-top stays fresh;
            // pure Vec building happens entirely off-lock.
            let cfg = config::load(&directory).raw;
            let fetched = tokio::time::timeout(
                std::time::Duration::from_secs(10), catalog::try_refresh()).await;
            match fetched {
                Ok(Ok(live)) => {
                    let merged = catalog::merge_models(live, catalog::config_models(&cfg));
                    let body = serde_json::to_string(&json!({
                        "location": {"directory": directory},
                        "data": merged
                    })).unwrap_or_default();
                    registry.replace_models(merged);
                    // Cache invalidation: replace pre-serialized body.
                    // (µs window where slow path is new / fast path old;
                    // no representation is ever torn.)
                    *models_json.write().unwrap_or_else(|e| e.into_inner()) = body;
                    tracing::info!("catalog refreshed: {} models", registry.model_count());
                    return;
                }
                Ok(Err(e)) => tracing::warn!("catalog refresh attempt {} failed: {e}", attempt + 1),
                Err(_) => tracing::warn!("catalog refresh attempt {} timed out", attempt + 1),
            }
            if attempt < 3 {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
        }
        tracing::warn!("catalog refresh exhausted retries; serving fallback catalog");
    });
}
```

Lock discipline: no path holds `registry.models` while acquiring
`models_json` (the task takes them sequentially, releasing each),
so no lock-ordering deadlock; readers clone out from under a
single read guard. `std` (not `tokio`) `RwLock` because all
accessors are sync and contention is one writer per refresh.

## 6. Migration checklist

| Site | Change |
|---|---|
| `src/providers/mod.rs:9-13` | `models: Vec<ModelInfo>` → `RwLock<Vec<ModelInfo>>`; imports |
| `src/providers/mod.rs:439-443` (`build_registry`) | wrap fallback in `RwLock::new` |
| `src/providers/mod.rs:574-584` (`merge_config`) | write-lock + `mem::take` on guard (§5.1); signature unchanged |
| `src/providers/mod.rs:590-611` (`filtered_models`, `model`) | read guard first (§5.1) |
| `src/providers/mod.rs:741-771` (tests) | `registry.models.len()` → `registry.model_count()` |
| `src/providers/mod.rs:931-935` (`fake_registry` test) | literal → `RwLock::new(vec![fake_model()])` or `Registry::new` |
| `src/main.rs:45,141-143,775` | `OnceLock<String>` → `Arc<RwLock<String>>`, prebuilt (§5.3) |
| `src/main.rs:151,169` | `models_snapshot()` / `first_model()` |
| `src/main.rs:761-766` | delete blocking timeout block; sync fallback+config only |
| `src/main.rs:813-815` | bind → spawn → serve (§5.3) |
| `src/session.rs:170` (`Engine::default_model`) | `registry.first_model()` |
| `src/session.rs:1294-1298,1468-1472` (test literals) | `models: RwLock::new(Vec::new())` |
| `src/routes_misc.rs:2318` (code-mode `total`) | `s.registry.model_count()` |
| `src/catalog.rs:457-469` | split `try_refresh` / `refresh` (§5.2); no other change |

Unchanged call sites (lock hidden in methods): `Registry::model`
in `src/session.rs:874`, `src/routes_misc.rs:3852,3967`,
`src/providers/mod.rs:665` (`generate_text`); `Registry::get`,
`infos` everywhere.

## 7. Alternatives considered

- **Shorten the timeout (3 s → 200 ms):** still blocks every
  startup, and usually converts "slow" into "fallback forever"
  (§3). Rejected.
- **Lazy refresh on first `/api/model`:** first request pays
  0.5–3 s, concurrent first-hits stampede, `/api/info` stays
  blocked behind listener ordering anyway unless combined with
  bind-first — at which point spawning is strictly simpler.
  Rejected.
- **Disk-cached last-good catalog (stale-while-revalidate):**
  complementary phase 2 — persist the installed 415-model catalog
  (or raw payload) and serve it before any network success, then
  refresh in background. Fixes offline-permanent-fallback fully,
  which bind-first+retry only mitigates. Worth doing after this
  change; larger (path/invalidation/permissions) and not required
  for the startup-latency fix.
- **`arc-swap` / `Arc<[ModelInfo]>` snapshot:** cheaper clones
  than `Vec` snapshot (415 × `ModelInfo` clones on the slow path
  only; fast path unaffected). Revisit if `filtered_models`
  profiling demands it; `RwLock<Vec>` keeps the diff minimal and
  mechanical.

## 8. Verification (acceptance for the implementing change)

1. `scripts/bench-release.sh --skip-build`: `startup_ms` drops by
   roughly the refresh duration and run-to-run variance collapses;
   offline (models.dev unresolvable) startup ≈ online startup.
2. Cold start: `GET /api/info` OK immediately after bind;
   `GET /api/model` returns fallback+config models, then the full
   415-model body after refresh (count + `models_json` body both
   change — regression test for §3 cache invalidation).
3. Config-defined model present both before and after the swap
   (config-on-top invariant, §3).
4. `cargo test` + clippy clean, incl. updated `Registry` literals;
   a unit test for `replace_models` + `models_snapshot` visibility
   and `merge_config` idempotence under the lock.

## 9. Round 6 verification (2026-12-12, docs only)

Supersedes the proposal status at the top of this document for the
items marked done below. Verified by grep/read of the current tree;
no `src/` touched in this round, no bench re-run (§8.1 acceptance
remains un-remeasured).

### 9.1 Implemented: bind-not-blocked + background refresh

Actual `main()` flow (`src/main.rs:841-944`):

1. `Db::open`, `build_registry()` (fallback catalog,
   `src/providers/mod.rs:434-444`), synchronous `merge_config`
   (`src/main.rs:843-846`), plus a policy-deny gate clearing
   `infos`/`models` when `provider.use` deny `*` is configured
   (`src/main.rs:847-858`) — not in the §5 sketch.
2. `Arc<Registry>`, `Engine`, prebuilt `models_json`
   (`src/main.rs:859-873`); router built after the spawn
   (`src/main.rs:901-940`).
3. `tokio::spawn` catalog refresh (`src/main.rs:877-899`):
   snapshot fallback, re-check policy deny (early return,
   `883-888` so live data cannot resurrect denied providers),
   `timeout(10s, catalog::refresh(&fallback))` (`889`; raised from
   the old blocking 3 s per §4.4), then reload config, merge
   config-on-top off-lock (`config_models` + `merge_models`,
   `891-892`), `replace_models` (`893`), rebuild + replace
   `models_json` (`894-895`).
4. `TcpListener::bind` (`942`) → log → `axum::serve` (`944`).

Delta vs §5.3 literal order: sketch was bind → spawn → serve;
actual is spawn → router → bind → serve. Spawn returns
immediately, so the refresh never blocks bind/serve — the §4 goal
holds; only the "socket listening before router build" micro-order
differs (local work, negligible). The comment at `src/main.rs:875`
("listener binds immediately") describes the refresh-non-blocking
property, not the literal socket order.

### 9.2 Implemented: `RwLock` registry + `OnceLock` removal

- `Registry.models: RwLock<Vec<ModelInfo>>`
  (`src/providers/mod.rs:12`), `build_registry` wraps fallback
  (`442`); `models_snapshot`/`replace_models` (`574-579`);
  `merge_config`, `filtered_models`, `model` go through the
  snapshot (`588-619`). All §6 `Registry` literal sites converted.
- `models_json: OnceLock<String>` → `Arc<std::sync::RwLock<String>>`
  (`src/main.rs:45`), prebuilt from fallback+config (`862-864`),
  fast path reads the lock (`142`), replaced on refresh install
  (`895`). No `OnceLock` remains in `src/`. Stale doc nit:
  field comment still says "built once" (`43-44`).
- Lock discipline as sketched (std `RwLock`, clones leave the
  lock, no guard held across `.await`), with one delta: poison
  handling is `unwrap_or_default()` / `if let Ok` no-op
  (`src/providers/mod.rs:575,578`; `src/main.rs:142,895`), not the
  sketch's `unwrap_or_else(|e| e.into_inner())` recovery — a
  poisoned registry reads as empty and installs are dropped.
- `Registry.models` is still `pub`: one direct write bypasses the
  helpers at startup (policy deny, `src/main.rs:856`).

### 9.3 Not implemented: retry/periodic, `try_refresh`, helpers

- **No retry, no backoff, no periodic loop.** The spawn is
  single-shot (`src/main.rs:881-898`): no attempt loop, no sleep/
  interval in the catalog path (grep: only SSE keep-alive matches
  `interval`/`sleep`). §4.4's retry-until-first-success and any
  periodic re-refresh are pending the subagent-12 helper; until
  then a transient boot-time failure still means fallback-for-life
  (§3), and the 10 s timeout arm fails silently.
- **`try_refresh` not split out.** `catalog::refresh`
  (`src/catalog.rs:460-469`) still conflates live success with
  fallback-on-error. Consequence in the spawn: on network error
  `refresh` returns the 3-model fallback (non-empty), so the
  `!models.is_empty()` guard (`src/main.rs:890`) passes and the
  task re-installs fallback+config and re-serializes `models_json`
  — idempotent but indistinguishable from a live install, no
  retry trigger. Direct reuse of the sketch's `try_refresh` by a
  future periodic helper is blocked on this split.
- **`model_count()` / `first_model()` helpers absent** (grep: no
  matches in `src/`). Callers inline the equivalent:
  `models_snapshot().first()` (`src/main.rs:168`,
  `src/session.rs:247`), `.len()` (`src/routes_misc.rs:2576`).
  Functionally done, just not encapsulated; also means extra
  full-catalog clones where a count/first read would do.
- **`spawn_catalog_refresh` not extracted**: inline anonymous
  block in `main()` (`src/main.rs:877-899`), not a named fn — a
  periodic helper will likely want to lift this body as-is.
- Fresh `reqwest::Client` per fetch unchanged
  (`src/catalog.rs:447` via `http_client()`); reuse across
  periodic attempts remains a minor pending item. No disk cache
  (phase 2, §7) — still absent.

### 9.4 Delta summary

| §4/§5 item | State |
|---|---|
| Bind not blocked by refresh; fallback+config served first | Done (§9.1; spawn precedes bind literally) |
| `Registry.models` → `RwLock<Vec>`, `replace_models` install | Done (§9.2; poison = empty/no-op, field still `pub`) |
| `OnceLock` → `Arc<RwLock<String>>` + invalidation on install | Done (§9.2) |
| 10 s background timeout (was 3 s blocking) | Done (`src/main.rs:889`) |
| Config-on-top preserved across swap | Done (+ policy-deny re-check, `883-891`) |
| Retry w/ backoff until first success; periodic refresh | **Pending subagent-12 helper** |
| `catalog::try_refresh` split | **Not done** (blocks retry discrimination) |
| `model_count` / `first_model` helpers | **Not done** (inlined at call sites) |
| Named `spawn_catalog_refresh` fn | **Not done** (inline block) |
| Client reuse; disk-cached catalog | Not done (minor / phase 2) |

## 10. Round 8 verification (2026-12-12, docs only)

Supersedes §9.3 for the items below. Verified by grep/read of the
current tree (`src/main.rs`, `src/catalog.rs`); no `src/` touched in
this round, no bench re-run. Headline: the §9.3 pending retry/periodic
loop and the §7 phase-2 disk cache have both landed, but the
`try_refresh` split they were waiting on has not — and with the disk
cache wired in, that omission now has a write-side consequence
(§10.4).

### 10.1 Implemented: `catalog::refresh_loop` spawn

The inline single-shot block of §9.1 has been extracted to
`pub async fn refresh_loop` (`src/catalog.rs:910-959`), which loops
forever (`Never returns; spawn it`, `908-909`). `main()` spawns it
with cloned state (`src/main.rs:1191-1198`):

```rust
let reg = state.registry.clone();
let cache = state.models_json.clone();
let dir = state.directory.clone();
tokio::spawn(async move {
    catalog::refresh_loop(&reg, &cache, dir.clone(), dir).await;
});
```

Signature: `(registry: &Registry, cache: &RwLock<String>, directory,
location_dir)` — both directory args receive the same `dir` copy, so
`config::load` and the `models_json` body's `location.directory`
agree. This closes §9.3's "not extracted" item in substance (named
fn, different name/owner than the §5.3 sketch).

Loop body per iteration:

1. Reload config, re-check policy deny-all (`src/catalog.rs:918-929`);
   if denied, sleep the normal interval and `continue` without
   fetching (`930-933`) — a later config edit re-enables refresh.
2. Snapshot registry, `timeout(REFRESH_TIMEOUT=10s,
   refresh(&snapshot))` (`934-935`; constant at `861`).
3. On `Ok(models)` non-empty: reset failure count, reload config,
   `merge_models(models, config_models(...))` config-on-top
   (`938-939`), `replace_models` (`940`), save disk cache (`941`),
   rebuild + replace `models_json` from a fresh snapshot (`942-946`).
4. Sleep `next_refresh_delay(failures, 15s)` (`957`):
   success → 900 s, failures → 15 s × 2^(n−1) capped at 3600 s,
   saturating arithmetic (`856-887`, tested `961-999`).

Delta vs §9.3: retry-with-backoff and periodic re-refresh are now
**done** for the paths that can actually reach the failure arms —
see §10.4 for why ordinary fetch errors still cannot. First
iteration runs immediately (no initial sleep); the spawn still
literally precedes router build and bind in `main()`
(`src/main.rs:1195` vs bind `1250`), unchanged from §9.1, and still
non-blocking because the loop body is async. The block comment at
`src/main.rs:1188-1190` ("with the fallback catalog") is now stale:
the catalog served first may be the disk-cached one (§10.2).

### 10.2 Implemented: disk cache load (startup) / save (refresh loop)

- Path: `cache_path()` = `$XDG_CACHE_HOME/opencode-rust/models.json`,
  else `~/.cache/opencode-rust/models.json`, else
  `.cache/opencode-rust/models.json` (`src/catalog.rs:1003-1023`).
- Load at startup, synchronously in `main()` **before** `merge_config`
  and before bind/spawn (`src/main.rs:1146-1152`):

  ```rust
  let mut registry = providers::build_registry(); // fallback models
  let cached = catalog::load_cached_models();
  if !cached.is_empty() { registry.replace_models(cached); }
  ```

  `load_cached_from` (`src/catalog.rs:1043-1054`) reads the file as
  our own serialized `Vec<ModelInfo>` JSON array; missing/unreadable/
  malformed → empty vec → the `build_registry` fallback (3 models,
  `src/providers/mod.rs:442`) is kept. Entries whose `provider_id` is
  neither `opencode-go` nor `openrouter` are dropped on load.
- Save in the loop only, on the `Ok` non-empty arm:
  `save_cached_models(&merged)` (`src/catalog.rs:941`, defined
  `1056-1059`). `save_cached_to` (`1070-1090`) is best-effort:
  `create_dir_all`, write `.models.json.tmp-<pid>-<counter>` in the
  same directory, atomic rename over the target, all errors swallowed
  — a failed save never truncates an existing cache and never breaks
  refresh. Note the save is synchronous filesystem IO inside the
  async loop task (no `spawn_blocking`); same for the startup load.
- `models_json` is prebuilt from the post-load snapshot
  (`src/main.rs:1171-1173`), so a cache hit serves the last-good
  catalog + current config from the first response; a cache miss
  serves fallback + config until the loop's first success.

Effective source priority today:

| Phase | Priority (low → high) | Mechanism |
|---|---|---|
| Startup | fallback < disk cache < config < policy deny-all (clears) | `build_registry` → `replace_models(cached)` wholesale if non-empty (`src/main.rs:1148-1151`) → `merge_config` upsert (`1155`) → retain-false clear (`1163-1166`) |
| Refresh, live success | live models.dev < config | `merge_models(live, config_models)` upsert, config wins (`src/catalog.rs:432-444,938-939`) |
| Refresh, fetch error | **fallback < config, and it wins over everything** | `refresh` returns fallback on error (§10.4); result replaces registry and is saved over the disk cache (`940-941`) |

Two wrinkles in "disk cache" as a source: the saved value is the
**merged live+config** vec, not a pure live snapshot (`941`), so
config overrides for the two supported providers persist in the
cache file — a config entry removed from the config file lingers at
startup (cached copy applied before current `merge_config`, which
can only upsert, not delete) until the next successful save. Config
models for unsupported providers are dropped by the load filter but
re-added by startup `merge_config`, so they round-trip via the
config file, not the cache. And startup load replaces the fallback
**wholesale** (no union with `fallback_models`), so a stale/short
cache file narrows the served catalog below the 3-model fallback
until first refresh success.

### 10.3 Fallback latency path (current)

Startup critical path is now fully local:
`Db::open` → `build_registry` (static fallback) → synchronous disk
load + parse → `merge_config` → prebuild `models_json` → spawn
loop → router → `bind` → `serve` (`src/main.rs:1144-1252`). No
network work can delay bind — the §4 goal, now with a local-IO
component added where §9 had none:

- Cache hit: one `read_to_string` + `Vec<ModelInfo>` parse of our own
  array (the retained ~415-model catalog, not the 6.9 MB models.dev
  payload of §2) on the main thread before bind. Local and bounded
  by file size; there is no size cap or off-thread load.
- Cache miss/malformed: ENOENT/short-circuit to empty vec — the cost
  is a failed open/read, fallback serves immediately.
- Offline with cache: last-good catalog serves at once; offline
  without cache: 3-model fallback + config serves at once. Either
  way the loop's first fetch (immediate, 10 s timeout) races in the
  background — subject to §10.4.

### 10.4 Remaining: `try_refresh` split missing; disk-cache source priority unresolved

**`try_refresh` still not split.** Grep: no `try_refresh` in `src/`.
`catalog::refresh` (`src/catalog.rs:460-469`) is byte-for-byte the
§9.3 conflation: live non-empty → live; live empty → fallback;
error → warn + fallback. `refresh_loop` consumes it at `935` and its
doc comment (904-906) acknowledges the workaround: only timeout or
empty counts as failure there.

Consequences, escalated by the new disk save:

- **Fetch errors are indistinguishable from success.** DNS failure,
  HTTP error status, or malformed JSON all return the 3-model
  fallback (non-empty), so the `Ok(models) if !models.is_empty()`
  arm (`936`) fires: failure count resets to 0, registry is replaced
  with fallback+config, `save_cached_models` **overwrites the
  last-good disk cache with fallback+config**, `models_json` is
  rebuilt from it, and the loop sleeps the 900 s *success* interval
  instead of backing off. Example: process starts offline with a
  good cache (serves ~415), first fetch fails fast → within the
  first iteration the catalog collapses to 3 models in memory and
  on disk, and retry waits ~15 min. §9.3 called the pre-cache version
  of this "idempotent"; with the save at `941` it is destructive.
- **The failure arms are nearly dead.** The `Ok(_)` empty arm
  (`948-951`) is unreachable while `refresh` returns non-empty
  fallback on every error/empty path; only the 10 s timeout arm
  (`952-955`) backs off and preserves the existing catalog/cache.
- **Disk-cache source priority is therefore inverted on error:**
  intended stale-while-revalidate priority is
  live-success > last-good (memory/disk) > fallback, with config
  always on top — but today fallback-on-error outranks last-good
  both as the installed catalog and as the saved cache content.
  Resolving it needs the §5.2 split: `try_refresh() ->
  Result<Vec<ModelInfo>>` for the loop, save + install **only** on
  live success, keep existing registry/cache untouched (and back
  off) on error. Until then the cache protects against restart
  only if no failed refresh has run since.

Unchanged from §9.3/§9.4 (verified by grep): `model_count()` /
`first_model()` helpers still absent (call-site inlines unchanged);
fresh `reqwest::Client` per fetch (`src/catalog.rs:447` via
`http_client()`) — a 15 min loop is the first caller that could
reuse one; `models_json` body rebuilt from a redundant
`models_snapshot()` clone after `replace_models(merged)`
(`940-943`) instead of serializing `merged` directly.

### 10.5 Delta summary vs §9

| §9 item | Round-8 state |
|---|---|
| Bind not blocked by refresh; fallback+config served first | Done, extended: cached+config served first on cache hit (`src/main.rs:1148-1152,1171-1173`) |
| `RwLock` registry + `OnceLock` removal | Done (§9.2, unchanged) |
| 10 s background timeout | Done, now `REFRESH_TIMEOUT` in the loop (`src/catalog.rs:861,935`) |
| Retry w/ backoff; periodic refresh | **Done** (§10.1: 900 s success period, 15 s→1 h backoff — timeout arm only, §10.4) |
| Named refresh fn | **Done** as `catalog::refresh_loop` (`src/catalog.rs:910`), spawned at `src/main.rs:1195-1197` |
| Disk-cached catalog (phase 2, §7) | **Done wiring** (§10.2: load at startup `1148`, save on refresh `941`, atomic best-effort) — but see priority inversion below |
| `catalog::try_refresh` split | **Still not done** (`src/catalog.rs:460-469` unchanged); blocks correct save/backoff discrimination |
| Disk-cache source priority | **Unresolved**: fallback-on-error overwrites last-good memory+disk and resets backoff (§10.4); saved value is live+config merged, startup load replaces fallback wholesale |
| `model_count` / `first_model` helpers; client reuse | Still not done (minor) |

## 11. Round 21 measurement (2026-12-13, docs only)

First direct measurement of the fallback phase and post-refresh
steady state on the release binary (full report:
`docs/r21-startup.md`). Binary: pre-existing
`target/release/opencode-rust` was stale (11:31 vs HEAD `7aa369e`
sources 11:35), rebuilt once under flock; measured sha256
`00f0a47e…` (10,515,832 bytes, built 11:40:37 +0400; tree had
concurrent parallel-round edits outside the startup path).
Method: fresh temp `XDG_CACHE_HOME` per run, 10 ms `/api/info`
poll, 100 ms `/api/model` poll to ready+11 s, `/proc` VmRSS at
ready/+2 s/+10 s, 3 runs per condition, median (range).
Network was available (direct models.dev fetch: 436 ms, 200).

Empty cache (no `models.json`): ready median **16.5 ms**
(16.4–18.6); `/api/model` serves the 3-model fallback
(2,279 bytes) at ready; refreshed 415-model catalog at median
**+626.8 ms after ready** (527.2–635.5; from spawn 645.4 ms;
cache-mtime corroboration +532…+600 ms after the listening log).
RSS ready/+2 s/+10 s median 10,944 / 19,676 / 19,676 KiB —
refresh step ≈ +8.7 MiB, flat after.

Warm cache (copy of `~/.cache/opencode-rust/models.json`,
415 models): ready median **48.4 ms** (36.7–49.0), i.e. +31.9 ms
over empty for the synchronous disk load before bind; 415 models
served from the first response. No `(count, bytes)` change through
+10 s in 3/3 runs — the fetched catalog is byte-identical to the
cache (end sha256 == source sha256), so a warm refresh install is
invisible via `/api/model`; it is proven by cache rewrite at
+535…+572 ms after the listening log and the +8,432 KiB RSS step
to +2 s. RSS median 15,008 / 23,440 / 23,444 KiB; steady warm RSS
exceeds steady empty RSS by 3,768 KiB (cause not isolated —
flagged against §2/§3 retention concerns).

Supplementary offline probes (dead proxy, n=1 each): empty serves
3-model fallback throughout, RSS flat ≈11.0 MiB, and the fallback
is written to the disk cache (2,203 bytes); warm serves 415
throughout, cache file **not** rewritten (mtime/sha unchanged),
log `catalog refresh returned no models; keeping existing
catalog`. The §10.4 destructive-overwrite row above is therefore
**superseded for existing >3-model catalogs** by the length guard
at `src/catalog.rs:1665` (`models.len() > 3 || existing_len <= 3`)
with 15 s backoff on the failure arm; empty-cache offline still
installs+saves the fallback and sleeps the 900 s success interval
(code-read, `src/catalog.rs:1666,1703`), and the `try_refresh`
split remains absent (length guard substitutes, coupled to the
magic constant 3).

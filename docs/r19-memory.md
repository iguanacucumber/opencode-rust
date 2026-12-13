# R19-M1 — steady idle RSS after catalog refresh: profile and reductions

Round 19, subagent M1. **Owns only this file. No `src` edits, no `cargo`
build, no test run.** Question: release/debug idle RSS settles around
108/118 MiB after the 415-model catalog refresh, versus 26/36 MiB at
startup; the objective is low memory. This file measures where the
memory goes at runtime and proposes the three smallest, highest-value
reductions.

**Bottom line: the 415-model catalog is not the problem.** With the
same 415-model cache loaded but the models.dev fetch blocked, steady
RSS is **27.2 MiB** and stays there. The jump to **109.3 MiB** is one
transient parse of the **6.95 MB `models.dev/api.json`** payload (330
providers; only 2 are kept) into a full `serde_json::Value` tree.
After that tree is dropped, glibc keeps the freed heap: post-refresh
`malloc_stats` reports **105.3 MiB of heap system bytes, only 9.8 MiB
“in use” (and that includes tcache/free caches)**. A single
`malloc_trim(0)` returns the process to **28.7 MiB**. The live catalog,
the pre-serialized `/api/model` body, the disk-cache parse, the event
rings and the space sidecar together account for roughly **16 MiB
above the 11.8 MiB runtime baseline**; **~82 MiB is retained free heap
from the live fetch**.

Top 3 reductions:

1. **Parse models.dev into typed provider structs instead of one
   `Value` tree** — expected **−76…−80 MiB** steady (109.3 → 29–33 MiB
   release), low risk, no new dependencies.
2. **Intern/share the repeated catalog JSON** (`variants` 980 instances
   → 7 unique; `settings` 2; `capabilities` 53; `headers` 2) behind
   `Arc`/typed fields — expected **−12…−15 MiB** steady (29–33 → 15–18
   MiB after #1).
3. **Stop cloning/serializing the whole catalog on refresh and
   startup** (unused `refresh` snapshot, second `models_snapshot`,
   `json!` body tree, per-request `String` double clone) — expected
   **−1…−3 MiB** steady and **−10…−20 MiB** peak per refresh, low risk.

A `malloc_trim(0)` after refresh is an effective stopgap (**−80.6 MiB**
measured on the current build) but needs an FFI shim and is redundant
once #1/#2 land; it is listed separately, not as one of the three code
reductions.

## Snapshot and method

- Measured **2026-12-13 10:11–10:24 UTC** (+0400), our HEAD
  `7ae1ce60b39888c775b935b58f6d4b0171b0aa58`.
- Probe binary: `target/release/opencode-rust`, **10,026,488** bytes,
  mtime 2026-12-13 09:52, sha256
  `7f5584e2f1b9b8d4c02fe7a1b05b2aa3a038ae849bc0c3793e4adae296145e70`
  (same release binary as the round-19-6 perf run). Debug figures are
  from `target/debug/opencode-rust` as of **09:59** (22,961,256 bytes);
  a parallel agent rebuilt the debug binary at 10:25, after these
  probes, so its current sha does not apply to the debug numbers here.
  The working tree was dirty from parallel r19 agents throughout;
  line anchors are working-tree at read time and function names are the
  stable anchor.
- Host: Linux 7.4.0-rc5-small x86_64, 16 logical CPUs, glibc 2.44.
  Load average 3.8–10.6 during probes (parallel agents), so absolute
  latencies are noisy; RSS plateaus were stable within ~0.5%.
- Each probe got its **own port, throwaway DB and directory, and a
  private `XDG_CACHE_HOME` containing a copy of the real 314,133-byte
  `~/.cache/opencode-rust/models.json`** (415 models: 366 `openrouter`,
  49 `opencode-go`), so the real cache was never rewritten. No
  `OPENCODE_RUST_PASSWORD`; loopback only. Probes ran sequentially
  under `nice -n 15`.
- `VmRSS`/`VmHWM`/`Threads` were sampled from `/proc/<pid>/status`
  every 25 ms; file/anon breakdown from `smaps_rollup` and `pmap -x`.
  Allocator state was read with a small `/tmp/opencode` `LD_PRELOAD`
  helper (not in the repo) that calls `malloc_stats()` and then
  `malloc_trim(0)` on `SIGUSR2`; no cargo build was involved.
- No source file was modified. The only change made by this probe is
  this file.

## 1. Observed timeline

Release, warm cache, live fetch allowed. “ready” is the first
`/api/info` 200; the cache is rewritten at ~0.6 s.

| Instant | VmRSS KiB | MiB | Note |
|---|---:|---:|---|
| 0.034 s | 27,376 | 26.7 | ready, cache loaded |
| 0.277 s | 27,960 | 27.3 | |
| 0.433 s | 29,748 | 29.1 | fetch in flight |
| 0.495 s | 32,992 | 32.2 | |
| 0.526 s | 46,128 | 45.0 | response parsed / allocated |
| 0.558 s | 71,364 | 69.7 | |
| 0.596 s | 108,488 | 105.9 | |
| 0.628 s | 111,432 | 108.8 | plateau reached |
| 10.046 s | 111,496 | 108.9 | flat |
| 20.009 s | 111,496 | 108.9 | flat; HWM 113,224 KiB (110.6 MiB), threads 18→17 |

`/api/model` after settle: **314,203 bytes, 415 models**. The process
adds ~80 MiB in ~0.2 s and never gives it back.

Debug, warm cache, live fetch:

| Instant | VmRSS KiB | MiB |
|---|---:|---:|
| 0.053 s | 36,708 | 35.8 |
| 0.481 s | 40,492 | 39.5 |
| 0.597 s | 69,904 | 68.3 |
| 0.714 s | 109,100 | 106.5 |
| 0.771 s | 120,960 | 118.1 |
| 8.844 s | 120,964 | 118.1 |

HWM 122,248 KiB (119.4 MiB); again flat after ~0.8 s.

Controls (release):

| Probe | Steady VmRSS | MiB | /api/model |
|---|---:|---:|---|
| cache 415, **fetch blocked** (`HTTPS_PROXY=http://127.0.0.1:1`) | 27,368 KiB | 26.7 | 415 models, 314,203 B |
| no cache, fetch blocked (3 fallback models) | 12,060 KiB | 11.8 | 3 models, 2,271 B |
| no cache, live fetch | 96,344 KiB | 94.1 | 415 models, 314,203 B |
| cache 415, live fetch (allocator probe) | 111,900 KiB | 109.3 | 415 models, 314,203 B |
| same, after `malloc_trim(0)` | 29,388 KiB | 28.7 | — |
| debug cache 415, live fetch | 121,236 KiB | 118.4 | — |
| debug same, after `malloc_trim(0)` | 39,744 KiB | 38.8 | — |

The fetch-blocked control is decisive: **the same 415-model catalog,
same pre-serialized body, same events/space/DB, settles at 27.2 MiB.**
Nothing in the steady data structures explains the other 82 MiB.

## 2. Where the 82 MiB comes from

`src/catalog.rs:457-466` (`fetch_live_models`) does:

```rust
let value = crate::http_client()
    .get(MODELS_DEV_URL)
    .send().await?.error_for_status()?
    .json::<Value>()          // whole 6.95 MB payload, all 330 providers
    .await?;
Ok(parse_models_dev(&value))  // keeps only opencode-go + openrouter
```

`src/catalog.rs:285-303` (`parse_models_dev`) then filters to the two
supported providers, but by that point the entire payload has already
been materialized as `Value`.

Payload composition (counted from the live response, 6,948,766 bytes):

| Quantity | Count |
|---|---:|
| top-level providers | 330 |
| providers kept | 2 |
| `Value` nodes (object+array+string+number+bool+null) | 360,705 |
| object entries (keys) | 292,329 |
| strings (keys + values) | 441,591 (4.80 MB of text) |
| arrays | 36,035 |

A static size estimate for that tree with serde_json’s default
`Map = BTreeMap` (each small object gets a ~11-slot node; `Value` is
32 B; every string separately malloc’d) is **≈57 MiB** before the
6.95 MB response body and allocator overhead. That is the same order
as the measured growth. It is not a leaked `Value`: the full tree is
dropped at the end of `fetch_live_models`; the problem is that glibc
does not return the freed pages.

Allocator evidence (release, settled 8 s, `LD_PRELOAD` probe; the
helper itself adds ~0.4 MiB, hence 109.3 here vs 108.9 in the raw
timeline):

| Metric | Before refresh (warm cache) | After refresh |
|---|---:|---:|
| heap system bytes (`malloc_stats` total) | 18.7 MiB | **105.3 MiB** |
| “in use” bytes (includes tcache/free caches) | 9.7 MiB | **9.8 MiB** |
| free bytes (`fordblks` / rest) | ~9.1 MiB | **95.5 MiB** |
| `pmap` largest anon mapping | 13.0 MiB heap | **64 MiB arena** + 13 MiB heap |
| VmRSS | 27.8 MiB | 109.3 MiB |

`malloc_info` taken mid-parse showed up to **128 heaps/arenas**
(glibc default `8 × nproc`); one arena mapping is the full 64 MiB
`HEAP_MAX_SIZE`, fully resident. Freed chunks are spread through
these arenas, so the default `MALLOC_TRIM_THRESHOLD_` (128 KiB) does
not release them at free sites. Only an explicit `malloc_trim(0)`
does: **111,900 → 29,388 KiB (−80.6 MiB)** release, **121,236 →
39,744 KiB (−79.6 MiB)** debug. With `MALLOC_ARENA_MAX=1` the same
trim goes **96,396 → 21,536 KiB**; without the explicit trim,
`MALLOC_ARENA_MAX=1` only reaches 94.1 MiB (−15.2 MiB vs 109.3), and
`MALLOC_ARENA_MAX=1 MALLOC_TRIM_THRESHOLD_=0
MALLOC_MMAP_THRESHOLD_=32768 MALLOC_TOP_PAD_=0` alone only reaches
93.8 MiB. The pages are free;
glibc just needs to be told to coalesce/return them.

No steady growth was observed: RSS was flat from 0.63 s to 20 s and
at 10 s/20 s. The refresh loop replaces the registry `Vec` and the
pre-serialized `String` each cycle; there is no accumulating history.
A second 15-minute refresh was not waited for, so “no leak across
cycles” is a code-reading conclusion, not a measured one.

## 3. Component ledger for (a)–(e)

All numbers are **steady RSS**, release, warm cache, fetch-blocked so
the live parse does not contaminate the component measurements (row
(f) is the live-fetch delta). The baseline is the 3-model, no-cache
control: **11.8 MiB**. The warm 415-model cache raises it to
**27.2 MiB** (+15.4 MiB). The live fetch raises it again to
**109.3 MiB** (+82.1 MiB).

| Component | Steady RSS / delta | Live / transient | Evidence |
|---|---:|---|---|
| (a) `Registry.models: Vec<ModelInfo>` incl. `settings`/`capabilities`/`variants`/`cost`/`limit`/`headers` | **+14.5 MiB** vs the values-stripped 415 cache | ~6–9 MiB live (trim floor is 8.8 MiB live+fragmentation); rest retained arena | full 415 cache 27.2 MiB vs values-stripped cache 12.6 MiB |
| (b) pre-serialized `/api/model` `String` (`models_json`) | **0.30 MiB** | +0.60 MiB per request (two clones) | body 314,201 B; `src/main.rs:293-297` |
| (c) `catalog::load_cached_models` | included in the +15.4 MiB cache bucket; +~0.3 MiB read buffer transient | parsed `Vec` is (a); ~7 MiB retained free arena after trim | warm 415 27.2 MiB vs no-cache 11.8 MiB; trim 27.8→20.6 vs 12.1→11.8; `src/catalog.rs:1064-1076` |
| (d) `EventBus` broadcast rings | **~0.5 MiB** fixed at startup (estimate) | up to 4096 `Value`s if subscribers exist | 2 × `broadcast::channel(4096)` at `src/events.rs:32,339-340`; ~64 B/slot |
| (e) space sidecar / store | **<0.01 MiB** idle | grows only with space writes | 72-byte `*.space.json`; empty maps at `src/space.rs:205-230,644-690` |
| baseline runtime (tokio/axum/reqwest/rustls/rusqlite/binary) | **11.8 MiB** | — | 3-model, no-cache control |
| (f) live models.dev parse, freed but retained | **+82.1 MiB** | peak Value tree ≈57 MiB + 6.95 MB body | §2 |

Rows (d)/(e) are already inside the 11.8 MiB baseline; (b) is inside
the +15.4 MiB cache bucket. The rows are a ledger, not additive.

### (a) Catalog detail — `variants` dominate

`ModelInfo` (`src/types.rs:74-104`) stores five generic JSON blobs:
`settings: Value`, `capabilities: Value`, `variants: Vec<Value>`,
`cost: Option<Value>`, `limit: Option<Value>`, plus `headers:
BTreeMap<String,String>`. The serialized cache is only **314,133 B**
(mean 756 B/model), but the parsed form costs **~14.5 MiB RSS**. The
expansion is mostly serde_json’s `BTreeMap` node granularity: a
one-entry object allocates a node sized for 11 entries (~632 B) even
though it holds one key, and every string is a separate allocation.
The `Vec<ModelInfo>` allocation itself is only ~0.15 MiB (415 ×
~376 B/model, estimate); the heap payload is the JSON values.

Field-by-field ablation (replace one field with `{}`/`[]`/`null` in a
copy of the cache, then measure; single runs, ±0.1–0.5 MiB):

| Field removed | JSON bytes in cache | RSS removed | Ratio |
|---|---:|---:|---:|
| `variants` | 56,973 (980 entries) | **9.3–10.0 MiB** | ~170× |
| `cost` + `limit` | 44,899 | **2.3 MiB** | ~52× |
| `capabilities` | 47,580 | **1.9 MiB** | ~40× |
| `settings` | 18,116 | **1.1 MiB** | ~63× |
| `headers` | 22,058 | **0.5 MiB** | ~25× |
| all of the above | 189,626 | **14.5 MiB** | ~80× |
| remaining 415 rows (strings, Vec, body) | 131,183 | 0.8 MiB | — |

Why `variants` is so expensive: 239 models carry 980 variants, but
**only 7 distinct variant values exist** (the effort sets
`low`/`medium`/`high`/`xhigh`/`max`/`minimal`/`none`). Each variant is
`{"id":...,"settings":{"reasoning":{"effort":...}}}` — three nested
`BTreeMap`s per variant. 980 × 3 nodes ≈ 2,940 full-size nodes, plus
key/value strings, for 55 KB of JSON. The same pattern applies but is
smaller for capabilities (53 distinct values among 415 models),
settings (2 distinct), headers (2 distinct: `{}` and the OpenRouter
pair), package (2), provider (2), status (1).

Strings are *not* the problem: `id == modelID` for all 415 models, so
there are 415 duplicated id strings, but at ~30 B each that is ~12 KiB
plus allocator overhead. `Arc<str>` alone would save well under
0.1 MiB. Sharing the JSON sub-values is where the MiB are.

### (b) Pre-serialized `/api/model` body

`AppState.models_json: Arc<RwLock<String>>` (`src/main.rs:55`) holds a
**314,201-byte** string. It is the right idea — no per-request
serialization — and only costs **0.30 MiB**. Two small issues:

- `list_models` clones it twice per request: `g.clone()` to release the
  lock and `body.clone()` into `Body` (`src/main.rs:293,297`), i.e.
  **+0.6 MiB transient per request**. `Body::from(body)` could move the
  first clone; `Bytes`/`Arc<str>` would make the lock clone cheap.
- The body is built through `json!({"location":...,"data": ...})`
  (`src/main.rs:1993-1995`, `src/catalog.rs:964`), which materializes a
  complete `Value` tree of all 415 models (~8–9 MiB) before serializing
  it to the 314 KB string, then drops the tree. That transient is a
  meaningful part of the pre-refresh free arena.

### (c) `catalog::load_cached_models`

`load_cached_from` reads the file to a **314,133-byte `String`**, parses
`Vec<ModelInfo>`, and drops the string (`src/catalog.rs:1064-1076`).
The parsed `Vec` is the registry copy already counted in (a); there is
**no second retained catalog**. The transient read buffer is ~0.3 MiB.
The *retained free arena* from parsing is larger: warm 415 models
settle at 27.2 MiB vs 11.8 MiB for 3 fallback models, while the
values-stripped 415-model cache settles at 12.6 MiB. So of the
+15.4 MiB cache bucket, roughly **14.5 MiB is the Value fields** and
**~0.9 MiB is the base rows/strings/body/free**. The dirty-page
retention is a symptom of the same `BTreeMap` churn, not a separate
copy of the catalog.

### (d) Event rings

`EventBus::new` creates **two** `broadcast::channel(4096)` rings
(`src/events.rs:32,339-340`): one for events, one for space (the
`SpaceBus` shares the latter’s sender). tokio allocates the ring
eagerly as `Box<[Mutex<Slot<Value>>]>`: `Slot` is `rem: usize` +
`pos: u64` + `Option<Value>` (~48 B), plus tokio’s mutex/semaphore
(~16–24 B), i.e. ~256–288 KiB per ring, **~0.5 MiB total**. There is
no event history outside the rings; with zero subscribers the slots
hold `None`. With live SSE subscribers, up to 4096 event `Value`s can
be resident (size depends on event payloads), but that is a
subscriber-driven cost, not idle startup. This is already small;
nothing to do for the 108 MiB problem.

### (e) Space sidecar

`SpaceStore::new` persists an initial epoch on startup. An idle store
is `{epoch: <uuid>, spaces: {}}`; the sidecar on disk is **72 bytes**,
the in-memory store is empty `BTreeMap`s plus the 36-byte epoch, and
the load parses one tiny `Value`. RSS contribution is well under
10 KiB. It grows with actual `space.write` traffic (live entries and
tombstones are held and the whole sidecar is rewritten per write), but
it is empty in this profile.

## 4. Proposals

### P1 — Parse models.dev into typed provider structs (low risk)

**Expected: −76…−80 MiB steady** (release 109.3 → **29–33 MiB**;
debug 118.4 → **40–44 MiB**), no new dependency.

Replace the full-payload `Value` parse with a derived struct that names
only the two providers:

```rust
#[derive(serde::Deserialize)]
struct ModelsDev {
    #[serde(rename = "opencode-go", default)]
    opencode_go: Option<ProviderEntry>,
    #[serde(default)]
    openrouter: Option<ProviderEntry>,
}

#[derive(serde::Deserialize)]
struct ProviderEntry {
    #[serde(default)]
    models: Models, // untagged: BTreeMap<String, Value> or Vec<Value>
}
```

`serde` ignores the other 328 providers with `IgnoredAny` while
scanning the bytes, without allocating a `Value` tree for them. Only
the two providers’ `models` maps (the 415 entries, 314 KB of JSON) are
materialized. Feed those `Value`s to the existing `to_model_info` /
`parse_models_dev` logic. `fetch_live_models` can keep `.json::<...>()`
(reqwest still buffers the 6.95 MB body, but that is one large
allocation, not 360k small ones), or use `.bytes()` + `from_slice`.

This preserves the current fallback behavior: an error or empty result
still returns the 3-model curated set and `refresh_loop`’s
`models.len() > 3 || snapshot.len() <= 3` guard still protects a larger
disk catalog. Add a fixture with an extra provider and with the
array-shaped `models` case the current parser also accepts.

Why 29–33 MiB: the fetch-blocked 415-model cache already settles at
**27.2 MiB**, and that path parses exactly the same 415 target models
(314 KB JSON). The streaming live path adds the ~6.95 MB response body
transiently plus TLS/client buffers; the body is a single large
allocation that glibc normally `mmap`s and unmaps, so the plateau
should stay in the high-20s/low-30s. The measured `malloc_trim` floor
for the current build is 28.7 MiB, which is the same bound from the
other direction. No need to trim if the peak tree is gone.

Risk: **low**. Derived `Deserialize`, no parser rewrite, no protocol
change. The only semantics to preserve are the accepted provider
shapes (`models` object or array) and the existing fallback on parse
failure.

### P2 — Intern/share the repeated catalog JSON (low–medium risk)

**Expected: −12…−15 MiB steady** on top of P1 (29–33 → **15–18 MiB**);
alone it takes the cache-loaded path from 27.2 to ~13 MiB but does not
touch the 82 MiB live-parse retention.

The measured uniqueness makes this unusually cheap:

| Field | Instances | Distinct values | Proposal |
|---|---:|---:|---|
| `variants` | 980 | **7** | `Vec<Arc<Value>>`, intern by canonical JSON (or a typed `Variant { id, effort }` with a raw fallback for config) |
| `capabilities` | 415 | **53** | `Arc<Value>` interned |
| `settings` | 415 | **2** | `Arc<Value>`; `Arc::make_mut` where a variant mutates settings |
| `headers` | 415 | **2** | `Arc<BTreeMap<String,String>>` |
| `package` / `status` / `provider_id` | 415 each | 2 / 1 / 2 | `Arc<str>` if touching the type anyway; small |
| `id` / `model_id` | 415 | identical | `Arc<str>` or drop `model_id` duplication; ~tens of KiB, not a priority |

An `intern_models(&mut [ModelInfo])` pass after both the disk load and
the live parse can canonicalize each JSON value to a string key
(`serde_json::to_string`) and replace duplicates with `Arc::clone`.
Serde serializes/deserializes `Arc<T>` transparently; `PartialEq`
compares by value. The interner itself is transient and small (980 +
415 + 415 entries). It must run after deserialization because serde
will not deduplicate `Arc`s by itself.

Measured field costs for the expected savings: `variants` **9.3–10.0
MiB**, `capabilities` **1.9 MiB**, `settings` **1.1 MiB**, `headers`
**0.5 MiB**; together ~12.8 MiB. `cost`/`limit` are not shareable
(288/123 distinct values), so they are a separate optional step:
`limit` is read at runtime (`src/session.rs:1221`, `src/providers/go.rs:390`,
`src/providers/config_provider.rs:1032`) and can be a typed
`{context: Option<u64>, output: Option<u64>}`; `cost` is wire-only and
can be a raw/typed side value. That adds ~2 MiB of savings. Don’t
bother with `Arc<str>` alone — it saves <0.1 MiB.

Risk: **low–medium**. Field type churn and test updates
(`assert_eq!(model.settings, json!(...))` needs a deref), plus the
`apply_variant` path (`src/providers/openrouter.rs:2388-2437`) that
mutates `settings`; `Arc::make_mut` handles it. The wire shape is
unchanged.

Evaluated alternatives from the brief:

- **Drop `settings`/`capabilities` from `ModelInfo` after computing the
  wire JSON.** `settings` cannot be dropped: providers read `baseURL`,
  `reasoning`, `temperature`, routing keys from it on every request
  (`src/providers/go.rs:211,458,565`,
  `src/providers/openrouter.rs:130,525`,
  `src/providers/config_provider.rs:865`). `capabilities` has no
  runtime reader outside tests, but `/api/model?types=…` and
  `/api/model/default` still serialize it; dropping it means
  pre-serializing every type-filtered body and losing the runtime
  lookup for a ~1.9 MiB win. Not worth the architecture change.
- **Share `Arc<str>`.** Duplicated ids are 415 × ~30 B; provider,
  package and status are 1–2 distinct small strings. <0.1 MiB total.
- **Store serialized models once and parse lazily per provider.** The
  serialized body is 0.30 MiB vs ~15 MiB parsed; this would cut the
  most, but every `/api/model` request would re-parse 415 models
  (milliseconds) and prompt dispatch would lose cheap `ModelInfo`
  lookup. The right split is *serialized wire body + compact runtime
  catalog* (P2), not lazy parsing on the hot path.

### P3 — Refresh/startup allocation hygiene (low risk)

**Expected: −1…−3 MiB steady, −10…−20 MiB peak per refresh.** Small
against P1, but it removes the avoidable churn that feeds the arena.

1. **Remove the unused catalog snapshot.** `refresh(_existing:
   &[ModelInfo])` never reads its argument, but `refresh_loop` clones
   the whole registry into `snapshot` before every fetch
   (`src/catalog.rs:946-947`). Drop the parameter and the clone; keep
   `snapshot.len()` only if the guard still needs the old size, or
   read the length under the lock.
2. **Stop the second deep clone.** After merging, `refresh_loop` calls
   `registry.models_snapshot()` again (`src/catalog.rs:962`) so it can
   save and serialize another full copy. Serialize from a read guard,
   or build the body from the `merged` `Vec` before moving it into the
   registry. `save_cached_models` already serializes to a 314 KB
   string; the body serializes it again.
3. **Serialize the body directly.** `json!({"location":…,"data":
   merged})` builds a complete `Value` tree of all 415 models before
   `to_string` (`src/catalog.rs:964`, `src/main.rs:1993-1995`). Use a
   borrowed `#[derive(Serialize)] struct ModelsBody<'a> { location:
   &'a LocationRef, data: &'a [ModelInfo] }` and
   `serde_json::to_string(&ModelsBody{..})`; this removes a ~8–9 MiB
   transient on both startup and every refresh while producing the
   identical bytes.
4. **Make `models_json` cheap to clone.** Store `bytes::Bytes` (already
   a dependency) or `Arc<str>` instead of `String`; the per-request
   `g.clone()` then clones a pointer, and `Body::from(body)` moves the
   handle. Removes the 0.6 MiB/request double copy at
   `src/main.rs:293,297`.
5. **One-model lookups don’t need the whole catalog.**
   `Registry::model` calls `models_snapshot()` (clones all 415 models)
   to find one (`src/providers/mod.rs:867-872`), and
   `Engine::default_model` snapshots the catalog again
   (`src/session.rs:598-607`). Add a `find_model` that holds the read
   guard and clones only the match. Not idle RSS, but it removes
   per-prompt multi-MiB churn.

### Optional stopgap — return free heap to the OS

Measured on the current build: `malloc_trim(0)` after settle takes
release **111,900 → 29,388 KiB (−80.6 MiB)** and debug **121,236 →
39,744 KiB (−79.6 MiB)**. With `MALLOC_ARENA_MAX=1` the trim result is
**21,536 KiB** (another 7.7 MiB lower). This is the most effective
single action today, but:

- It needs FFI (`libc::malloc_trim`) or a tiny C shim; the crate has
  `unsafe_code = "forbid"`, so it would require an explicit lint
  exception or a safe dependency/wrapper. glibc-specific (no-op or
  absent on musl).
- It only returns free pages; it does not reduce the ~57 MiB peak tree
  or the 6.95 MB response. It must run after every refresh, or RSS
  climbs again.
- Once P1 lands, the free heap from this parse is small and the trim
  win shrinks to a few MiB. Use it as insurance, not as the primary
  fix.

Launch-only knobs measured, for completeness: `MALLOC_ARENA_MAX=1`
alone **109.3 → 94.1 MiB** (−15.2 MiB); adding
`MALLOC_TRIM_THRESHOLD_=0 MALLOC_MMAP_THRESHOLD_=32768
MALLOC_TOP_PAD_=0` also only reaches **93.8 MiB** — none of them beat
the explicit trim. A global-allocator swap (mimalloc/snmalloc) would likely also
prevent the retention without unsafe code, but it is a broader
performance/dependency change and was not probed; jemalloc was ruled
out by the task.

## 5. Expected end state

| State | Release steady | Debug steady | vs now |
|---|---:|---:|---:|
| current | 109.3 MiB | 118.4 MiB | — |
| P1 | 29–33 MiB | 40–44 MiB | −76…−80 MiB |
| P1 + P2 | 15–18 MiB | 25–28 MiB | −91…−94 MiB |
| P1 + P2 + P3 | ~14–17 MiB | ~24–27 MiB | −92…−95 MiB |
| P1 + P2 + trim (if accepted) | ~13–15 MiB | — | — |

The pre-refresh 26 MiB figure should not be quoted as steady idle: it
is the startup phase with a loaded 415-model catalog and no live fetch
yet. After P1+P2 the *post-refresh* steady figure should land at or
below today’s pre-refresh figure, which is the actual low-memory win.

## 6. Reproduction

```sh
TMP=$(mktemp -d /tmp/opencode/r19-mem-XXXX)
mkdir -p "$TMP/cache/opencode-rust" "$TMP/dir"
cp ~/.cache/opencode-rust/models.json "$TMP/cache/opencode-rust/models.json"
XDG_CACHE_HOME="$TMP/cache" \
OPENCODE_RUST_PORT=14401 OPENCODE_RUST_HOST=127.0.0.1 \
OPENCODE_RUST_DB="$TMP/db" OPENCODE_RUST_DIRECTORY="$TMP/dir" \
  nice -n 15 ./target/release/opencode-rust
# sample: awk '/^VmRSS:/{print $2}' /proc/$PID/status every 25 ms
```

Fetch-blocked control: add
`HTTPS_PROXY=http://127.0.0.1:1 HTTP_PROXY=http://127.0.0.1:1
ALL_PROXY=http://127.0.0.1:1`. No-cache control: omit the `cp`.
Allocator probe: run with
`LD_PRELOAD=/tmp/opencode/malloc_probe.so`, send `SIGUSR2`; the helper
calls `malloc_stats()` before and after `malloc_trim(0)`. The helper
is a probe artifact only, not part of the repository.

Caveats: one machine under parallel-agent load; RSS is an
instantaneous resident-set sample, not a leak detector; the debug
binary was replaced by another agent after these runs; the 15-minute
second-refresh cycle was not observed; the static Value-tree estimate
is approximate and is used only to explain the measured
`malloc_stats` totals.

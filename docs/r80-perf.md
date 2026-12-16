# R80 — request hot-path and catalog-build performance

Date: 2026-12-16. Base commit `32e0788`.

Low-risk changes from the read-only perf audit, all preserving wire
bytes and config freshness semantics:

- **Lazy CORS origin resolution** (`src/main.rs`
  `cors_and_site_middleware`): `config::cors_origins(&s.directory)`
  previously ran on every request (config-file walk + JSONC strip +
  parse + normalize + raw re-read for `cors`) even with no `Origin`
  header. It now runs only when an `Origin` header is present;
  origin-less API traffic gets an empty list, which is never
  consulted by `is_cross_site_api_request` (its navigate branch
  does not use origins) or by CORS response headers.
- **Zero-copy `/api/model` response** (`AppState.models_json`):
  cache type is now `Arc<RwLock<bytes::Bytes>>`. The fast path
  clones one `Bytes` handle and hands it to `Body::from`, removing
  the previous double 314 KB full-body copy per request. Startup
  and `refresh_loop` store `Bytes::from(body)`.
- **Read-guard model lookups** (`Registry`): `model()` and new
  `first_model()` hold the models read lock and clone only the
  matched/first row instead of `models_snapshot()` cloning the full
  415-model catalog per lookup (`generate_text`, session prompt
  steps, `/api/model/default`, media routes). `filtered_models()`
  also filters under one read guard instead of cloning the whole
  catalog and cloning matches again. `Engine::default_model()` uses
  `first_model()`.
- **Borrowed sorted-key `/api/model` serializer** (`catalog::models_body`):
  replaces `serde_json::to_string(&json!({...models}))`, which
  materialized a ~8-9 MiB `Value` tree on every startup/refresh,
  with `Serialize` wrappers emitting the exact historical sorted key
  order (top-level `data` then `location`; per-model keys sorted,
  `None` optionals omitted). A new byte-equality test compares the
  serializer against the old `json!` form for fallback, all-optional,
  escaped-string and empty-field models. Startup now builds the body
  under the registry read lock (no `models_snapshot()` clone).
- **Hostname cache** (`main::hostname`): `/api/info` reads
  `/proc/sys/kernel/hostname` once via `OnceLock` instead of per
  request.

## Verification

- `cargo test --locked --tests`: **1842 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r80b-cargo-tests.log`); includes the new
  `models_body_sorted_serializer_matches_value_bytes` byte test.
- Release bench (`scripts/bench-release.sh --skip-build`, same host,
  sequential runs, single sample each):

  | Metric | Before (`2fb653e4…`, 28,735,792 B) | After (`fa6d7107…`, 29,105,200 B) | Delta |
  |---|---:|---:|---:|
  | Startup → first `/api/info` | 57.254 ms | 57.014 ms | −0.24 ms |
  | Idle RSS (0.2 s, pre-refresh) | 29,864 KiB | 29,920 KiB | +56 KiB (noise) |
  | `/api/model` avg (n=100) | 0.278 ms | **0.213 ms** | **−23.4%** |
  | `/api/model` p95 | 0.460 ms | **0.290 ms** | **−37.0%** |
  | `/api/info` avg (n=100) | 0.200 ms | **0.111 ms** | **−44.5%** |
  | `/api/info` p95 | 0.320 ms | **0.145 ms** | **−54.7%** |

  Binary growth vs the pre-R78 baseline includes the R78-R79
  feature/docs slices; steady idle is unchanged (the gains here are
  per-request CPU/copies and startup/refresh transient allocation,
  not retained memory). Raw TSV: `/tmp/opencode/r80-bench-baseline.tsv`
  and `/tmp/opencode/r80-bench-after.tsv`.

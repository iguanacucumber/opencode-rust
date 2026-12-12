# R5 subagent 4 — `GET /api/experimental/flag` (config.rs `feature_flags`)

Owner file this round: `src/config.rs` only (+ this doc). No cargo build per
brief (MEMORY); verified by `rustfmt --edition 2024` parse + code audit
against upstream. Routes wiring is specified below for the integrator —
`src/routes_misc.rs` was not touched this round.

## Upstream shape (evidence)

- Protocol (`packages/protocol/src/groups/flag.ts`): `GET
  /api/experimental/flag`, success `Location.response(Record<String,
  Boolean>)` — i.e. `{location: {directory}, data: {<flag>: bool, ...}}`.
- Handler (`packages/server/src/handlers/flag.ts:13-16`): maps
  `Flag.all` through **only** `ConfigFlag.ui`, in `ui` order:
  `Object.fromEntries(ConfigFlag.ui.map(k => [k, all[k].enabled]))`.
- Expected bodies (`packages/server/test/flag.test.ts`): `data` is exactly
  `{full_codemode, mcp_apps, env_secrets}` — dev defaults
  `{true, true, false}`, latest defaults all `false`, project
  `experimental` config and `OPENCODE_FLAGS` overrides flip individual keys,
  and `Object.keys(data)` is exactly `["full_codemode", "mcp_apps",
  "env_secrets"]` even with `OPENCODE_FLAGS=all`.

## Keys found (upstream `packages/schema/src/config/flag.ts`)

Registry (22, in registry order):
`todo`, `media_blob`, `artifacts`, `console_watches`, `model_promotions`,
`model_speeds`, `full_codemode`, `codemode_repl`, `codemode_agents`,
`machines`, `home_memory`, `project_overlay`, `opencode_api`, `mcp_skills`,
`compaction_jobs`, `sqlite_fts`, `litellm`, `browser_stream_tunnel`,
`identities`, `rich_media`, `mcp_apps`, `env_secrets`.

- `ui` (reported by the endpoint, in this order): `full_codemode`,
  `mcp_apps`, `env_secrets`.
- `optInOnly` (off by default on **every** channel, skipped by both
  wildcards): `todo`, `env_secrets`, `model_speeds`.
- `localOnly` (off outside local/dev whatever env/config say):
  `opencode_api`.
- Wildcards: env `all` (`ConfigFlag.wildcard`) and config
  `experimental.all_flags` — the latter is a config field, not a registry
  key, and `all_flags` inside `OPENCODE_FLAGS` does nothing.
- All other registry flags default **on** in `local`/`dev` builds and
  **off** in releases (`latest`, beta, unknown, branch previews).

Resolution (`packages/core/src/flag/resolve.ts`), highest precedence first:
local-only gate → `OPENCODE_FLAGS` explicit `key`/`-key` → env `all` →
`experimental.<key>` → config `all_flags` → build-channel default.
Config reads come from the highest-priority document that sets
`experimental` (per-key block semantics; a later block without the key
hides an earlier setting), except `all_flags`, which is read from the
highest-priority document that sets *it*, so a global `all_flags: true`
survives a project `experimental` block. `all_flags: false` is not a kill
switch (falls through to defaults). `OPENCODE_FLAGS` is comma-separated,
whitespace-trimmed, `-key` disables, later duplicates win, unknown keys
ignored.

## What landed in `src/config.rs`

- `pub const FLAG_REGISTRY_KEYS` (22 keys above, registry order) and
  `pub const FLAG_UI_KEYS = ["full_codemode", "mcp_apps", "env_secrets"]`.
- Private resolver `resolve_feature_flags(entries, channel, overrides)`
  implementing the upstream precedence for **all 22 registry keys** against
  normalized config documents.
- `pub fn feature_flags(directory: &str) -> Value` — returns the **`data`
  object only**: `{full_codemode: bool, mcp_apps: bool, env_secrets: bool}`
  (exactly the UI allowlist). It reads, per call:
  - config documents via `config_documents(directory)` (global → direct
    ancestors → `.opencode`, normalized — the same source `GET /api/config`
    serves; *not* the deep-merged `load()` raw, so `findLast`-block
    semantics hold),
  - `OPENCODE_FLAGS` from the process env,
  - channel from **`OPENCODE_RUST_CHANNEL`** (new env name, following this
    port's `OPENCODE_RUST_*` convention; unset/empty ⇒ `latest`). Upstream
    injects `app.channel` embedder-side; the shim's H2 plumbing
    (docs/r4-bc-feasibility.md) should set this env from `app.channel`
    (`dev`/`latest` in the tests). The unset⇒`latest` default matches this
    port's existing `env_secrets`/`mcp_apps` gates, which default off.
- Unit tests (no env mutation — `#![forbid(unsafe_code)]` makes
  `std::env::set_var` unusable in edition 2024 tests, so the pure resolver
  and `feature_flags_in(directory, global_dir, channel, overrides)` are
  tested directly): channel defaults incl. opt-in-only/local-only,
  config override + find-last block, `all_flags` survival/stop/per-flag
  precedence, env-over-config + `all`/`-key`/`-all`/opt-in/local-only,
  registry⊆`EXPERIMENTAL_BOOL_KEYS` drift guard, disk read via temp
  global+project dirs, empty-dir defaults.

## Routes wiring spec (integrator, `src/routes_misc.rs`)

Today the route exists but is a stub: `list_flags_out` at
`src/routes_misc.rs:56` (`stub_get!(list_flags_out, json!({}))`, registered
at `:5255`) returns `data: {}` — that fails every `flag.test.ts` case.

Replace the stub with a handler that honors `location[directory]` (the
upstream per-location query; `flag.test.ts` always sends it) and wraps the
result with the existing `located()` helper:

```rust
async fn list_flags_out(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Json<Value> {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::query_one(&pairs, "location[directory]")
        .unwrap_or_else(|| s.directory.clone());
    Json(located(&dir, crate::config::feature_flags(&dir)))
}
```

(`parse_raw_query`/`query_one` are the crate-root helpers in `src/main.rs`
already used by `get_config`/`list_skills` for the same query; falling back
to `s.directory` when absent matches those handlers' leniency.)

Expected results once wired (with shim H2 setting
`OPENCODE_RUST_CHANNEL` + `OPENCODE_FLAGS`, and `provideService(
Flag.Overrides)` dropped per docs/r4-bc-feasibility.md): all five
`flag.test.ts` cases pass — dev/latest defaults, project config both
directions, env overriding config both directions, allowlist keys.
`flag-channel.test.ts` stays class C/not runnable black-box: it asserts
`media_blob`'s effect on DB blob rows through the in-process service
graph, which the endpoint alone does not provide.

### Key-order caveat

`serde_json` here is built without `preserve_order`, so `Value` objects
serialize keys **alphabetically** (`env_secrets`, `full_codemode`,
`mcp_apps`) on the wire regardless of insertion order in
`feature_flags` (a unit test pins this). Object-equality assertions are
unaffected; upstream's `Object.keys(data)` order assertion
(`flag.test.ts:76`) is the only casualty. If the integrator wants exact
wire order, serialize the three keys manually in `FLAG_UI_KEYS` order in
the handler, or enable serde_json's `preserve_order` feature (Cargo change,
out of this round's scope).

## Known divergences / follow-ups (not changed this round)

- Existing ad-hoc gates in `routes_misc.rs` (`env_secrets_enabled`,
  `mcp_apps_enabled`, incl. the `ENV_SECRETS_ENABLED` PATCH overlay) were
  left as-is; they predate this helper and their precedence (PATCH overlay
  between config and env) differs from upstream resolve. Delegating them
  to `feature_flags` is a routes_misc change — note the PATCH overlay has
  no upstream counterpart in flag resolution (upstream reads the config
  file PATCH persisted, which `feature_flags` will then see).
- Nonexistent/invalid `experimental` values are dropped by this port's
  normalizer before resolution (upstream schema parsing rejects the whole
  document instead) — pre-existing config-normalization behavior.
- Global config for flag resolution follows the existing shim heuristic
  (`resolved_global_config_dir`: `OPENCODE_RUST_GLOBAL_CONFIG_DIR` > recent
  temp `…/global/` > `$XDG_CONFIG_HOME/opencode`), same documented debt as
  `config_documents`; the env-channel default above is the other place the
  shim must cooperate (H2).

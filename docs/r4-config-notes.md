# R4 subagent 2 — `config_documents` builder (src/config.rs) + main wiring spec

Owner file: `src/config.rs` only (this doc aside). New:
`pub fn config_documents(directory: &str) -> Vec<Value>`. No cargo run
per brief (`MEMORY: no cargo`); verified by rustfmt parse
(`rustfmt --edition 2024 --emit stdout src/config.rs`, exit 0; file is
rustfmt-clean) + manual audit. `load`/`strip_jsonc`/`discover_*`/
`global_config_path` signatures and bodies untouched.

## Shim baseline (run first, pre-change binary)

Server: existing `target/debug/opencode-rust`, port **14602**,
`OPENCODE_RUST_DB=/tmp/opencode/r4-2/shim.db`,
`OPENCODE_RUST_DIRECTORY=/tmp/opencode/r4-2`, `nice -n 10`. Test:
`RUST_TEST_URL=http://127.0.0.1:14602 nice -n 10 bun run ../core/script/test.ts test/config.test.ts`
from `/tmp/opencode/upstream/packages/server`. Log:
`/tmp/opencode/r4-2/config-before.log`. Result: **2 pass / 7 fail**
(9 tests). Server stopped afterwards.

| # | Test | Before | First failure |
|---|---|---|---|
| 1 | returns ordered config entries for the requested directory | FAIL | `document?.info.permissions` undefined at config.test.ts:44 — no document with `path == <project>/opencode.json` |
| 2 | updates the global shell without replacing unrelated JSONC | pass | — (PATCH routes_misc + shell list) |
| 3 | sets/clears global `mcp_apps` | FAIL | `readConfigDoc(...).info.experimental` non-object at :130 |
| 4 | updates/clears global title agent model | FAIL | `agents.title.model` non-object at :174 |
| 5 | preserves sibling title fields/other agents on clear | FAIL | `agents.title.system` undefined at :232 |
| 6 | overrides legacy `small_model` with empty native title | FAIL | `agents.title.model` non-object at :255 |
| 7 | subagent models independently, preserving siblings/legacy | FAIL | `agents.general.model` non-object at :316 |
| 8 | preserves V1 `agent`/`mode` siblings on set/clear | FAIL | `agents.reviewer` non-object at :408 |
| 9 | prunes agents block back to pristine file | pass | — (file-text only) |

All 7 failures are the same root cause in current `main.rs:165`
`get_config`: ignores `location[directory]`, returns one merged document
from the server dir with no `path`, unnormalized (R3 notes said the
same). Current response observed live:
`[{"info":{},"type":"document"}]`.

## Which failures this builder fixes (once main wires it, spec below)

All 7: #1 needs `location[directory]` → direct project document with
exact `permissions`, native `mcp.servers.docs` and no synthesized
`model`/`default_agent`/`headers`/`oauth` — builder does this.
#3–#8 need (a) the per-test shim global file found as a document
(builder's global resolution below finds the same file routes_misc
PATCHes), and (b) normalization: `experimental.{subagent_depth,mcp_apps}`
pass-through (#3), native `agents.<id>.model` string→
`{providerID,model[,variant]}` object (#4, #5, #7), `small_model` →
`agents.title.model` then native empty `agents.title` replacing it
wholesale (#6), legacy `agent` (`prompt`→`system`) and `mode`
(forced `mode:"primary"`) migration under native `agents` (#7, #8).
#2/#9 already pass and are untouched by this change.

## Upstream shape (verified)

- `packages/server/src/handlers/config.ts:9`: `config.get` →
  `Config.Service.use((c) => c.entries())` — bare entry array, no
  located wrapper.
- `packages/core/src/config.ts` `load()`: entries low→high =
  managed policies, integrations, wellknown, **globalSupplementary**
  (`loadDirectory(global)`: docs for `opencode.json`, `opencode.jsonc`,
  then `{type:"directory"}`), explicit, **direct**, then
  **projectSupplementary** (present `.opencode` dirs only, each
  `loadDirectory`: docs then `{type:"directory"}`), content, managed.
- `packages/schema/src/config.ts:142-156`: `Document{type:"document",
  path?: AbsolutePath, info}`, `Directory{type:"directory",
  path: AbsolutePath}`, `Entry = Document | Directory`. So directory
  entries **are** emitted by upstream: global always (when global
  enabled), each present `.opencode` dir. Direct ancestor files get
  no directory entries.
- `packages/core/src/config/discovery.ts`: `names =
  ["opencode.json","opencode.jsonc"]`; direct/project lists are
  root→cwd after reversal.

Builder order (per brief, matching existing Rust `load()`):
global docs + global directory entry → direct docs root→cwd →
`.opencode` docs root→cwd, each present `.opencode` dir followed by
its directory entry. Within a directory: `opencode.jsonc` then
`opencode.json` (i.e. `load()` order; upstream `loadDirectory` uses
json-then-jsonc — documented deviation, only matters when both files
exist). Global files already reached via an ancestor chain are
de-duplicated (upstream filters them from the project walk).
Missing/malformed/non-object-root files are omitted (upstream
`parseInfo` rejects them). Paths are absolute, lexically joined —
no canonicalization, so a caller-supplied `location[directory]`
string is preserved verbatim in `path`.
Not included (upstream has them, Rust `load()` does not): system
`/etc/opencode`, MDM preferences, wellknown/integration/content
documents, `{env:}`/`{file:}` substitution, `.claude`/`.agents` dirs.

## Global directory resolution (builder-internal)

`OPENCODE_RUST_GLOBAL_CONFIG_DIR` if set/non-empty → most recently
touched (`<600s`) temp `.../global/` dir (shim heuristic copied from
`routes_misc::find_shim_global_config`, same documented debt — remove
both when the shim forwards per-test server options) → real
`config_home()/opencode` (`$XDG_CONFIG_HOME/opencode` or
`~/.config/opencode`). This makes GET return the same file
`routes_misc::pick_global_config_file` PATCHes in shim tests.

## Normalization (`normalize_config`, port of core/config/normalize.ts + v1 migrate.ts)

Whitelist to canonical `Config.Info` fields; anything else dropped
(top-level `theme`, `logLevel`, `server`, `layout`, `subagent_depth`
included). Model references are always emitted in explicit object
form `{providerID, model[, variant]}` (string form decodes to this
upstream anyway). Highlights:

- Agents: legacy `agent` → `agents` (`prompt`→`system`,
  `disable`→`disabled`, `model`+`variant`→model object,
  `temperature`/`top_p`/unknown keys → `request.body`, legacy
  `tools`+`permission` → `permissions` rules, theme-name `color` →
  `#aaaaaa`, non-hex `#…` dropped); legacy `mode` same but
  `mode:"primary"` forced, replacing `agent` per-id; `small_model` →
  `agents.title.model` under any legacy title; native `agents`
  replaces per-agent **wholesale** (no field merge) — native invalid
  `color` (e.g. theme name) dropped, `name` dropped.
- Providers: legacy `provider` → `providers` (key rename
  `azure-cognitive-services`→`azure`,
  `google-vertex-anthropic`→`google-vertex`; `api`→`settings.baseURL`,
  `options` split into settings/headers/body with `setCacheKey`→
  `compatibility.supportsPromptCacheKey`, `npm`→`aisdk:` package
  specifier except `@opencode/ai/*`, model migration incl.
  cost/limit/capabilities/variants/thinking-blockBinding), native
  `providers` replaces per-key; invalid legacy options headers/body
  drops the provider (upstream).
- Atomics: `snapshot`→`snapshots`, `autoupdate` (true→`auto`,
  false→`disable`, `"notify"`→`notify`) → `update`,
  `autoshare:true`→`share:"auto"`, `attachment`→`media`; native
  `update`/`share`/`snapshots`/`media` win. Top-level `model` kept
  (provider-ID renamed), `default_agent` kept — only when present in
  the file, never synthesized.
- Permissions: `tools` rules, then legacy `permission`
  (string/map, `bash`→`shell`, `write|patch|apply_patch`→`edit`,
  `task`→`subagent`), then native `permissions` (media tool renames);
  rules reduced to `{action,resource,effect}`.
- MCP: direct legacy `mcp.<name>` servers → `mcp.servers.<name>`
  (`enabled`→`disabled`, numeric `timeout`→
  `{startup,catalog,execution}`, snake_case oauth kept); native
  `mcp.servers` wins per-server; `mcp.timeout` /
  `experimental.mcp_timeout` → `mcp.timeout`; enabled-only entries
  omitted. No `headers`/`oauth` keys are synthesized.
- Also: `command`→`commands`, `reference`→`references`,
  `plugin`→`plugins` (tuples→`{package,options}`), `skills`
  (array or `{paths,urls}`), `instructions` (arrays only),
  `compaction` (`preserve_recent_tokens`→`keep.tokens`,
  `reserved`→`buffer`), `policies` (incl. generated from
  `enabled/disabled_providers` and `experimental.policies`),
  `experimental` (flag-registry booleans incl. `mcp_apps`/
  `env_secrets`, `subagent_depth`; unsupported
  `disable_paste_summary` etc. dropped), `watcher{ignore}`,
  `formatter`/`lsp` selections, `identities`, `tool_output`,
  `websearch`, `worktree`, `warming`, `enterprise`.
  Diagnostics/conflict notes are dropped (upstream only logs them);
  invalid sub-values are filtered field-wise instead of upstream's
  whole-entry decode rejection (except non-object roots, rejected).

Unit tests added in `src/config.rs` (temp dirs via `std::env::temp_dir`,
no new deps): upstream #1 document shape; legacy agent/mode/
small_model + native wholesale override + variant/color; legacy
provider (+azure) and native override; unknown keys incl. `theme`;
legacy/native MCP; permissions/experimental/compaction merge;
entry ordering (global→direct→`.opencode` with directory entries);
pub wrapper location lookup; malformed-file omission + global dedup.

## Main wiring spec (`src/main.rs` `get_config`, main owner)

Replace the current handler (lines 165–168) with a bare-array handler
using the existing query helpers (`list_models` pattern, main.rs:133):

```rust
async fn get_config(
    State(s): State<AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Json<Value> {
    let pairs = parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = query_one(&pairs, "location[directory]").unwrap_or_else(|| s.directory.clone());
    Json(json!(config::config_documents(&dir)))
}
```

Requirements: bare JSON array (upstream `config.get` returns
`Entry[]` directly — no `located()` wrapper, no `{data}`); honor
`location[directory]` verbatim (test #1); fall back to
`State.directory` (tests #3–#9 `readConfigDoc` sends no query — the
builder's global resolution then supplies the shim global document);
keep the existing route registration `.route("/api/config", get(get_config))`.
No other handler changes needed. After wiring + rebuild, expected
shim result for config.test.ts: **9/9** (modulo shim-global timing
heuristics shared with routes_misc PATCH).

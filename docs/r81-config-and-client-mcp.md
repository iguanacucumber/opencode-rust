# R81 — config variable substitution, client-MCP attach stack, push assertions

Date: 2026-12-16. Base commit `a0a0544`.

Bounded parity + hot-path slice:

- **Config `{env:NAME}` / `{file:path}` substitution**
  (`src/config.rs`): port of upstream `ConfigVariable.substitute`/
  `substituteEnv` (`core/config/variable.ts`, tested by
  `core/test/config/config.test.ts` "substitutes environment
  variables and relative file contents"). Applies to merged
  `config::load`, normalized `config_documents` entries, raw
  `policy_documents`, and the CORS raw re-read:
  - `{env:NAME}` → process env or empty; raw value preferred when
    the document still parses, JSON-string-escaped fallback when
    raw breaks JSON.
  - `{file:path}` → file content trimmed and JSON-string-escaped,
    relative to the config file's directory with `~/` home
    expansion; missing/unreadable files substitute empty; `{file:}`
    tokens inside `//` line comments are preserved.
  Pure helper takes an injected env lookup, with two unit tests
  pinned to the upstream example (missing env, `false` flag,
  Windows/quoted token, relative token, missing file, directory
  token, raw-vs-escaped env parseability).
- **Client-MCP stacked same-name attaches** (`src/pty_ws.rs`):
  `CLIENT_MCP_ATTACHES` is now a per-`(directory,name)` stack of
  live attaches instead of one slot. Newest attaches on top;
  unregister removes by pointer identity anywhere, prunes closed
  entries, and when the top closes promotes the previous live
  attach with a bounded `tools/list` refresh (`tokio::spawn` +
  `catalog_timeout`; safe no-op without a runtime). `list_changed`
  on hidden attaches updates only their own cache; the served top
  is unchanged until promotion. Four unit tests cover latest-wins,
  fallback + refresh on top close, lower-close no-op, and closed
  pruning/identity removal.
- **Single-load policy documents for provider listing**
  (`src/routes_misc.rs`, `src/main.rs`): extracted
  `policy_match_effect_in_documents`; `/api/provider` loads
  `config::policy_documents` once per request instead of walking
  and parsing all config files twice per provider.
- **Single-row active session lookup** (`src/storage.rs`,
  `src/session.rs`): `Db::get_active_session(id)` queries
  `WHERE id = ?1 AND COALESCE(archived, 0) = 0` for
  `Engine::load_or_get` instead of `list_sessions()` parsing every
  non-archived session row.
- **Push route test exclusions restored**
  (`tests/official_experimental.rs`, `push_device_crud`): re-added
  upstream `push-routes.test.ts:72-81/:140-153` assertions now that
  Rust returns 400 for non-https callback URL, non-UUID device id,
  past bell `until`, and child-session bells on both device/shared
  routes; parent bell 200/delete 204; cleared list asserts both
  session maps empty. Stale exclusion comment replaced.

## Verification

- Targeted: `config_substitution` **2/2**; `client_mcp` **10/10**;
  `official_experimental::push_device_crud` **1/1**.
- `cargo test --locked --tests`: **1848 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r81a-cargo-tests.log`).

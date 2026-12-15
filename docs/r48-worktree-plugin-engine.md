# R48 — Worktree plugin engine in the Rust plugin host

Date: 2026-12-15. Base commit `7805f45`.

## Result

`scripts/upstream-c.sh worktree`: **6 pass / 0 fail** (32 expect calls).
The Bun-side worktree plugin engine and proxy (`handleWorktreeProxy`,
`worktreeServers`, `WorktreeProjectState`, plugin strategy execution,
response merging, session-root tracking) were removed from the upstream
shim (`packages/server/src/fetch.ts` and `fixture/server.ts`). The fixture
proxy now forwards `/api/session` and `/api/worktree*` as ordinary HTTP;
every worktree test reaches the Rust server directly.

Rust now owns the whole worktree plugin path:

- **Project plugin root / boot metadata** (`src/routes_misc/integrations.rs`):
  roots come from the stored strategy-less inventory rows; the canonical
  plugin root is the first root whose `opencode.json` has a non-empty
  `plugins` array; destination resolution matches upstream (root
  `worktree.directory` first, then server-config `worktree.directory`,
  else `<config>/worktrees`). The boot payload carries `projectID`,
  `configDirectory`, `roots`, `destination`, and `location.project`
  (`{id, directory, canonical}`).
- **Plugin host bootstrap** (`src/plugin_rpc.rs`, `src/plugin_host.rs`):
  `host_request_with_boot` injects `__opencode_boot_meta` into the JS
  context before plugin modules load, so a delegate plugin's `setup` can
  call `ctx.worktree.create` using registrations made by earlier plugins
  in the same config. `plugin_worktree_{boot,create,remove,refresh}[_async]`
  expose the engine to the route layer. Direct per-thread callbacks
  `__opencode_fs_{mkdir,realpath,exists}` and `__opencode_spawn` execute
  local filesystem/worktree git commands synchronously without re-entering
  the location channel (no deadlock during setup-time create).
- **JS host domains** (`src/plugin_host_prelude.js`):
  - `ctx.worktree.transform/create/remove/list/refresh` with synchronous
    transform registration, selected-strategy semantics (later add wins),
    destination/name collision handling, canonicalized results, recorded
    strategy rows, and `Worktree.OperationError` (`forceRequired`)
    propagation;
  - `ctx.storage.get/set/remove/scan` per project;
  - `ctx.location.project` from boot metadata; absent plugin options
    normalize to `{}` (delegate plugins read `ctx.options.projectID`);
  - bounded `Bun.spawn` + `Response` emulation for plugin CLI calls
    (local process output returned as JSON by `plugin_host::host_spawn`);
  - host ops `worktree_boot`, `worktree_create`, `worktree_remove`,
    `worktree_refresh` returning strategies/selected/rows/entries.
- **Worktree routes** (`src/routes_misc/integrations.rs`):
  - `POST /api/worktree` invokes the selected plugin strategy when a
    plugin strategy is registered (else existing builtin git), merges
    recorded rows into the Rust inventory and maps plugin errors to
    `WorktreeError` (including `data.forceRequired`);
  - `DELETE /api/worktree` runs the stored plugin strategy (canonical
    checkout still re-registered before removal, even on failure), drops
    the inventory row on success, and falls back to the existing builtin
    git strategy for `"git"` rows;
  - `POST /api/worktree/refresh` boots canonical plugins, merges rows
    created during setup (delegate plugins), calls every registered
    strategy's `list(root)` over stored roots, and merges discovered rows
    into the refreshed inventory.
- **Rust plugin shims** (`src/plugin_host.rs`,
  `src/plugin_rpc.rs`): `@opencode/plugin` exports `Worktree` with
  `OperationError` and `StrategyID`.
- **Tests**: `plugin_host::host_tests::worktree_plugin_host_boot_create_refresh_remove_roundtrip`
  covers boot, delegate setup create via `ctx.location.project.id`,
  strategy discovery, create and remove through a temp git repo using the
  fixture-style plugin (`ctx.storage`, `Bun.spawn`, `Response`,
  `Worktree.OperationError`).

## Verification

- `cargo test --locked --bin opencode-rust worktree_plugin_host_boot_create_refresh_remove_roundtrip`:
  **1 passed / 0 failed**.
- `scripts/upstream-c.sh worktree`: **6 passed / 0 failed** (32 expect
  calls) with the shim worktree engine removed.
- `cargo test --locked --tests`: **1786 passed / 0 failed / 9 ignored**
  (29 targets; `/tmp/opencode/r48c-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64** (23 files), B **42/42** (13),
  C **36/36** (15) (`/tmp/opencode/r48c-a.log`, `r48c-b.log`,
  `r48c-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk).
- Updated shim snapshot: `docs/r48-shim.diff` (**2379 lines** vs pristine;
  no `handleWorktreeProxy`/worktree plugin engine remains).

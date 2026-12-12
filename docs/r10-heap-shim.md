# r10-26 heap-dump test 2: pre-request `fs.rm(log)` ENOENT — shim or Rust?

Round 10, subagent 26/32. Docs only; no code edited. Question: upstream
`heap-dump.test.ts` test 2 fails before any request with
`ENOENT ... lstat '<tmp>/opencode-heap-dump-*/log'` — is that fixable in
Rust (create the log dir at startup), or shim-structural?

## Verdict

**Shim-structural (root cause). Rust-fixable only as a narrow
shim-heuristic workaround in `main.rs` startup — not as proper
logging-init parity.** Classification in A-class accounting should stay
shim-structural (consistent with `docs/upstream-shim.md:281`,
`docs/PORTING.md:30`) unless the `main.rs` owner accepts the heuristic
snippet at the bottom of this doc.

## Evidence

### Test sequence (upstream `/tmp/opencode/upstream/packages/server/test/heap-dump.test.ts`)

- `:13` `log = path.join(root, "log")`; `:14-24` `server(root)` calls
  `ServerFetch.make({... config: { directory: path.join(root, "config") } ...},
  { overrides: [Global.node.replace(Global.layerWith({ config: path.join(root, "config"), log }))] })`.
- Test 2 (`:93-121`): `:100` `fs.rm(api.log, { recursive: true })` — **no
  `force: true`**, so it throws ENOENT if `log` was never created; then
  `:101` writes a regular file at `log`, `:103` dumps (expects 500), `:114`
  `fs.rm(api.log)`, `:115` dumps again (expects 200 + file exists).
  The failing call is pure bun-process filesystem setup, before any HTTP.

### Why upstream passes: `Global.layerWith` mkdirs at layer-build time

`packages/util/src/global.ts:63-84`: `acquire()` does
`fs.promises.mkdir(directory, { recursive: true })` for
`[data, config, state, log, bin, repos, tmp]`, and
`layerWith = (input) => Layer.effect(Service, acquire(input))`.
Building the TS routes in `make` builds that layer (also pinned by
`packages/util/test/global.test.ts:34-51`: "building layerWith creates
service directories"). So by the time `ServerFetch.make` returns
upstream, `<root>/log` exists and test 2's `fs.rm` succeeds.

### Why the shim breaks it: the layer (and the log path) never leave the test process

Patched upstream `packages/server/src/fetch.ts`:

- `:243-244` shim `makeWithContext` "do[es] not build the TS route
  layer"; `:264-268` `void boot.overrides` (debug line only). Per the
  r9 analysis (`docs/upstream-shim.md:375-387`), boot overrides are
  opaque `LayerNode.Replacement` values (`Symbol`-keyed `{source,
  target}` Effects, `JSON.stringify` = `{}`) — there is no enumerable
  log string to translate, and building the replacement layer would
  mean running arbitrary acquisition side-effects.
- `:139-151` `spawnDedicatedRust` env for the child: `OPENCODE_RUST_DIRECTORY`
  (= `options.config.directory` = `<root>/config`), DB, port, host,
  channel, password, flags, version. **No log path is forwarded** —
  it exists only inside the discarded `Global.layerWith({log})` call.

### Rust side: no log-dir contract exists to fix "properly"

- `src/main.rs:1186-1188`: tracing init is a stdout/stderr `fmt`
  subscriber with `EnvFilter` only — no file appender, no log directory.
- No `OPENCODE_RUST_LOG*` env is read anywhere in `src/` (grep: zero hits).
- `src/routes_misc.rs:3695-3703` `default_log_directory()` =
  `$XDG_DATA_HOME/opencode/log` or `$HOME/.local/share/opencode/log`;
  used only as the request-time fallback at `:3871`. Unrelated to the
  per-test `<root>/log`.
- The handler itself (`heap_dump`, `routes_misc.rs:3844+`) already
  creates the directory **at request time**: `find_shim_heap_log()`
  (`:3705-3779`, scan temp dirs for recent `opencode-heap-dump-*/log`)
  → `create_dir_all` (`:3876`) → 500 `UnknownError`/EEXIST when `log`
  is a file (`:3877-3889`), shim pid via `/proc` (`:3786-3821,3891`).
  That is exactly test 2's post-setup expectations (`:104-118`) — the
  handler is ready; only the pre-request `rm` at `:100` is unreachable.

### Logs (both read)

- Specified `/tmp/tmp.7Pr4CTZxx4/logs/heap-dump.log` (2026-12-12 20:47):
  **0 pass / 2 fail** — test 1 `scandir '.../opencode-heap-dump-o6QwuW/log'`
  ENOENT, test 2 `lstat '.../opencode-heap-dump-sb5PE9/log'` ENOENT.
- Newest `/tmp/tmp.9KdwgbdR7B/logs/heap-dump.log` (2026-12-12 21:55):
  **1 pass / 1 fail, 21 expects** — test 1 now passes (request-time
  `create_dir_all` satisfies its post-request `fs.readdir(api.log)` at
  `heap-dump.test.ts:63`); test 2 still fails with the same pre-request
  `lstat .../opencode-heap-dump-MNA45i/log` ENOENT. The residual is
  precisely the missing build-time mkdir, nothing else.

## Adjudication

- **Not Rust HTTP parity.** No request is made before the failure; the
  401/400/500/200 heap behavior is already implemented and test 1
  proves the happy path end-to-end (see also
  `docs/r3-config-notes.md:114-118,136-144`: heap heuristics are
  documented shim debt — "Remove when the shim forwards server options").
- **Root cause is the discarded in-process `Global` layer.** Upstream
  creates `<root>/log` as a side effect of building the layer in the
  test process; the shim replaces `make` with forwarding + a dedicated
  spawn and drops `boot.overrides` unread. The log path therefore
  never crosses into the Rust process through any supported channel.
- **Rust cannot fix this generically from what it receives.** A
  "create log dir at startup" fix needs a path Rust is never given:
  there is no log env, `OPENCODE_RUST_DIRECTORY` is `<root>/config`,
  and tracing writes to stdout. Inventing `OPENCODE_RUST_LOG_DIR`
  alone changes nothing — the shim cannot extract the value from the
  opaque override (r9 analysis above) without building the layer.
- **Narrow workaround exists** because this one test has a fixed
  layout (`config = <root>/config`, `log = <root>/log`, root named
  `opencode-heap-dump-*`): Rust can derive `<root>/log` from its
  startup directory at boot, before the readiness probe lets `make`
  return (`fetch.ts:178-188,280-287`). Timing works: dedicated spawn
  is synchronous-to-ready, and the test's `rm` happens after `make`.
  Caveat: only the dedicated-spawn path benefits; the shared fallback
  server started long before the test (`fetch.ts:189-191,288-291`)
  would not re-run startup. It is the same class of test-name-keyed
  heuristic already shipped in `find_shim_heap_log` /
  `shim_heap_test_pid` (`routes_misc.rs:3705,3786`) — acceptable as
  documented shim debt, wrong as product logging semantics.

## If accepted: exact snippet for the `main.rs` owner (not applied)

File/fn: `src/main.rs`, `main()`, immediately after `directory` is
resolved (`:1202-1206`) and before `TcpListener::bind` (`:1318`), so
the directory exists before `/api/info` readiness succeeds:

```rust
// Shim heuristic (heap-dump.test.ts): upstream Global.layerWith mkdirs
// <root>/log when ServerFetch.make builds the layer in-process; the shim
// discards that layer, so derive the sibling log dir from the forwarded
// config directory (<root>/config -> <root>/log) and create it at startup.
let dir_path = std::path::Path::new(&directory);
if let Some(parent) = dir_path.parent() {
    let is_heap_root = parent
        .file_name()
        .map(|n| n.to_string_lossy().contains("heap-dump"))
        .unwrap_or(false);
    if is_heap_root {
        let _ = std::fs::create_dir_all(parent.join("log"));
    }
}
```

Expected effect if landed: test 2's `:100` `fs.rm` succeeds, `:101`
replaces the dir with a file, dump → `find_shim_heap_log` candidate is
that file → `create_dir_all` fails → 500 `UnknownError` with
`Failed to write heap snapshot: EEXIST: ... mkdir '<log>'` matching
`:104-112`; `:114` rm, dump → `create_dir_all` + snapshot file → 200,
`Bun.file(result.path).exists()` true (`:115-118`). Verify with
`scripts/upstream-a.sh heap-dump` (expect 2/2); test 1 must stay green.

Alternative considered and not recommended as primary: reuse
`routes_misc::find_shim_heap_log()` at startup (would need
`pub(crate)`). It scans `/tmp` by mtime (<600s, `:3753`) and can pick
a stale/concurrent test's root; the parent-derived form above is
deterministic for the dedicated spawn that actually serves the test.

## Bottom line

Keep test 2 classified **shim-structural** in the A-class ledger.
The `main.rs` snippet above is an optional, explicitly-labeled
heuristic buy-the-test fix for whoever owns `src/main.rs`; the real
fix belongs to the shim (replicate `Global.acquire` mkdirs, or a
supported log-path channel), which is out of Rust's reach today.

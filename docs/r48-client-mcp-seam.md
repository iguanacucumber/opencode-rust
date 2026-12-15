# R48 — Client-MCP WebSocket bridge + MCP seams in Rust

Date: 2026-12-15. Base commit `ecb7a3d`.

## Change

Upstream `client-mcp.test.ts` builds routes on a real Node HTTP server,
dials `/api/experimental/client-mcp` over WebSocket with fake MCP hosts,
and reads `Mcp`/`Tool`/`McpTool`/`LocationLifecycle` services from the
in-location context. Previously `scripts/upstream-c.sh` forced
`RUST_SHIM_ROUTES=0` for this file, so it ran the real upstream TS graph
(and its `ServerProcess` test was vacuous without `RUST_SHIM_PROCESS=1`).

Now the `createRoutes` forwarder serves it from Rust:

- **WS bridge** (`routes.ts` `rustShimRouter`): on a WebSocket upgrade to
  `/api/experimental/client-mcp`, the shim dials the dedicated Rust child
  with the same query/headers *first*; only an accepted attach (101)
  upgrades the Effect socket, so rejected attaches (invalid name, bad/
  reused ticket, missing credentials) never surface as `open` upstream.
  Frames pump both ways (`runPtySocket` + Bun WebSocket), close codes
  propagate verbatim (1011 attach failure, 1012 reload), and each proxied
  socket retains its lifecycle generation until it drains.
- **Fake in-location services** (`contextFor` + top-level context):
  `Mcp.Service` (`tools`/`callTool`), `McpTool.Service` (`flush`),
  `Tool.Service` (`list` → seam-derived `server_tool` ids), and a stored
  per-generation `LocationLifecycle.Service` (sync `isClosed`/
  `isRetained`; generation bumps synchronously before a forwarded
  `/api/location/reload`, old generation closes as its sockets drain).
- **Rust seams** (`routes_misc/artifact.rs`):
  `POST /__rust_shim/client_mcp_tools` merges attached client tools over
  configured local tools (attached shadows by mapped name, raw entries
  preserved plus `server`); `POST /__rust_shim/client_mcp_call` relays
  attached-first (server-level), else configured local MCP, errors →
  `400 {message}`. Rust also now registers the attach location in
  `location_tracker` on successful client-MCP upgrade (parity for
  `LocationServiceMap.has` via `/api/debug/location`).
- Runner: `upstream-c.sh` drops the `RUST_SHIM_ROUTES=0` forcing and sets
  `RUST_SHIM_PROCESS=1` per-file for client-mcp (ServerProcess leg).

Known limits: stacked same-name attaches are latest-wins in Rust (no
fallback) vs upstream stack; lifecycle retention is mirrored from proxied
socket count in the shim (direct-to-Rust sockets bypass the mirror).

Test: `official_mcp.rs::client_mcp_seam_tools_and_call_relay_to_attached_host`.

## Verification

- `scripts/upstream-c.sh client-mcp`: **6 pass / 0 fail** (22 expects),
  including reload 1012 sequence and ServerProcess shutdown leg.
- `cargo test --locked --tests`: **1796 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48j-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48j-a.log`, `r48j-b.log`, `r48j-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).

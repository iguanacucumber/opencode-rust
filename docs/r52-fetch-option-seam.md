# R52 — Embedder fetch bridge in Rust

Date: 2026-12-16. Base commit `51cde86`.

`fetch-option.test.ts` (was NOT-RUN) passes an embedder `options.fetch`
that must carry all outbound traffic: the Console config probe after
credential creation and a remote MCP gateway (`mcp.invalid`, answered by
the embedder fetch itself). The shim gates self-blocked on `options.fetch`.
Now Rust-served:

- Gate (`routes.ts`): `createRoutes` forwards when
  `RUST_SHIM_FETCH_OPTION=1`; dedicated spawn required (die otherwise).
- Bridge (shim): loopback token-gated HTTP server in `rustShimRoutes`;
  Rust POSTs `{method,url,headers,bodyBase64}` and the embedder fetch
  executes the byte-exact request; reply is
  `{status,statusText,headers,bodyBase64}` (502 on embedder error).
  URL/token reach the child via spawn env scrub+set (`fetch.ts`).
- Rust `src/fetch_bridge.rs`: `outbound_fetch` (inert when env unset).
  Wired into `remote_http_exchange` (bridged branch joins existing
  JSON/SSE parsing; SSE buffered variant reuses the same accumulator),
  the credential-create console probe (`GET {server}/api/v2/config`
  with Bearer key, bridge-only), and the `client_mcp_tools` seam ensure.
  Bridge mode prefers `server/discover` in remote startup (upstream
  stateless flow), falling back to `initialize`.

Accepted limits: buffered (non-streaming) bridge responses; redirect
policy is manual (embedder fetch decides); event-stream GET loop stays
direct (unbridged).

Test: `official_mcp.rs::fetch_bridge_credential_probes_console_config`
(loopback stub bridge records the delegated probe verbatim).

NOT-RUN 11→10, C runner 64→65 (24 files).

## Verification

- `scripts/upstream-c.sh fetch-option`: **1 pass / 0 fail**.
- `cargo test --locked --tests`: **1806 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r52b-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **65/65**
  (`/tmp/opencode/r52b-a.log`, `r52b-b.log`, `r52b-c.log`); client-mcp
  regression green inside C.
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 24 / NOT-RUN 10.

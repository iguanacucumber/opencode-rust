# R54 — Machine-Iroh endpoint injection in Rust

Date: 2026-12-16. Base commit `8fa856d`.

`machine-iroh.test.ts` (was NOT-RUN, 12 tests) builds the TS server
in-process and captures the home Iroh endpoint through `Iroh.Testing`
(loads counter + `watch(endpoint)`), then dials it with a TS worker over
real QUIC. The Rust transport (lazy endpoint, Noise XX pairing, hello,
flush-before-1008, route/rtt status, file write/read HTTP, relays
config) was already complete from r44 fixes; this slice restores the
gated r44-style shim, updated:

- `routes.ts` (env-gated `RUST_SHIM_IROH=1`, dedicated spawn required):
  captures the test's `Iroh.Testing` at layer-build; on the first
  machines-enabled `POST /api/experimental/machine` whose reach fits
  (join-length approximation vs `Join.MAX_LENGTH=4096`) it emulates the
  upstream listen head on the loaded binding (preset order:
  applyMinimal/applyN0[+customFromUrls+relayMode]/applyN0DisableRelay →
  secretKey → alpns → bind → close), discovers the Rust child's UDP
  sockets via `/proc/<pid>/fd` inodes × `/proc/<pid>/net/udp{,6}`, and
  calls `watch` with a fake endpoint carrying `127.0.0.1:<port>` strings.
  Builder throws are caught (upstream fallback semantics): the add
  response drops `iroh` reach entries (WebSocket-only invite) and relay
  mode falls back to public.
- Fakes (root context, gated): `Machines` (list/get/files proxying Rust
  file read/write HTTP, connect/ready recording, transferPolicy by relay
  mode), `Identity` (seed = spawn seed; publicKey derived via a temp
  binding endpoint), `KV.scan` shim-answered empty (documented; Rust has
  no KV scan surface — only asserted empty after failed adds).
- Spawn: shared home seed via `OPENCODE_RUST_MACHINE_HOME_SEED`
  (fetch.ts opt) so shim Identity and the Rust endpoint share the home key.

TS-fixture legs (pure carrier units, direct-listen preset order, relay
URL schema matrix) pass bun-side by construction and are labeled as such
in the ledger — the wire legs (pairing, refusal 1008, hello-refused
flush, files both ways, redial path, oversized reach, relays invite)
are Rust-served over real QUIC.

NOT-RUN 10→9, C runner 65→77 (25 files).

## Verification

- `scripts/upstream-c.sh machine-iroh`: **12 pass / 0 fail**.
- `cargo test --locked --tests`: **1809 passed / 0 failed / 6 ignored**
  (`/tmp/opencode/r54a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r54a-a.log`, `r54a-b.log`, `r54a-c.log`); client-mcp +
  machine-workspace-routes regressions green inside C.
- `scripts/official-full.sh --check`: OK (69 = 69); mentions
  A 23 / B 13 / C 25 / NOT-RUN 9.

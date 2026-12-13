# R20-12 — dependency audit (docs only)

Round 20, subagent 12. Docs only: no `Cargo.toml`/`Cargo.lock` edits,
no `src/` edits, **no cargo build/test** (memory: `no builds`;
`cargo tree --locked --offline` and lockfile/manifest reads only — they
do not compile).

**Bottom line:**

- All **13 direct deps are live** in `src/`; none is stale/unused.
- **Zero same-major duplicates** anywhere in the lock. The 8
  multi-version names are split-major ecosystem pairs; only `base64`
  and `getrandom` are duplicated in the host (linux) binary, and both
  are tiny. No action available from our manifest for either.
- The two features posed as suspects are **both load-bearing**:
  `axum/ws` (PTY/tunnel/machine-link/client-MCP sockets) and
  `reqwest/rustls-tls` (all provider + catalog traffic is HTTPS). The
  reqwest line is already lean (`default-features = false` excludes
  openssl/native-tls, h2, system-proxy, gzip/brotli, cookies, socks,
  blocking, http3).
- The **only clean crate removal available** is
  `tracing-subscriber/env-filter` → drops `regex-automata` +
  `matchers` (est. <3% of binary; low-confidence estimate, §6). Cost:
  `RUST_LOG` filtering, which is currently undocumented in
  README/STARTUP/scripts.
- **MSRV 1.89 has zero headroom**: `rusqlite 0.44.0` declares
  `rust-version = 1.89.0` exactly and pins our declared MSRV. No
  locked crate declares >1.89. `hmac 0.12.1`/`sha2 0.10.9` (added r19)
  declare **no** `rust-version` (2018-edition RustCrypto manifests) —
  low risk, but unverifiable from the manifest; needs a 1.89-toolchain
  build to close (§4).
- **This is not a `cargo audit`.** No `cargo-audit`/`cargo-deny`
  binary or advisory DB exists locally, and registry/network queries
  were out of scope. §5 states exactly what was and was not checked.
  A real advisory run with a fetched DB is still owed before release.

## Snapshot and method

- Audit date **2026-12-13**. HEAD `fcaf08a` (2026-12-13 11:00 +0400,
  "feat(parity): session streaming, catalog memory, pairing
  cookies"); `Cargo.toml`/`Cargo.lock` clean in the worktree.
- `Cargo.lock` is git-tracked, **191 packages** (root + 190
  crates.io registry; every non-root `source` is
  `registry+https://github.com/rust-lang/crates.io-index` — no
  git/path deps). Checksums are present in the lock as usual.
- Graph sizes (name,version pairs, counted from `cargo tree
  --prefix none` output):

  | Resolution | Pairs | Names |
  |---|---|---|
  | Lockfile total (incl. root) | 191 | — |
  | Host linux, `-e normal` | 137 | 135 |
  | `--target all -e normal` | 167 | 163 |

  The gap lock→host is optional/other-target material: reqwest
  `http3`/quinn (feature off), wasi/wasm-bindgen stack (getrandom/r-efi
  targets), `windows-sys` (windows target), proc-macro/build edges.
  Lock presence ≠ compiled into the linux binary.
- Binary baseline for size talk: `target/release/opencode-rust`,
  **10,381,688 B**, sha256 `b7df703bbb99…`, mtime 2026-12-13
  10:58 +0400 (2 min pre-commit; treat as current-tree size ± noise).
  Last recorded in PERF (r19-6): 10,026,488 B. The +355,200 B since
  then coincides with pairing-cookie/HMAC work **and** other `src/`
  growth in `fcaf08a`; it cannot be attributed to hmac/sha2 alone.
  Release profile: `opt-level 3`, fat LTO, `codegen-units = 1`,
  `panic = "abort"`, `strip = true` (`Cargo.toml:35-40`) — dead code
  is largely eliminated, so feature trims that only remove unused API
  surface save ≈0 bytes; real savings need whole-crate/data removal.
- Usage evidence: word/path greps over all 24 `src/**/*.rs` files
  (anchors below). MSRV/feature evidence: `rust-version` and
  `[features]` fields read from the cached registry manifests under
  `$CARGO_HOME/registry/src` (`CARGO_HOME=/home/user/.local/share/cargo`)
  matching each locked version — all 190 registry crates were cached
  locally, so the sweep is complete except where noted.
- Env toolchain is rustc/cargo 1.100.0 — proves nothing about 1.89.

## 1. Direct dependencies (13) — all live

Declared in `Cargo.toml:14-26`; versions from `Cargo.lock`.

| Dep (spec) | Locked | Licence | Declared MSRV | `src/` evidence | Verdict |
|---|---|---|---|---|---|
| `axum` 0.8, `ws` | 0.8.9 | MIT | 1.80 | `main.rs` router/middleware; `routes_misc.rs` handlers; `extract::ws` in `pty_ws.rs:62`, `tunnel_ws.rs:34`, `routes_misc.rs:5991,6500,10793,10797,12944` | Keep |
| `tokio` 1, 7 features | 1.54.2 | MIT | 1.85 | 11 files: `#[tokio::main]` `main.rs:2009`, `TcpListener::bind` `main.rs:2220`, `sync::{broadcast,mpsc,oneshot}` `events.rs:23`/`space.rs:36`/`oauth_callback.rs`, `time::timeout/sleep`, `spawn_blocking` | Keep |
| `serde` 1, `derive` | 1.0.230 | MIT/Apache-2.0 | 1.71 | `types.rs:1` derives; hand-written `serde::de` impls `catalog.rs:356ff` (streaming catalog parse, r19) | Keep |
| `serde_json` 1 | 1.0.157 | MIT/Apache-2.0 | 1.71 | 21 files; `json!`/`Value`/`to_string`/`from_str` throughout | Keep |
| `reqwest` 0.12, `default-features=false`, `[json, stream, rustls-tls]` | 0.12.28 | MIT/Apache-2.0 | 1.64.0 | `providers/{mod,go,openrouter,config_provider}.rs`; client builder `main.rs:39-45` (timeout 600 s, user-agent) | Keep (§3) |
| `futures-util` 0.3 (default) | 0.3.34 | MIT/Apache-2.0 | 1.71 | `StreamExt`, `stream::{unfold,once,iter}`, `.boxed()`, `future::{join,join_all}` — `main.rs:1483,1515`, `providers/mod.rs:767,1180,1873`, `session.rs:7` | Keep; trim candidate §6-R2 |
| `tracing` 0.1 | 0.1.44 | MIT | 1.65.0 | `warn!/debug!/info!` in 7 files (`pty_ws.rs`, `catalog.rs`, `main.rs:2221`, `session.rs`, `mcp_runtime.rs`, providers) | Keep |
| `tracing-subscriber` 0.3, `env-filter` | 0.3.23 | MIT | 1.65.0 | **Thinnest use**: exactly one call site, `main.rs:2011-2012` (`fmt().with_env_filter(EnvFilter::try_from_default_env() … "info")`) | Keep dep; feature = §6-R1 |
| `rusqlite` 0.44, `bundled` | 0.44.0 | MIT | **1.89.0** | `storage.rs` (`rusqlite::{Connection,OptionalExtension}`, `params!`, `query_map`) — the durable session/message store | Keep (§3, §4) |
| `anyhow` 1 | 1.0.105 | MIT/Apache-2.0 | 1.68 | `anyhow::Result`/`Context` across 9 files; the binary's error type | Keep |
| `bytes` 1 | 1.12.2 | MIT | 1.57 | Named type in signatures: SSE stream item
`Stream<Item = Result<bytes::Bytes, reqwest::Error>>` (`providers/mod.rs:762`, `go.rs:1578`, `openrouter.rs:1850`, `config_provider.rs:1649,1697`) and file stream `routes_misc.rs:1352`. (Word-counts of "bytes" in src are inflated by ordinary variable names.) | Keep (0-byte removal anyway: transitive everywhere) |
| `hmac` 0.12 (r19) | 0.12.1 | MIT/Apache-2.0 | *unset* (§4) | `pairing.rs:39,148` + `routes_misc.rs:8,11328` — `Hmac::<Sha256>::new_from_slice`/`finalize` for pairing-session + machine-file ticket signing | Keep |
| `sha2` 0.10 (r19) | 0.10.9 | MIT/Apache-2.0 | *unset* (§4) | `pairing.rs:41,150` + `routes_misc.rs:10,11330` — `Sha256` digest for the above | Keep |

No dep is used only by `tests/` (tests grep: only incidental mentions
of axum/serde/serde_json/tracing/bytes-words). No dep could be moved
to `[dev-dependencies]`.

Introduced-weight note on the r19 pair: `hmac`+`sha2` pull the
RustCrypto digest stack (`digest`, `crypto-common`, `generic-array`,
`block-buffer`, `cpufeatures 0.2`, `subtle` — the last already present
via rustls-webpki). Combined source trees ≈180 KiB; after LTO the
binary cost is small (order tens of KB; **estimate, unverified** —
no per-crate attribution was run, and the build prohibition forbids
`cargo bloat`). They guard the auth tokens audited in `docs/r19-auth.md`;
removing them means hand-rolling HMAC-SHA256, which is worse, not leaner.

## 2. Duplicate versions

Method: lock grouped by name; `cargo tree --locked --offline
--duplicates` (host); `--target all -e all -i <crate>@<ver>` for chains.

**Headline: no two locked versions share a major** (for 0.x crates the
minor *is* the breaking axis, so e.g. `base64 0.22`+`0.23` is a
split-major pair, not a same-major dup). The 8 multi-version names:

| Crate | Versions | Host linux binary? | Who pulls each |
|---|---|---|---|
| `base64` | 0.22.1 / 0.23.1 | **Both** | 0.22: `axum` (ws) + `reqwest`; 0.23: `hyper-util` (via axum + reqwest/hyper-rustls) |
| `getrandom` | 0.2.17 / 0.3.4 / 0.4.4 | 0.2 + 0.3 **yes**; 0.4 no | 0.2: `ring` (rustls); 0.3: `rand_core 0.9` ← `rand 0.9` ← `tungstenite` (axum ws); 0.4: `rand 0.10` ← `quinn-proto` (reqwest http3, off) |
| `syn` | 2.0.119 / 3.0.10 | Build-time only (both) | 3.0: most proc-macros (`serde_derive`, `tokio-macros`, `futures-macro`, `tracing-attributes`, …); 2.0: `zerocopy-derive` ← `zerocopy` ← `ppv-lite86 0.2` ← `rand_chacha` ← `rand 0.9` ← `tungstenite` ← axum/ws. Proc-macros never enter the binary; cost is compile time/disk only |
| `rand` / `rand_core` | 0.9.5 / 0.10.5 (core 0.10.1) | 0.9 yes; 0.10 no | 0.10 via `quinn-proto` (http3 off); `cpufeatures 0.3.2` + `getrandom 0.4` ride along lock-only |
| `cpufeatures` | 0.2.17 / 0.3.2 | 0.2 yes; 0.3 no | 0.2: `sha1` (tungstenite handshake) + `sha2` (r19); 0.3: `chacha20` ← rand 0.10 (lock-only) |
| `windows-sys` | 0.52.0 / 0.61.2 | Neither (linux) | 0.52: `ring`; 0.61: `mio`/`tokio`/`socket2`. Target-exclusive; unavoidable upstream split |
| `r-efi` | 5.3.0 / 7.2.0 | Neither (linux) | wasi-target only, via getrandom 0.3 / 0.4 respectively |

`cargo tree --duplicates` on the host reports only the `base64` and
`getrandom` pairs — consistent with the above once proc-macro
build-edges (`syn`, surfaced by `-e all`/`--target all`) and
off-target lock entries are excluded.

Cost: both host-binary dups are thin wrappers (base64 codec tables,
getrandom OS-random shims). Combined duplicated code after LTO is
almost certainly <50 KB (**estimate**); neither is controllable from
our manifest (pins live in hyper-util/ring/rand). Watch-item only:
they converge when axum/hyper-util and ring/rand ecosystems bump
their base64/getrandom majors.

## 3. Feature weight

Resolved features from `cargo tree -f "{p} features={f}"` (host,
`-e normal`). Verdicts:

### axum `ws` — ESSENTIAL, keep

`WebSocketUpgrade` handlers: client-MCP attach, browser tunnel,
machine link (`routes_misc.rs:5991,6500,10793,10797,12944`);
`extract::ws::{WebSocket, Message, CloseFrame}` in `pty_ws.rs:62,470,2529`
and `tunnel_ws.rs:34`. This is core parity surface (PTY connect is a
primary client path), not decoration. Its unique chain
(`tokio-tungstenite 0.29.0`, `tungstenite 0.29.0`, `sha1 0.10.7`,
`rand 0.9.5`+`getrandom 0.3.4`, `thiserror 2`) is the price of that
surface; removing `ws` removes the sockets. (For scale only: dropping
it would be the second-largest saving available — but it is a
feature deletion, not a trim.)

Other axum defaults currently on (`default = [form, http1, json,
matched-path, original-uri, query, tokio, tower-log, tracing]`):

- **Essential**: `http1` (axum::serve), `json` (`Json<>` extractors,
  ~270 hits), `query` (`Query<>` extractors, 21 hits), `tokio`
  (also implied by `ws`).
- **Unused in src but ≈0 cost**: `form` (0 `Form<>` extractors),
  `matched-path` (0 `MatchedPath`), `original-uri` (0 `OriginalUri`).
  `form`'s deps (`serde_urlencoded`, `form_urlencoded`,
  `serde_path_to_error`) are already required by `query`+`json`, so
  dropping `form` alone saves nothing; `matched-path`/`original-uri`
  are dep-free toggles; `tower-log`/`tracing` are flag-only (tower/log
  gate, axum-core spans). An explicit-features rewrite
  (`default-features = false`, `[http1, json, query, tokio, ws]`)
  is a compile-time-only change with small breakage risk — see §6-R3.
- `macros` is correctly **off** (no `axum-macros` in graph; routes are
  hand-written).

### reqwest `[json, stream, rustls-tls]` — all essential, keep

- `rustls-tls` → `__rustls`+`__rustls-ring`+`webpki-roots`:
  `rustls 0.23.49`, `ring 0.17.14`, `rustls-webpki 0.103.17`,
  `hyper-rustls`, `tokio-rustls`, `webpki-roots 1.0.12`,
  `untrusted`, `zeroize`, `subtle`, `once_cell`, `getrandom 0.2`.
  Required: provider calls are HTTPS (188 `https://` literals in
  `src/`, incl. models.dev/OpenRouter/Anthropic/Google endpoints).
  The manifest already does the lean thing — `default-features =
  false` keeps native-tls/openssl, `h2` (absent from host graph),
  `system-proxy`, `charset`, gzip/brotli/deflate/zstd decompression,
  `cookies`, `socks`, `blocking`, and `http3`/quinn (lock-only) out.
  Switching `rustls-tls-webpki-roots` → `rustls-tls-native-roots`
  would trade the embedded root store (`webpki-roots` source-table
  file `src/lib.rs` = 363 KiB; embedded cost order 150–350 KB,
  **estimate**) for runtime OS-cert loading (`rustls-native-certs`)
  and a cert-less-container failure mode. Not recommended for a
  single-binary server; flagged only as the largest *data* item we
  control.
- `json`: essential — `.json(&body)` sends and `.json::<Value>()`
  receives across all three providers (18 sites).
- `stream`: essential — `response.bytes_stream()` at 8 SSE sites
  (`go.rs:1155-1157`, `openrouter.rs:666-668`, `config_provider.rs:1874-1877`).
  Side effect: reqwest `stream` enables `tokio/fs` graph-wide (see
  tokio below).

### tokio `[rt-multi-thread, macros, net, time, sync, io-util, fs]`

- `rt-multi-thread`: `#[tokio::main]` default flavour (`main.rs:2009`);
  load-bearing (blocking shell/tool work via `spawn_blocking`).
- `macros`: `#[tokio::main]`, `#[tokio::test]` in `src/` unit tests.
- `net`: `TcpListener::bind` (`main.rs:2220`), oauth callback
  listener/stream (`oauth_callback.rs:34`). Also enabled by
  `axum/tokio` anyway.
- `time`: `timeout`/`sleep` in catalog refresh, shell capture, PTY.
- `sync`: `broadcast`/`mpsc`/`oneshot` (events, space, pty, oauth).
- `io-util`: **one** src use — `oauth_callback.rs:33`
  `AsyncReadExt, AsyncWriteExt`. But reqwest `__tls` enables
  `tokio/io-util`, so the feature is union-enabled regardless;
  deleting it from our manifest changes the graph by **0 crates**.
- `fs`: **one** src use — `go.rs:955` `tokio::fs::read(audio_path)`
  in `transcribe()`. Reqwest `stream` enables `tokio/fs`, so again
  union-enabled; deleting from our manifest = 0 effect. (Rewriting
  that one call to `std::fs::read`+`spawn_blocking` would be churn
  for no size gain.)

### Remaining feature notes

- `serde/derive`: essential (`types.rs` derives; `catalog.rs` uses
  `serde::de` traits directly).
- `serde_json` resolved features are `default,raw_value,std`.
  `raw_value` is **not our choice**: axum's dep spec enables
  `serde_json = { features = ["raw_value"] }` unconditionally.
  `RawValue` has 0 hits in `src/` but axum's `Json` extractor uses
  it internally. No lever from our manifest. `preserve_order` is off
  (good: deterministic key order, no indexmap).
- `futures-util` default = `[std, async-await, async-await-macro]`.
  The macro half (`pin_mut!`/`select!`/`join!` from `futures_util`)
  has **0 hits** in src (we use `tokio::select!`); it pulls the
  `futures-macro` **proc-macro** (build-time only, 0 binary bytes).
  Trim candidate §6-R2. `slab` arrives via `std`→`alloc` and is
  genuinely used by futures internals.
- `tracing-subscriber` default = `[smallvec, fmt, ansi, tracing-log,
  std]` + `env-filter`. `env-filter` pulls `matchers 0.2.0` +
  `regex-automata 0.4.19` (sole parent chain verified:
  `cargo tree -i regex-automata` → only matchers/tracing-subscriber)
  + `once_cell`/`thread_local` (also in default/registry).
  `regex-automata` source tree = 2,624 KiB. This is the one place a
  feature gate actually gates whole crates we link.
- `rusqlite/bundled`: compiles the SQLite amalgamation
  (`sqlite3.c` = 9,567 KiB source in `libsqlite3-sys 0.41.0`,
  features incl. `bundled, cc, modern_sqlite`). This is the largest
  single component inside the 10.38 MB binary (order ~1 MB compiled;
  **estimate** — no attribution run possible under no-builds).
  Dropping `bundled` for system libsqlite3 would shrink the binary
  but break the standalone-binary property (runtime `.so`, version
  skew across distros). Keep.
- `tracing` default `[attributes, log, std]`: `log` bridges the
  `log` crate pulled by hyper/tungstenite; keep.
- `hmac` (no features) / `sha2` default `[std]` (via `digest/std`):
  a `default-features = false` sha2 trial is conceivable but the
  digest stack is `alloc`-based anyway; expected saving ≈0, risk of
  trait-impl breakage. Skip.

Background weight we cannot toggle: `url 2.5.9` → `idna_adapter` →
ICU4X data crates (`icu_properties_data` source 1,586 KiB,
`icu_normalizer_data` 414 KiB; MSRV 1.88, §4) arrive via reqwest.
Order a few hundred KB embedded (**estimate**). The only lever is
replacing reqwest — disproportionate.

## 4. MSRV 1.89 compatibility

`Cargo.toml:5` declares `rust-version = "1.89"`, edition 2024
(edition 2024 itself needs ≥1.85).

Method: for every locked registry package, read `rust-version` from
its cached manifest (`$CARGO_HOME/registry/src/index.crates.io-*/<crate>-<ver>/Cargo.toml`).
All 190 registry crates were cached, so the sweep is exhaustive over
*declared* values:

- **155 declare a `rust-version`; 35 declare none; 0 declare >1.89.**
- Exactly one crate sits on the bound: **`rusqlite 0.44.0` →
  1.89.0** (edition 2024). It alone sets our MSRV. Next below:
  `libsqlite3-sys 0.41.0` 1.88; `icu_* 2.4.0` (via idna_adapter) 1.88;
  `tokio 1.54.2`/`tokio-util`, `rand 0.10`, `quinn-proto` 1.85.
- Direct-dep declared MSRVs: axum 1.80, tokio 1.85, serde/serde_json/
  futures-util 1.71, reqwest 1.64.0, tracing(-subscriber) 1.65.0,
  anyhow 1.68, bytes 1.57, rusqlite 1.89.0, **hmac/sha2 unset**.

### hmac 0.12.1 / sha2 0.10.9 (added r19)

Neither manifest has a `rust-version` field; both are edition 2018,
as are their RustCrypto neighbours (`digest 0.10.7`,
`crypto-common 0.1.7`, `block-buffer 0.10.4`, `cpufeatures 0.2.17` —
all unset). These crates predate the `rust-version` metadata
convention (stabilised in Cargo ~1.56/1.65-era practice).

Honest assessment: **low risk, unverified.** Indirect evidence is
strong (2018 edition ⇒ nothing in the manifest requires post-2018
language; the whole stack is 2022-vintage and widely built on old
toolchains), but a manifest cannot prove 1.89 compatibility, and
building here used rustc 1.100. The same caveat covers all 35 unset
crates (appendix). Closing this properly needs one build under a
1.89 toolchain exercising the pairing/ticket paths — a main-session/
CI task, not doable under this round's no-builds memory.

### Implications

- **Zero MSRV headroom.** Any `cargo update` touching rusqlite /
  libsqlite3-sys / icu_* must check the new `rust-version ≤ 1.89`
  *before* merging, or bump our declared MSRV deliberately.
- Recommend (not done here): a CI `cargo +1.89 check` (or metadata
  lint over the lock) so MSRV regressions surface in PRs rather than
  at release.

## 5. Advisories — offline limits (read this before quoting)

**This section is not a `cargo audit` result.** Constraints honoured:
no registry/network queries beyond the lockfile. Facts:

- `cargo-audit` and `cargo-deny` are **not installed**
  (`$CARGO_HOME/bin` contains no audit/deny binary), and there is
  **no advisory DB** under `$CARGO_HOME` (`/home/user/.local/share/cargo`).
  A genuine audit requires fetching the RustSec DB — out of scope here.
- What was done instead: locked versions eyeballed against
  *pre-2026 historical* RUSTSEC advisories I can state with
  confidence. All of the following are "not applicable at locked
  versions" — and none of this covers 2025–2026 advisories, which are
  outside reliable offline knowledge:

  | Area | Historical advisory shape | Locked version | Applicability |
  |---|---|---|---|
  | `url` parser (CVE-2022-21658 family) | fixed in 2.2.2 | 2.5.9 | Not applicable |
  | `smallvec` double-panic (RUSTSEC-2021-0003) | ≤1.6.0 | 1.16.6 | Not applicable |
  | `regex`/`regex-automata` ReDoS family | 2022-era, ≤1.5.4 line | automata 0.4.19 (via matchers) | Not applicable at this version line (stated from version-line knowledge, unverified against DB) |
  | `h2` CONTINUATION-flood family | affects h2 crate | **absent** (reqwest http2 off, confirmed in host tree) | Not applicable |
  | openssl/native-tls CVE family | affects openssl stack | **absent** (rustls chosen) | Not applicable |
  | `ring` / `rustls-webpki` | 2025-era webpki/ring advisories recalled only vaguely | ring 0.17.14, webpki 0.103.17 | **Unverified** — must-check with real DB |
  | `quinn-proto` | — | 0.11.19 in lock | Not compiled (reqwest http3 off); lock-only |

- Version recency (late-2026 lock: reqwest 0.12.28, hyper 1.13.1,
  tokio 1.54.2, axum 0.8.9) lowers prior probability of known-bad
  versions but **proves nothing**. Absence of findings above must
  never be quoted as "no advisories".

Owed actions (main session / CI, needs network fetch of the DB):

```sh
cargo audit            # or: cargo deny check advisories
```

Run it before the next release build and surface output in the PR.
Re-run after any `cargo update`.

## 6. Recommendations (ranked; nothing edited)

Binary-size figures are **estimates** (no build/`cargo bloat`
attribution permitted this round; release profile is LTO+strip, so
unused-code eliminations ≈0). Order-of-magnitude basis: registry
source/data sizes quoted in §3 and the 10,381,688 B baseline.

| # | Change | Expected effect | Risk / cost |
|---|---|---|---|
| R1 | `tracing-subscriber`: drop `env-filter` (keep default `fmt`); set level via `fmt().with_max_level(...)` or a trivial level-name parse. Removes `regex-automata 0.4.19` + `matchers 0.2.0` from the graph (verified sole-parent chain). | **Only real crate-level saving available.** Est. 50–300 KB (<3% of binary), low confidence — measure with a build A/B before quoting. | Loses `RUST_LOG` per-target filtering (`main.rs:2012`). Currently undocumented (0 mentions in README/STARTUP/scripts; grep verified) but it is the conventional ops knob. Decide deliberately, document either way. |
| R2 | `futures-util`: `default-features = false, features = ["std", "async-await"]` (drop `async-await-macro`). | ≈0 binary bytes (drops `futures-macro` proc-macro only); small compile-time gain. | Needs a build to confirm `StreamExt`/`boxed`/`join` still resolve — cannot be verified under no-builds; `cargo tree` in a scratch copy can pre-verify the graph. Low value; do only alongside a build-verified change. |
| R3 | `axum`: `default-features = false, features = ["http1", "json", "query", "tokio", "ws"]` (drop `form`, `matched-path`, `original-uri`, `tower-log`, `tracing`). | ≈0 binary bytes (form's deps remain via query/json; the rest are flag-only). Compile-time only. | Small behaviour risk: `matched-path`/`tracing` gates also affect axum-core internals (matched-path extension, spans), which middleware could read via `request.extensions()` (0 current uses found). Low value, nonzero risk — optional. |
| R4 | **Do not touch**: `axum/ws`, reqwest `[json, stream, rustls-tls]`, `rusqlite/bundled`, tokio `[rt-multi-thread, net, time, sync, macros]`, `serde/derive`, `hmac`+`sha2`. Each has load-bearing src evidence (§1, §3). | — | Removing any of these is a feature deletion (sockets, HTTPS, persistence, auth signing), not a trim. |
| R5 | **No dep removals.** `bytes` (type-name only) and `anyhow` churn save ≈0/tens of KB for large diffs. Tokio `fs`/`io-util` removal from our manifest is graph-neutral (union-enabled by reqwest `stream`/`__tls`). `serde_json/raw_value` is not ours to remove (axum dep spec). | 0 | Churn without payoff. |
| R6 | Process: (a) run `cargo audit` with fetched DB before release (§5); (b) gate updates on `rust-version ≤ 1.89` — rusqlite pins MSRV (§4); (c) add a 1.89-toolchain check job, which also closes the hmac/sha2 unset-MSRV question empirically; (d) re-run this audit after any axum/reqwest/rusqlite major bump. Watch duplicates: `base64` (hyper-util 0.23 vs axum/reqwest 0.22) and `getrandom` (ring 0.2 vs rand 0.3) converge upstream eventually. | — | — |

Size context for any future trim discussion (largest linked weights,
all estimates): bundled SQLite amalgamation (order ~1 MB compiled),
rustls+ring cryptographic code, ICU data via `url`/`idna_adapter`
(reqwest-internal, no lever), `webpki-roots` embedded store
(order 150–350 KB; native-roots swap trades it for runtime cert
loading — not recommended), then `regex-automata` (R1, the only
removable one), then the axum-ws tungstenite stack (load-bearing).

## Appendix — method artefacts & unverified items

- Commands run (all `--locked --offline`, no compilation):
  `cargo tree -e normal`, `-e all`, `--target all`,
  `--duplicates`, `-i <crate>@<ver>`, `-f "{p} features={f}"`;
  lockfile parsed with `tomllib` (191 packages, source fields);
  `rust-version`/edition/`[features]` read from cached registry
  manifests; src/ grep per direct crate and per feature
  (`WebSocketUpgrade`, `bytes_stream()`, `.json(`, `tokio::fs`,
  `MatchedPath`, `OriginalUri`, `RawValue`, `futures_util` macros,
  `Hmac`/`Sha256`, `RUST_LOG` in docs/scripts).
- 35 locked crates declare **no** `rust-version` (complete list from
  the sweep): block-buffer 0.10.4, cfg_aliases 0.2.2, cpufeatures
  0.2.17, crypto-common 0.1.7, digest 0.10.7, fallible-iterator
  0.3.0, fallible-streaming-iterator 0.1.9, generic-array 0.14.7,
  getrandom 0.2.17, hmac 0.12.1, httparse 1.10.1, ipnet 2.12.3,
  lazy_static 1.5.1, lru-slab 0.1.3, matchers 0.2.0, matchit 0.8.4,
  mime 0.3.18, serde_urlencoded 0.7.1, sha1 0.10.7, sha2 0.10.9,
  smallvec 1.16.6, stable_deref_trait 1.2.1, subtle 2.6.1,
  sync_wrapper 1.0.3, tinyvec 1.13.3, tower-layer 0.3.3,
  tower-service 0.3.3, try-lock 0.2.5, untrusted 0.9.0, vcpkg
  0.2.15, version_check 0.9.5, want 0.3.2,
  wasi 0.11.1+wasi-snapshot-preview1, wasm-streams 0.4.2,
  zerocopy-derive 0.8.66. (The wasi/wasm-streams pair is
  reqwest-`stream` wasm-only material, not in the linux graph;
  zerocopy-derive is build-time only.) All are
  edition-2018-era manifests; none *declares* >1.89, but
  declaration absence ≠ proof (see §4).
- Not run (per no-builds memory): `cargo build/check/test`,
  `cargo audit` (no binary/DB), `cargo bloat`/`cargo deny`, any
  1.89-toolchain verification. All size figures marked *estimate*
  need a build A/B to firm up.
- Licence column: from each crate's manifest `license` field;
  SPDX pairs shown as `MIT/Apache-2.0` shorthand.

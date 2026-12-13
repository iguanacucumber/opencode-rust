# R42 — Iroh transport re-evaluation

Scope: measurement + API-fit only. No repo dependency added. All cargo
ran via `flock /tmp/opencode/cargo.lock` with `CARGO_BUILD_JOBS=2` and
`nice`. Scratch crates (with logs) live under `/tmp/opencode/r42-iroh/`:
`empty/`, `iroh-min/`, `quinn-min/`, `repo-copy/` (a `git archive HEAD`
copy patched scratch-only), plus `check189-*.log`, `build189-iroh.log`,
`repo-copy-clean.log`. Repo HEAD at measurement start: `a29c5a5`
(docs-only delta over `0db4ea4`: 1 file, 112 insertions — verified with
`git diff 0db4ea4..HEAD`). The repo working tree acquired unrelated
parallel-round edits during the session; every repo-lock number below
is anchored to `HEAD:Cargo.lock`, and the repo binary reference is the
given 11,723,512 B (`0db4ea4` release, also the size of
`target/release/opencode-rust` when checked).

**Verdict: wait-for-MSRV-bump.** Not adopt-now, not reject. The
transport works and fits the upstream API almost 1:1 (loopback probe
below), and one prior blocker has evaporated empirically — iroh 1.7.0
*does* compile and run under rustc 1.89.0 despite declaring
`rust-version = "1.91"`. What remains is a policy/cost decision, not a
technical impossibility: adopting iroh means either bumping the
declared MSRV 1.89 → 1.91 everywhere, or shipping a configuration the
dependency itself declares unsupported. The measured price on the
default binary's replacement is **+7,975,768 B (+68.03%)** with
*minimal* iroh features (a lower bound), **+192 lockfile packages**,
and a second reqwest/crypto stack. Flip conditions are in §5.

## 1. Toolchain facts

Host (this machine, 2026-12-13):

| Tool | Version |
|---|---|
| `rustc` / `cargo` (system, `/usr/bin`) | **1.100.0** (0ef1bc386 2026-11-09), `x86_64-unknown-linux-gnu` |
| rustup | 1.29.3; no toolchain installed at start (system toolchain in use) |
| CPU / RAM | AMD Ryzen 7 7840HS, `nproc` 16, 27 GiB (18 GiB used at start) |

Repo MSRV sources at `a29c5a5` — all agree on **1.89**:

| Source | Location |
|---|---|
| `Cargo.toml:5` | `rust-version = "1.89"` |
| `README.md:7` | badge `Rust-1.89%2B` |
| `README.md:26` | "Requires Rust **1.89+**" |
| `.github/workflows/official-tests.yml:64,71-74` | comment "mirrors the MSRV declared in Cargo.toml (rust-version = "1.89")"; job installs `toolchain: 1.89.0` with `CARGO_BUILD_JOBS: "2"` |
| `scripts/package-release.sh:235` | "Requires Rust 1.89+ only if rebuilding from source" |
| `README.md:145` | `cargo test --locked # (MSRV 1.89 in CI)` |

Stale mentions of 1.85 exist (`docs/REVIEW.md:9`, `docs/agents/rust.md:4`);
they predate the 1.89 declaration and are not sources. iroh's latest
release on the sparse index today is **1.7.0** (2026-12-10), i.e. no
newer release since the r17 measurement three days ago. Its index
entry (and its vendored `Cargo.toml`) declare `rust_version = "1.91"`;
every 1.x release from `1.0.0-rc.0` through `1.7.0` declares 1.91. The
last 1.89-declaring iroh line is pre-1.0: `0.98.2` (`rust_version =
1.89` in the index; see §4).

## 2. Size / build / lock measurements

Method: every crate uses the repo release profile verbatim
(`opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`,
`strip = true`, `Cargo.toml:54-59`), edition 2024, `rust-version =
"1.89"`. Clean builds at `CARGO_BUILD_JOBS=2`. "Delta attributed to
iroh" for standalone crates = size minus the same-crate tokio-only
binary (`r42-tokio-empty`, 444,016 B), which isolates tokio from iroh.
The repo-copy build uses the identical recipe r17 used (archive of
HEAD + reachable endpoint smoke hook in `src/r42_iroh_smoke.rs`,
env-gated by `R42_IROH_SMOKE=1`, + `iroh = "=1.7.0"`,
`default-features = false`, features `["tls-ring"]` — the same minimal
feature set as r17), so its delta against the reference binary is the
direct projected cost on the current tree.

| Build | Binary size | Clean build (jobs=2) |
|---|---:|---:|
| `r42-empty` (no deps, hello-world) | 290,800 B | 1.88 s (cargo) |
| `r42-tokio-empty` (tokio 1.54.2 only) | 444,016 B | — (built in the iroh-min invocation) |
| `r42-iroh-min` (tokio + iroh **=1.7.0**, minimal features; endpoint bind + self-dial + 900-message bi-stream) | **7,553,896 B** | **148 s wall / 2m27s cargo** |
| `r42-iroh-min` rebuilt under rustc **1.89.0** | **7,553,896 B** (sha256 *identical*: `078533cc…edb5c54`) | 136 s wall / 2m16s cargo |
| `r42-quinn-min` (tokio + quinn =0.11.12, runtime-tokio + rustls-ring, + rustls 0.23 + rcgen =0.14.12; see §4) | **2,371,432 B** | **28.18 s cargo / 29 s wall** |
| repo copy + iroh (minimal features, smoke hook) vs reference 11,723,512 B | **19,699,280 B** (sha256 `b263133d…1371f8`; reproduced byte-size-identical on a second clean build) | **250 s wall / 4m10s cargo** (baseline repo clean build not re-measured this round) |

Deltas (exact):

- Standalone iroh attribution: 7,553,896 − 444,016 = **+7,109,880 B**
  over tokio-only (+7,263,096 B over the no-deps empty binary; tokio
  itself accounts for 444,016 − 290,800 = 153,216 B).
- Direct repo-copy delta: 19,699,280 − 11,723,512 = **+7,975,768 B =
  +68.03%** (18.79 MiB vs 11.18 MiB). This is the number to quote. It
  is a *lower bound* for a production configuration: minimal features
  omit iroh defaults (`metrics`, `portmapper`, `tls-ring-ml-kem`);
  r17's identical-recipe measurement on the then-9,965,816 B tree was
  +7,813,848 B (+78%) — the absolute cost is stable (+7.8 MB → +8.0 MB),
  the percentage fell only because the base binary grew.
- The naive additive projection from standalone numbers
  (11,723,512 + 7,109,880 = 18,833,392 B) *understates* the direct
  measurement by 865,888 B — repo-context unification pulls in
  slightly more reachable iroh code than the standalone probe. Quote
  the direct 19,699,280 B.
- quinn attribution: 2,371,432 − 444,016 = **+1,927,416 B**, i.e.
  27.1% of the standalone iroh delta. Naive additive repo projection
  (not directly measured on the repo): 13,650,928 B (+16.44%).

Lockfile cost (package `(name, version)` pairs, all platforms, as
cargo resolves them):

| Lock | Pairs | vs HEAD (235) |
|---|---:|---:|
| HEAD repo | 235 | — |
| repo copy + iroh (cargo: "Locking 192 packages…") | 427 | **+192, −0** |
| standalone iroh-min | 353 | union with HEAD = 428 (+193) |
| standalone quinn-min | 101 | union with HEAD = 260 (+25) |

Notable duplicates the +192 drags in beside the repo's current pins:
`reqwest 0.13.5` beside repo `reqwest 0.12.28`; `ed25519-dalek 3.0.0`
beside the exact-pinned `=2.2.0` (`Cargo.toml:37`, whose comment pins
the measured snow/ed25519 stack); `curve25519-dalek 5.1.0` beside
`4.1.3`; `sha2 0.11.3` beside `0.10.9`; `aes-gcm 0.11.1` beside snow's
`0.10.3`. Shared-with-repo at identical versions: tokio 1.54.2,
rustls 0.23.49, bytes 1.12.2. The QUIC stack is `noq` 1.7.0
(`noq-proto`, `noq-udp`), iroh's quinn fork — not `quinn` (r17 §7,
still true).

### The MSRV finding (prior verdict correction)

Prior rounds (r17 §7, r23 §1) recorded "iroh 1.7 MSRV 1.91 vs declared
1.89" as a cost, phrased in the r36 brief as "MSRV 1.89→1.91,
rejected". Measured this round, that is a *declaration* mismatch, not
a build block:

- Census of the resolved iroh-min closure (353 pairs): exactly **7**
  packages declare `rust-version = "1.91"` — `iroh`, `iroh-base`,
  `iroh-dns`, `iroh-relay` (all 1.7.0), `n0-dns-resolver 0.1.2`,
  `n0-watcher 1.0.1`, `netwatch 0.20.3`. Every other package is
  ≤1.89 or undeclared. (The 1.100 resolver announced it was "Locking
  352 packages to highest Rust 1.89 compatible versions" and still
  kept the exact-pinned `=1.7.0` stack; it downgraded e.g.
  `generator` away from the 1.95-requiring 0.8.13.)
- Installed rustup toolchains **1.89.0** and **1.91.0** (both exist;
  1.91.0 = f8297e351 2025-10-28). Under `rustup run 1.89.0`:
  `cargo check` on iroh-min **passed** (29 s, exit 0, zero warnings —
  logs in scratch), a full release build **passed and ran**
  (136 s, `R42_IROH_MIN_OK`), and the resulting binary is
  byte-identical (sha256) to the 1.100 build. `cargo check` on
  quinn-min under 1.89.0 also passed. Cargo 1.89 does not refuse
  dependencies whose declared `rust-version` exceeds the active
  toolchain when the code compiles; the resolver-fallback machinery,
  not a hard gate, is what enforces MSRV hygiene.
- Caveat, and it matters: "compiles on 1.89 today" ≠ "supported on
  1.89". iroh declares 1.91, so upstream tests only ≥1.91; any future
  1.7.x/1.8.x patch may use >1.89 std APIs and break an 1.89 build
  with no notice. Keeping `rust-version = "1.89"` while depending on
  iroh 1.7 ships an officially unsupported configuration. The honest
  adoption paths are (a) bump the declared MSRV to 1.91 (checklist in
  §5; the CI target `1.91.0` exists), or (b) keep 1.89 declared with
  an exact `=1.7.0` pin and a comment recording this round's empirical
  result — viable, fragile, and a maintainer's explicit choice.

## 3. API fit against `machine-iroh.test.ts`

Upstream needs (read at `/tmp/opencode/upstream`,
`packages/server/test/machine-iroh.test.ts` 618 lines +
`packages/core/src/machine/iroh.ts` 223 lines, `@number0/iroh` 1.2.0
binding): lazy endpoint lifecycle with relay modes, dial by home key,
one bi-stream carrying the 2-byte carrier, path reporting for status,
refuse/off admission, flush-before-close(1008) ordering. Mapping to
iroh **1.7.0** Rust (verified in the vendored crate source and by the
probe; r17 §3's table re-verified, no renamed-away items found):

| Upstream (JS binding / `iroh.ts`) | iroh 1.7.0 Rust | Fit |
|---|---|---|
| `Endpoint.builder()` + `applyMinimal()` (+ `bindAddr("127.0.0.1:0")` offline) | `Endpoint::builder(presets::Minimal).bind_addr("127.0.0.1:0")` — note: current API takes the preset as the `builder()` argument; there is no argument-less `builder()` | exact (probe) |
| `applyN0()` / `applyN0DisableRelay()` | `presets::N0` / `presets::N0DisableRelay` (N0 = pkarr publisher+resolver, DNS lookup, default relays; *DisableRelay = same lookup, `RelayMode::Disabled`) | exact |
| `builder.relayMode(RelayMode.customFromUrls(urls))` (throws sync on bad URL → test 11 fallback) | `RelayMode::custom(urls: impl IntoIterator<Item = RelayUrl>)`; each string must first parse as `RelayUrl` (fallible) | exact, error point moves to parse time — the WS-only fallback maps to parse-Err → don't append iroh reach. Ordering caveat identical: preset first, then `.relay_mode(custom)` (`iroh.ts:103-106`) |
| `builder.secretKey(seed32)` | `.secret_key(SecretKey::from_bytes(&seed32))`; endpoint id = public half | exact — and free: the repo's persisted home seed (`src/machine.rs:480 home_seed_for_db`, `src/machine_noise.rs:302 Identity::from_seed`) already exists. Verified byte-for-byte: iroh `EndpointId` for seed `[7u8; 32]` in the probe (`ea4a6c63…446d22c`) equals the standard Ed25519 public key of that seed (computed independently), so `SecretKey::from_bytes(&home_seed).public()` == the join `home` with zero new identity design |
| `builder.alpns([ALPN])`, `endpoint.connect(addr, ALPN)` | `.alpns(vec![b"opencode-link/1".to_vec()])`; `connect(addr, b"opencode-link/1")` | exact |
| `new EndpointAddr(id, null, boundSockets)`; production dial by key | `EndpointAddr::new(id).with_ip_addr(sock)` / `.with_addrs(...)`; `connect` takes `impl Into<EndpointAddr>` (`From<EndpointId>` exists), so connect-by-id alone works when the dialing endpoint has lookup+relay configured (N0 preset) | exact both ways (probe used the bound-sockets form, mirroring `workerEndpoint` test glue) |
| `acceptNext()` → `incoming.accept().connect()` / `.refuse()` | `endpoint.accept().await -> Option<Incoming>`; `incoming.await -> Result<Connection>` (IntoFuture) or `incoming.accept()`; `incoming.refuse()` | exact |
| `connection.openBi()` / `acceptBi()`, `send.writeAll`, `send.finish()`, `send.stopped()`, `recv.read(n)` | `open_bi()` / `accept_bi()`, `SendStream::{write_all, finish, stopped}`, `RecvStream::{read, read_to_end}` (also tokio AsyncRead/Write) | exact (probe) |
| `connection.close(1008n, [])`, `closed()` contains "1008" | `connection.close(1008u32.into(), &[])`; `closed().await` | exact (r17 probe; same API in 1.7) |
| `connection.paths()` → `{isSelected, isRelay, rttMs}` for status `describe` | `connection.paths().iter()` → `Path::{is_selected(), is_relay(), is_ip(), rtt() -> Duration, remote_addr()}`; convert Duration → ms | exact; probe printed `selected=true relay=false ip=true rtt=379–443µs` (one run also showed a second, unselected IPv6 path — the upstream selected-else-direct-else-lowest-rtt fallback logic is needed and implementable) |
| `endpoint.close()`, scope-close lifecycle | `endpoint.close().await`; `accept()` then yields `None` | exact; needs an async `OnceCell<Endpoint>` in AppState + shutdown wiring (AppState is built synchronously today) |
| `listen` policy: 32-handshake semaphore, 10 s accept+stream deadline, 60 s send stall → drop, 5 s flush (finish+stopped) before close, per-connection `admit` (machines flag re-read) | tokio `Semaphore`/`timeout` around `accept`/`accept_bi`/`write_all`; `Incoming::refuse()`; repo tokio features already include `sync`+`time`. `Builder::transport_config(QuicTransportConfig)` exists for idle-timeout/stream limits if the defaults (which upstream relies on: 5 s keep-alive / 30 s idle, `iroh.ts:13-14`) need pinning | implementable, no API gaps found |

### Carrier codec over QUIC: stream yes, datagram no

`src/machine_carrier.rs` (2-byte BE length + payload, max payload
65,535; `HEADER_LEN` at HEAD :63) is a *byte-stream*
codec: its decoder tolerates arbitrary split/coalesce. The probe
proved the fit over real QUIC: 900 × 70-byte framed messages
(64,800 B) in one `write_all` arrived intact and in-order, in
**4–11 reads depending on the run** (three runs: 11, 4, 5) — i.e.
QUIC read boundaries are nondeterministic and the existing
`FrameDecoder` reassembly is exactly the required layer. The serving
end (`MachineLinkResponder::handle_carrier_message(&[u8])`,
`src/tunnel_ws.rs:3422` at HEAD) is already transport-agnostic per carrier
message, so an iroh serve loop is: read chunks → `FrameDecoder::push`
→ `handle_carrier_message` per message → one framed `write_all` per
reply (upstream's send shape, `iroh.ts:198-209`). The flush ordering
test 8 pins (finish + await `stopped()` before `close(1008)`) is
available and was required in the quinn probe too (§4).

Datagrams are the wrong surface, quantified: `Connection::
max_datagram_size()` returned `Some(1162)` on the loopback probe.
QUIC datagrams are unreliable, unordered, and MTU-capped (~1.1 KiB
here; the API returns `Option<usize>`, `None` when unsupported),
while the carrier must transport Frames pieces up to 65,518 bytes
(`MAX_FRAMES_PIECE_LEN`) in order, without loss, under a 64 KiB read
chunk (`iroh.ts:18`). Upstream uses bi-streams exclusively; a Rust
port should too. (Datagrams in iroh 1.7 remain available via
`send_datagram`/`receive_datagram` for future non-Link uses; nothing
in `machine-iroh.test.ts` needs them.)

### What still remains (unchanged in kind, smaller than r17's estimate)

Since r17, the Noise/Identity/Frames-over-WS stack, the carrier
codec, the persisted home seed, and leg-12 validation have landed
(r30–r32; `docs/r36-final-assessment.md` §1 row 8 / §4 gap 3). The
remaining transport slice is: endpoint lifecycle module
(bind-once-lazily, admit + semaphore + deadlines + flush, `describe`
from `paths()`), the carrier adapter above, `machine_add` appending
`{type:"iroh", relays?}` after caller URLs with the
validate→maybe-bind→append→length-recheck ordering (`machine-iroh
.test.ts:334-356`; currently `src/routes_misc.rs:13239 machine_add`
builds the join from caller reach only, :13296 at HEAD), relay URL *parsing*
(`RelayUrl`) fed by `experimental.machine_relays` with WS-only
fallback on error (legs 10–11), a Rust fake-worker/dial fixture for
legs 3–5/8, and config-seam unit tests in place of leg 9's
recording-binding call-order assertions (a JS injection artifact with
no literal Rust counterpart — the Rust equivalent asserts the
preset/relay-mode *decision*, not builder call order; likewise
leg 6's `loads` counter maps to "no endpoint bound yet", since Rust
libraries load at process start). Leg 12's strict relay-URL schema
(https-only, port/label rules; `machine-iroh.test.ts:556-618`) is
still only partially mirrored by `machine_carrier.rs`'s minimal
absolute-URL check — independent of iroh, but note `RelayUrl` parsing
is *stricter* in other ways (scheme set), so the two validations must
be sequenced deliberately, not conflated.

## 4. Alternatives measured / considered

**quinn alone (+ custom glue)** — measured above: 2,371,432 B
(+1,927,416 B over tokio-only, 27.1% of iroh's standalone delta),
clean build 28 s at jobs=2, lock union +25 pairs (the new names are
the rcgen cert-generation chain plus the scratch root; quinn/quinn-proto/quinn-udp names are
already in the repo lock as optional reqwest edges, so certs-external
glue would add ~0 new names). Declared MSRV fits honestly (quinn
0.11.12: rust 1.85; rcgen 0.14.12: 1.88; zero packages in its closure
declare >1.89). The probe (rcgen self-signed "localhost" cert pinned
as the client root, the quinn-example pattern) carried the same
900-message fixture intact; its first run *failed* with
`ConnectionLost(ApplicationClosed(0))` because the server closed
before flushing the reply — fixed by awaiting `send.stopped()` with a
timeout before close, the same ordering upstream test 8 exists to
pin. But quinn provides none of the reason iroh is in upstream:
no dial-by-Ed25519-key (`EndpointId`), no address discovery
(pkarr/DNS), no relay protocol, no NAT traversal/hole punching, no
multi-path selection reporting. Production identity under quinn
means designing cert provisioning from the home seed plus a custom
rustls verifier that pins the peer's public key in place of a DNS
name — all new design, and the discovery/relay half is a
reimplementation of iroh's core. quinn-alone is only coherent if the
product scope shrinks to direct-IP machines with out-of-band address
exchange — which needs a new join/reach field (upstream's join
deliberately carries no address, only `home` + optional `relays`),
i.e. divergence from upstream by design. **Reject quinn-alone for
upstream parity; it measures the floor for "just QUIC", not a
substitute.**

**Pin iroh 0.98.2** (index-observed, not measured): the last release
declaring `rust_version = 1.89`, so it would fit the declared MSRV
without a bump. Rejected without a build: it is pre-1.0 (old
`NodeAddr` API, quinn-based), and wire/relay/dns-pkarr compatibility
with the worker's `@number0/iroh` 1.2.0 binding (which wraps the
iroh 1.x crate line per r17 §3) is unverified and likely divergent.
Pinning a pre-1.0 transport for a security-sensitive link to dodge a
declared-MSRV bump is a worse trade than the bump itself.

**Default iroh features**: not measured; strictly larger than the
minimal-feature numbers above by construction (metrics, portmapper,
post-quantum TLS). Any adoption budgeting should treat +68.03% as
the floor, not the quote.

## 5. Verdict: wait-for-MSRV-bump

Adopt iroh **1.7.0** when, and only when, the maintainer accepts
bumping the declared MSRV **1.89 → 1.91**. Rationale by number:

- **Fit is proven, cost is stable.** Loopback pairing transport works
  (900/900 intact, direct selected path, ~0.4 ms RTT), identity is
  free (existing seed → byte-identical `EndpointId`), and the
  absolute size cost is unchanged from r17 (+7.98 MB now vs +7.81 MB
  then; +68.03% on today's 11,723,512 B base). Nothing about the
  crate got cheaper; the tree grew around it.
- **The MSRV blocker changed kind.** It is no longer "cannot build
  on 1.89" (disproven above: check + release + run all pass on
  1.89.0, byte-identical binary). It is "the dependency declares
  1.91, so a 1.89 declaration would be a support promise upstream
  doesn't make." That is a one-line-policy decision, and it should be
  made deliberately — with the bump — rather than stumbled into by
  resolving `=1.7.0` under a 1.89 declaration.
- **Adopt-now costs land immediately, benefit is staged.** +192 lock
  packages, duplicate reqwest 0.13/crypto stacks, +68% on the
  feature-enabled binary, and ~4m10s clean jobs=2 builds (vs the
  always-paid question of whether the default binary carries iroh at
  all) all arrive with the dependency line; the parity benefit
  arrives only after the endpoint/carrier/invite slice in §3.
  Feature-gating contains the *default* binary cost but not the
  lockfile/audit cost, and the feature-enabled build is then a
  second-class configuration CI must spend minutes on.
- **Reject is too strong.** Unlike r17's situation, the surrounding
  stack (carrier, Noise, Link responder, home seed, validation) has
  landed, so iroh is now the *last* substrate piece for gap 3
  (`docs/r36-final-assessment.md` §4.3), not the first of five.
  Permanent rejection = permanently waiving machine-Iroh parity.

What flips this to **adopt-now**: the maintainer (a) accepts declared
MSRV 1.91, and (b) accepts a ~19.7 MB feature-enabled binary (still
~14× smaller than upstream's 262 MiB bun binary) — or explicitly
chooses the fragile variant: keep 1.89 declared, pin `=1.7.0`, record
§2's empirical 1.89 result in the `Cargo.toml` comment, and accept
that a future iroh patch can break 1.89 without notice. What flips
it to **reject**: a hard size budget (e.g. "single binary ≤12 MB
unconditionally") or a decision to waive §4 gap 3 permanently.

Bump checklist when adopted (each is a 1.89→1.91 site today):
`Cargo.toml:5` `rust-version`; `README.md:7` badge, `:26` requires
line, `:145` comment, and the 10.6 MiB size claims if the feature
becomes default-on; `.github/workflows/official-tests.yml:64,71-74`
(toolchain `1.91.0` — verified to exist); `scripts/package-release.sh:235`.
Then: `iroh = { version = "=1.7.0", default-features = false,
features = ["tls-ring"] }` (exact pin; budget upgrades — iroh renamed
`NodeAddr`→`EndpointAddr` and `quinn`→`noq` within 1.x), endpoint
module per §3 reusing `home_seed_for_db` + `machine_carrier` +
`MachineLinkResponder`, lazy bind on first `machine.add`, and
`machine_iroh_ignored` stays ignored until the loopback pairing legs
(3–5, 8) pass against a Rust fake worker — a transport smoke test
alone does not flip the upstream file (r17 §9, still true).

Reproduction: scratch manifests/logs under `/tmp/opencode/r42-iroh/`
(`empty`, `iroh-min` incl. `target189` 1.89 build, `quinn-min`,
`repo-copy`); rebuild with
`flock /tmp/opencode/cargo.lock env CARGO_BUILD_JOBS=2 nice cargo build --release`
per crate. Not re-measured this round: baseline repo clean-build
time, default-features iroh size, relay-mode (non-loopback) dialing,
cross-version interop with the upstream worker's binding, runtime
RSS with a bound endpoint.

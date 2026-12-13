# R17b — Iroh transport assessment

Round 17b, subagent 6/12. Owns only this file; no code changed.

Upstream read in full: `packages/server/test/machine-iroh.test.ts`
(618 lines), plus the modules it drives: `packages/core/src/machine/iroh.ts`,
`iroh-binding.ts`, `join.ts`, `link.ts`, `frames.ts`, `noise.ts`,
`identity.ts`, `machines.ts`, and `packages/server/src/handlers/machine.ts`
(lines 380–440 and 620–720). Rust read: `src/machine.rs`,
`src/tunnel_ws.rs`, `src/routes_misc.rs` (machine routes), `tests/official_experimental.rs`.
Iroh API checked against `iroh 1.7.0` on docs.rs/crates.io and the vendored
crate source on 2026-12-13; a throwaway probe (under
`/tmp/opencode/iroh-probe`, not in this repo) was built and run on loopback.

**Recommendation: defer the `iroh` dependency. Implement the dependency-free
Iroh carrier framing first. Do not claim machine-Iroh parity.** The reasons
are below; the short version is that Iroh itself works offline, but adding it
buys no passing upstream test until the Noise/Link/Identity/Machines stack
exists, while costing 203 resolved packages when enabled, +7.8 MB of release
binary, an MSRV bump, and new UDP/QUIC surface. An inactive optional dependency
stays out of the default lockfile/build (verified), so feature-gating contains
that cost, but enabling the feature in CI still pays it and the review surface
exists as soon as the dependency is declared.

## 1. What the upstream test actually requires

`machine-iroh.test.ts` has 12 tests, but only two are about the Iroh carrier
in isolation:

| # | Test (line) | What it needs |
|---:|---|---|
| 1 | `reads many Iroh messages intact …` (63–77) | carrier only: 900 messages × 70 bytes, all handed to one `read` |
| 2 | `reassembles an Iroh message split across two reads …` (79–90) | carrier only: one message split after an earlier one |
| 3 | `pairs a worker over Iroh …` (212–265) | endpoint + Link/Noise handshake + pairing + machine file I/O + status |
| 4 | `reports the path … dials again` (267–302) | endpoint + Link + path snapshot / fallback |
| 5 | `refuses an Iroh connection while machines are off` (304–316) | endpoint accept loop + per-connection `admit` |
| 6 | `never imports Iroh while machines are off …` (318–332) | lazy endpoint creation, reach appending |
| 7 | `rejects oversized reach URLs …` (334–356) | join encoding / length guard (route logic) |
| 8 | `finishes the Iroh stream before closing with 1008 …` (358–390) | endpoint + Link handshake + hello refusal + close semantics |
| 9 | `configures Iroh.listen relay modes …` (423–454) | an injectable recording binding, not real Iroh |
| 10 | `wires experimental.machine_relays …` (470–510) | endpoint config + invite reach + relay transfer policy |
| 11 | `catches synchronous RelayMode.customFromUrls throws …` (512–554) | endpoint failure → WS-only invite fallback |
| 12 | `validates experimental.machine_relays and Machine.InviteReach` (556–618) | pure schema validation, no Iroh |

So adding `iroh` unblocks at most the endpoint half of tests 3–8; tests 3, 4
and 8 still fail at `Link.serve`/`Frames`/`Identity`, which do not exist in
this port. Tests 9–11 deliberately replace the native binding with a fake and
therefore cannot be ported literally to a Rust builder API. Tests 10 and 11
also assert `Machines.transferPolicy` chunk sizes (`relayPolicy`: direct
4 MiB, custom relay 256 KiB, public relay 64 KiB); that is machine policy, not
Iroh transport.

### The 900-message fixture is not what it sounds like

`reading([...])` builds a synthetic carrier whose `read` returns the whole
array once and then `[]` (`machine-iroh.test.ts:33–61`). The first test feeds

- 900 messages, each 70 bytes,
- each framed by a 2-byte big-endian length,
- `900 × (70 + 2) = 64,800` bytes in **one** `read` call,
- then calls `carrier.receive` 900 times.

That is “many messages from one coalesced read”: it exercises the carrier's
`held`/`offset`/`end` compaction, not QUIC and not encryption. It also checks
that mutating `received[0]` does not change `received[1]` (each message is a
copy), and that the 901st receive fails `Link.Closed`.

The second test is the actual split-message case: first read
`[00 03 01 02 03 00 04 04]`, second `[05 06 07]`; the carrier yields
`[1,2,3]`, then `[4,5,6,7]` after waiting for the rest.

The first real transfer is in test 3: 200,000 random bytes written and read
through machine files. That path needs `Frames` (Noise ciphertext frames), the
machine driver and the file API; it does not exercise a >65,535-byte carrier
message. The carrier's 2-byte length therefore only has to cover a `Frames`
piece, whose plaintext cap is 65,518 bytes.

## 2. Current Rust state

- `src/tunnel_ws.rs:147–160` — `machine_link_ws` sends nothing on connect and
  then echoes text/binary frames until close. `browser_tunnel_ws` is the same
  echo stub and is unrelated to Iroh. Neither is a `Link.Carrier`; there is no
  Noise, no `StreamWire`, no Iroh. The machine one is useful only for the 101
  upgrade test (`machine_link_ignored` in `tests/official_experimental.rs`).
- `src/machine.rs:93–100` — invite reach accepts only exactly
  `{type:"url", url:string}`; `{type:"iroh"}` is rejected, and tests pin that
  rejection (`src/machine.rs:482–498`, `1004–1007`).
- `src/machine.rs:224–225` — its join payload is
  `{name, reach, expires}`. It is **not** the upstream Join wire and it has no
  `home`/`secret`. The two `is_valid_reach` tests above encode an old
  contract; accepting `{type:"iroh"}` invites means changing them, not just
  adding a transport module.
- `machine_add` in `src/routes_misc.rs` — the actual machine route uses a
  separate static `MACHINES` store (not `MachineStore`) and mints
  `{v:1, home, secret, expires, reach}`. `home` is 32 random bytes generated
  per add, not an Ed25519 public key or a live Iroh endpoint ID.
- The `--- machines: local subset ---` comment above `MachineRecord` in
  `src/routes_misc.rs` still says “No `src/machine.rs` and no AppState machine
  field exist”; that is stale.
- `src/config.rs:2001–2008` — `experimental.machine_relays` is copied through
  as `false` or a string array; Relay URL validation is not implemented.
- `src/main.rs:1` — no `Identity` module, no Ed25519 seed persistence, no
  Noise/frames/machines driver.
- `tests/official_experimental.rs` — `machine_iroh_ignored` panics with “Iroh
  carrier/binding absent”; `machine_link_ignored` checks only the WebSocket
  101.

The duplicated join/store code is a landmine for any transport work: there are
two incompatible join payloads and two machine stores. Iroh needs one canonical
identity and join source.

## 3. Iroh API mapped to Rust 1.7.0 (verified)

Upstream uses `@number0/iroh` 1.2.0, whose Cargo dependency is the iroh crate
at `1.0.0` (semver-compatible with 1.7). The JS binding is a thin napi wrapper
over `iroh::endpoint`, so the Rust API is close to the binding calls.

`NodeAddr` is the old name; current iroh calls it `EndpointAddr` (ID plus a
`BTreeSet<TransportAddr>`). `EndpointId` is an alias for `PublicKey`.

| Upstream binding (`iroh-binding.ts` / `iroh.ts`) | iroh 1.7 Rust |
|---|---|
| `binding.Endpoint.builder()` + `applyMinimal()` | `Endpoint::builder(presets::Minimal)` |
| `applyN0()` | `Endpoint::builder(presets::N0)` (DNS/pkarr lookup + default relays) |
| `applyN0DisableRelay()` | `Endpoint::builder(presets::N0DisableRelay)` |
| `builder.bindAddr("127.0.0.1:0")` | `.bind_addr("127.0.0.1:0")?` |
| `builder.secretKey(seed32)` | `.secret_key(SecretKey::from_bytes(&seed))` |
| `builder.alpns([ALPN])` | `.alpns(vec![ALPN.to_vec()])` |
| `builder.relayMode(mode)` | `.relay_mode(RelayMode::Disabled / Default / Custom(RelayMap))` |
| `RelayMode.customFromUrls(urls)` | parse each `RelayUrl`; `RelayMode::custom(urls)` |
| `builder.bind()` | `.bind().await` |
| `endpoint.acceptNext()` | `endpoint.accept().await -> Option<Incoming>` |
| `incoming.accept()` then `.connect()` | `incoming.await -> Result<Connection, ConnectingError>` (or `Incoming::accept()`) |
| `connection.acceptBi()` | `connection.accept_bi().await -> (SendStream, RecvStream)` |
| `connection.openBi()` | `connection.open_bi().await` |
| `stream.recv.read(n)` | `recv.read(&mut buf).await -> Result<Option<usize>, ReadError>` |
| `stream.send.writeAll(bytes)` | `send.write_all(&bytes).await` |
| `stream.send.finish()` / `stopped()` | `send.finish()?` / `send.stopped().await` |
| `connection.close(1008, [])` | `connection.close(1008u32.into(), &[])` |
| `connection.closed()` | `connection.closed().await -> ConnectionError` |
| `endpoint.boundSockets()` | `endpoint.bound_sockets() -> Vec<SocketAddr>` |
| `new EndpointAddr(id, null, sockets)` | `EndpointAddr::new(id).with_ip_addr(sock)` (or `with_addrs`) |
| `connection.paths()` | `connection.paths()` snapshot; `Path::is_selected()`, `is_relay()`, `is_ip()`, `rtt()` |

Verified facts from the probe:

- `Endpoint::builder(presets::Minimal)` starts from `Builder::empty()`, so it
  has **relay mode disabled and no address lookup**. Minimal adds only the
  crypto provider. This matches upstream's `applyMinimal()` exactly.
- `EndpointAddr` direct addresses work without DNS or a relay.
- `Connection::close(1008)` is visible on the peer as
  `ApplicationClosed(ApplicationClose { error_code: 1008, .. })`; its
  `Display` is `closed by peer: 1008`.
- `finish()` followed by awaiting `stopped()` (bounded by a timeout) lets the
  peer read the final stream data after the connection close; this is the
  behaviour test 8 relies on.
- `Path::rtt()` returns `Duration`, so the status wire must convert to the
  spec's millisecond number (`rttMs` upstream). `Path::is_selected()` is a
  method here, not a field as in the JS binding. The status `describe` should
  take the selected path, else the lowest-RTT direct path before any relayed
  one, and emit `{type:"iroh", route:{path:"direct"|"relayed", rtt}}`; this is
  the redial fallback test 4 exercises.

Relay choice maps directly: `relays === undefined` → `presets::N0`;
`relays === false` or `[]` → `presets::N0DisableRelay`; a non-empty array →
`presets::N0` plus `.relay_mode(RelayMode::custom(urls))`. Only the non-empty
custom case puts `relays` into the invite's `{type:"iroh"}` entry.

The endpoint half is not just binding and streams. `iroh.ts` also carries
policy that a Rust port must reproduce: `MAX_HANDSHAKES = 32` concurrent
handshakes, a 10-second accept/handshake deadline, a 60-second send stall that
drops the connection, a 5-second flush before close, close code 1008
(policy violation) for every home-ended connection, and an `admit` check per
incoming connection (the machines flag is read again for each one).
`Incoming::refuse()` exists for the refusal path. Without these limits an
endpoint accepts unbounded QUIC handshakes and half-open links. Note that
`SendStream::write_all` is not cancellation-safe: a write timeout can leave a
partial frame, so the timeout path must close the connection as upstream does
rather than retry or continue writing.

Lifecycle: upstream caches one endpoint per route scope, binds it on the first
`machine.add` (or at startup when machines already exist), and closes it when
the scope closes. A bind failure is caught, logged, and leaves invites with
their WebSocket URLs only. A Rust port needs an async `OnceCell`-style handle
in `AppState`; the current `AppState` is built synchronously, so this should not
be forced into the existing constructor without a plan for endpoint shutdown.

## 4. Offline loopback viability — verified

Yes. A two-endpoint loopback test works with no relay, no DNS, no n0 lookup,
and no external network:

```rust
let home = Endpoint::builder(presets::Minimal)
    .bind_addr("127.0.0.1:0")?
    .alpns(vec![b"opencode-link/1".to_vec()])
    .bind()
    .await?;
let addr = home.bound_sockets()
    .into_iter()
    .fold(EndpointAddr::new(home.id()), |a, s| a.with_ip_addr(s));

let worker = Endpoint::builder(presets::Minimal)
    .bind_addr("127.0.0.1:0")?
    .bind()
    .await?;
let conn = worker.connect(addr, b"opencode-link/1").await?;
let (mut send, _recv) = conn.open_bi().await?;
```

Observed with `iroh 1.7.0`, `presets::Minimal` only:

```
home id=a5c23a0e… sockets=[127.0.0.1:56535, [::]:38890]
worker connected; rtt=Some(345.686µs)
home accepted; alpn="opencode-link/1"
received 900 messages intact; reads=4
home paths=[(true, false, true, 178.121µs)]
OK
```

The path tuple is `(selected, is_relay, is_ip, rtt)`; the selected path was
direct IP (not relayed).

The 900 framed messages (64,800 bytes including the 2-byte prefixes) arrived
intact and in order. Actual QUIC delivery took 2–4 `read` calls depending on
the run, so the carrier must reassemble across arbitrary read boundaries; the
upstream single-read fixture is a deterministic unit-test shape, not a QUIC
guarantee.

Close/refusal probe:

```
hint after close: Ok(Ok("hello-refused-hint"))
closed debug: ApplicationClosed(ApplicationClose { error_code: 1008, reason: b"" })
closed display: closed by peer: 1008
application code=1008 reason=b""
```

The hint was still readable after the connection close because the server
finished the stream and awaited `stopped()` before closing. This is the
ordering that test 8 checks.

Caveats:

- Do not call `Endpoint::online()` in offline mode; with no relays it waits
  forever (documented).
- `bound_sockets()` includes the IPv6 wildcard (`[::]:port`) as well as the
  explicit IPv4 loopback. It is fine for a test dial on the same host; do not
  advertise wildcard addresses in production.
- `bind_addr("127.0.0.1:0")` replaces the default IPv4 `0.0.0.0` bind but the
  IPv6 default may still bind. The probe used loopback only.
- This proves transport viability, not cross-version interop with the worker's
  iroh build. The ALPN/QUIC layers should be stable within iroh 1.x, but the
  worker version and relay protocol version are outside this tree and were not
  tested.

## 5. Address/ticket exchange: there is no NodeAddr ticket in the join

This is important and contradicts a natural reading of the brief. Upstream
does **not** put an `EndpointAddr`/`NodeAddr` or a ticket into the machine
routes. The native binding exposes `EndpointTicket`, but the machine/join
code never uses it.

The Join wire is (`join.ts:14–20`):

```json
{
  "v": 1,
  "home": "32-byte Ed25519 public key (base64url)",
  "secret": "32-byte join secret",
  "expires": 1234567890,
  "reach": [{ "type": "url", "url": "wss://..." }, { "type": "iroh", "relays": ["https://..."] }]
}
```

- `home` is the Iroh `EndpointId` (the home's Ed25519 public key). In
  production it is also the endpoint's `SecretKey` public half, so the home
  endpoint and the join string share one persistent identity.
- `reach` tells the worker how to dial. The `iroh` entry carries optional
  custom relay URLs; it carries no direct address and no ticket.
- The test gets direct addresses out of band: `workerEndpoint` builds
  `EndpointAddr(home key, null, home.boundSockets())` by reading the home
  endpoint it captured through `Iroh.Testing.watch`. That is test glue, not a
  route or join field.
- In production, discovery is left to the relay/address-lookup layer
  (`N0` preset) or to the relay URLs in `reach`. The worker source is not in
  this tree, so the exact production dial path is inferred from the server
  side and marked unverified here.

Current Rust consequences:

- `machine_add` in `src/routes_misc.rs` mints a fresh random `home` per add.
  It is not derived from a secret, so it cannot be the public half of a usable
  Iroh endpoint key; a real implementation must persist an Ed25519 seed
  (upstream `machine/home-key` or KV `machine.home-key`) and use
  `SecretKey::from_bytes(seed).public()` as `home`.
- There is no machine identity service in Rust. `src/pairing.rs` is HTTP
  pairing, not this Ed25519 identity.
- If an endpoint is bound, `machine.add` should append
  `{type:"iroh", relays?}` after the caller's URL reach, exactly as
  `handlers/machine.ts:680–700` does. `machine.add` input still accepts only
  `{type:"url"}` (`AddPayload`), so the server-appended entry is not a client
  input.
- The ordering matters for the lazy-binding tests: validate the name and
  caller reach, check that the join with the caller's reach fits, only then
  bind (or reuse) the endpoint, append the `iroh` reach, re-check the encoded
  length, and only then mutate the machine store. That is why a huge caller
  URL fails with zero endpoint loads while a borderline one binds first and
  then fails `join_too_long` (test 7).
- A direct-address ticket would be a new design, not parity. If added, it
  would require another join/reach field and a way to keep it fresh as sockets
  change. Do not invent one just to make the loopback fixture convenient.

## 6. Carrier vs Frames: do not conflate them

`Iroh.carrier` (`iroh.ts:176–223`) is the **transport adapter** from a
`BiStream` to `Link.Carrier`:

- each carrier message = 2-byte big-endian length + payload;
- send allocates `2 + len` and calls `writeAll` once;
- receive fills a held buffer, decodes the 2-byte length, copies the payload,
  compacts when the buffer is exhausted, and maps any read error/EOF to
  `Link.Closed`;
- the maximum representable message is 65,535 bytes.

`Frames` (`frames.ts:5–31`) is a **separate encrypted layer** above the
carrier: one Noise transport message per carrier message, whose plaintext is
a tag byte (`0x00` final, `0x01` more) plus a piece of a JSON application
message. Pieces are capped at `65,535 - 16 (Noise tag) - 1 (tag byte) =
65,518` bytes. The 2-byte carrier length covers that with room to spare.

Consequences for a Rust port:

- The carrier codec can be implemented and tested with no `iroh` dependency
  and no Noise. It is the only Iroh-specific piece that is both cheap and
  directly covered by the first two upstream tests.
- Do not reuse `tunnel_ws::respond` / `respond_binary`: those are WebSocket
  frame echo semantics, not a byte-stream framer.
- A real link still needs Noise XX, Ed25519 sign/verify, the Frames
  reassembler, hello parsing and `Machines.connect`. That is the bulk of the
  work.

## 7. Cost of adding `iroh`

Measured on this machine with a copy of this crate, release profile unchanged
(`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = true`), both
builds with a clean target and a warm cargo registry:

| | baseline (no iroh) | + `iroh 1.7`, `default-features = false, features = ["tls-ring"]` |
|---|---:|---:|
| dependency packages | 189 | 392 (**+203**) |
| release binary | 9,965,816 B | 17,779,664 B (**+7,813,848 B, +78%**) |
| clean release build | 101 s | 192 s (**+91 s**, one run) |

The exact delta depends on which iroh code paths are reachable. The measured
copy binds a real endpoint (the separate loopback probe also accepts and opens
streams), so it is not a “declared but unused” measurement; treat +7.8 MB as a
lower bound for an endpoint-plus-streams build. The default iroh feature set
(metrics, portmapper, post-quantum TLS) is larger than the measured minimal
set. A cold CI run that also downloads the 203 crates will be slower. Marking the
dependency optional keeps this cost out of default builds and the default
lockfile while the feature is off; a feature-enabled CI job still pays it, so
feature-gate the test job deliberately.

Other costs:

- **MSRV**: iroh 1.7.0 requires Rust 1.91; `Cargo.toml:5` declares
  `rust-version = "1.89"`. The installed toolchain is 1.100, so it builds
  here. With an optional feature, the default feature-off build can stay on
  1.89, but the feature-enabled CI job needs 1.91 and the declared MSRV would
  have to say which configuration it covers.
- **Duplicate HTTP stack**: iroh pulls `reqwest 0.13` while this crate uses
  `reqwest 0.12`; both stay in the graph. `rustls 0.23` unifies, but the
  duplicate reqwest/hyper-side crates are real lockfile and compile cost.
- **QUIC stack is `noq`, not `quinn`**: iroh 1.x uses the quinn fork `noq`
  (plus `noq-proto`, `noq-udp`). The “iroh pulls quinn” premise is true for
  older iroh, not 1.7. This crate's lockfile contains a `quinn` entry, but it
  is not in the active dependency graph today.
- **Relay/DNS code is compiled even when disabled**: iroh always depends on
  `iroh-relay`, `iroh-dns`, `n0-dns-resolver` and `reqwest`; `RelayMode::Disabled`
  and `presets::Minimal` are runtime choices, not compile-out features.
- **Supply chain / audit**: 203 new packages, Ed25519/X25519/rustls/noq
  implementations and unsafe internals under a crate whose own
  `#![forbid(unsafe_code)]` does not apply to dependencies.
- **Network surface**: UDP sockets and an accept loop by default bind
  `0.0.0.0`/`[::]` unless `bind_addr` is restricted. Production needs relay
  config, firewall/NAT expectations and DoS limits.

## 8. Effort estimate

These are engineering estimates, not measured schedule:

| Layer | Upstream evidence | Rust state | Estimate |
|---|---|---|---:|
| Carrier codec + two unit tests | `iroh.ts:176–223`; test 1–2 | none | 0.5–1 day |
| Endpoint lifecycle (lazy bind, ALPN, secret key, accept loop, `Incoming::refuse`, shutdown) | `iroh.ts:52–169` | none | 2–4 days |
| Relay config, validation, invite reach append, fallback | `handlers/machine.ts:400–440, 620–700`; test 9–11 | partial route/schema, no validation | 1–2 days |
| Identity (persistent Ed25519 seed, sign/verify) | `identity.ts` | none | 2–4 days |
| Noise XX + Frames + Link hello/refusal | `noise.ts`, `frames.ts`, `link.ts` (~1,140 lines upstream) | none | 2–4 weeks |
| Machine driver, pairing, file transfer, status/describe | `machines.ts`, `driver.ts` | static file routes only | 1–2 weeks |
| Test harness / fake worker / injection seam | `machine-iroh.test.ts`, `Iroh.Testing` | ignored panic | 1–2 weeks |

A faithful full-stack port is therefore a multi-week project (roughly 5–8
weeks for one engineer familiar with the codebase; the exact number depends
on how much of machines/driver is reused). The Iroh-specific endpoint+carrier
slice is about a week, but on its own it moves no ignored test past the first
two carrier fixtures.

## 9. Recommendation

**Defer `iroh` for this round. Implement the carrier now.**

Why defer the crate:

1. **No parity win yet.** Tests 3–8 need `Link.serve` (Noise XX, Ed25519,
   Frames, hello, pairing) and the machine driver; none exist. Tests 9–11 use
   a fake binding, and tests 7 and 12 are route/schema work independent of the
   Iroh crate. The only Iroh-specific assertions that become reachable are the
   two carrier fixtures, which need no Iroh crate at all.
2. **Cost is immediate, benefit is later.** +203 packages, +7.8 MB, +~90 s
   build, MSRV 1.89→1.91, duplicate reqwest 0.13, UDP/QUIC attack surface and
   a new dependency audit, all before a single upstream pairing assertion can
   run.
3. **Prerequisites would be rushed.** A real endpoint needs a persistent
   home identity, a canonical join source (today `src/machine.rs` and
   `src/routes_misc.rs` disagree), `iroh` reach validation, lazy bind and a
   test injection seam. Doing those under transport pressure risks another
   half-wired stub.
4. **The test harness is not portable as written.** `Iroh.Testing`,
   `loadBinding`, and `recordingBinding` are Effect/JS injection points. The
   `loads` counter in test 6 counts `loadBinding` calls (the native-module
   load); Rust loads libraries at process start, so at best it can assert “no
   endpoint bound before the first add”. A Rust port needs a new trait/fake or
   a separate fake-worker fixture; that is design work, not a dependency add.

What to do now (minimal first step, no `iroh` dependency):

- Add a pure `carrier` module (for example a new `src/machine_carrier.rs`,
  owned by the next round) implementing:
  - `send(message)`: 2-byte BE length + bytes, one write;
  - `receive()`: buffered fill, length decode, copy, compaction;
  - `Closed` on EOF/read error and a 65,535-byte message cap;
  - tests copied from the two upstream fixtures: 900×70 one-read, and the
    split-after-earlier-message case; assert no aliasing and Closed at end.
- Keep it transport-generic over `AsyncRead`/`AsyncWrite` (or a small
  `Carrier` trait) so the same code later runs over an iroh `RecvStream` /
  `SendStream` and over the WebSocket machine link.
- Unify the machine join/store first: make the route use one `MachineStore`,
  persist an Ed25519 seed, and decide whether `src/machine.rs` keeps its old
  `{name, reach, expires}` join or is retired. Do not add Iroh reach support
  to both formats.

If a product requirement for remote machines forces Iroh before the Link
stack is ready, use this order:

1. **Optional dependency + offline endpoint smoke test.** Add
   `iroh = { version = "1.7", optional = true, default-features = false, features = ["tls-ring"] }`
   behind a `iroh` feature; add a `#[cfg(feature = "iroh")]` module that binds
   `presets::Minimal` on `127.0.0.1:0`, dials a second endpoint via
   `EndpointAddr` direct addresses, opens one bi stream and exchanges one
   framed message. No routes, no join changes. This proves the API, MSRV and
   CI cost in isolation. The probe above is exactly this test.
2. **Endpoint lifecycle + relay/config wiring.** Persist the home seed, make
   the endpoint lazy and cached, append `{type:"iroh", relays?}` to invites
   only when bound, and model relay parse/bind failure as a recoverable
   fallback to URL-only reach.
3. **Only then** start the Link/Noise/Frames/Identity/Machines port. Keep it
   behind the same optional feature until the full pairing test passes; do
   not ship a half-transport that accepts QUIC but cannot authorize a worker.

Until then `machine_iroh_ignored` stays ignored. That is honest: a carrier
unit test or a loopback endpoint smoke test is useful evidence, but neither
makes the upstream file green, and marking it green on that basis would hide
the missing authorization, pairing and file-transfer path.

## 10. Unverified / follow-ups

- Production worker dial path (relay lookup vs. direct addresses) — worker
  source is not in this tree. The join shape and server side are verified;
  the worker's use of `reach.relays` is inferred.
- Cross-version interop between iroh 1.7 (server) and the worker's iroh
  version, and relay protocol compatibility. Test on loopback first; online
  relay tests need infrastructure and are out of scope for this assessment.
- `Incoming::refuse()` was verified as an API, not exercised; test 5 expects
  a refused dial while machines are off.
- The exact recording-binding call order from test 9 is a JS binding artifact.
  A native Rust implementation cannot preserve it without a fake builder
  abstraction; decide whether that test is dropped or replaced.
- iroh 1.x is young (1.0 released mid-2026; 1.7.0 on 2026-12-10) and has
  already renamed `NodeAddr`→`EndpointAddr` and moved `quinn`→`noq`. Pin an
  exact version and budget for upgrades.
- `panic = "abort"` plus the Android DNS JNI path documented by iroh is not
  relevant to this desktop/server port, but is a platform caveat if that
  target is added later.

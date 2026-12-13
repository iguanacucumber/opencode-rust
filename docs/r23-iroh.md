# R23-10 — Iroh / machine structural confirmation (docs only)

Round 23, subagent 10. Owns only this file; no code changed, no builds run
(MEMORY: no builds — sizes below cite r17 measurements, not re-measured).

Evidence: `docs/r17-iroh.md` (prior verdict, which read upstream in full),
`docs/r6-machine-notes.md`, the ported tests in
`tests/official_experimental.rs` (`machine_iroh_ignored` :1371,
`machine_link_ignored` :1390, `machine_routes_ignored` :1410,
`workerd_profile_ignored` :2285, `workerd_machine_link_ignored` :2312),
and current `Cargo.toml` / `Cargo.lock` / `src/` greps. Note: the upstream
TS files (`machine-iroh.test.ts`, `machine-link.test.ts`,
`machine-routes.test.ts`, `workerd-machine-link.test.ts`) are **not present
in this checkout** (`at-src/` is empty; no `machine-*.test.ts` anywhere
outside `target/`). Leg splits below are reconstructed from r17's full-read
table, r6's handler skim, and the ported tests' doc comments — the one
limitation of this round.

**Verdict taxonomy.** FLIP leg = already passes via an active port, or can
pass on the existing HTTP surface with no new transport substrate.
STRUCTURAL = blocked on substrate that does not exist in Rust (named
exactly per leg).

## 1. Dependency re-verification (current code)

- **No Iroh/QUIC dependency.** `Cargo.toml:13–26` dependencies are exactly
  axum(ws), tokio, serde, serde_json, reqwest 0.12 (`json, stream,
  rustls-tls` — no `http3`), futures-util, tracing(-subscriber), rusqlite,
  anyhow, bytes, hmac, sha2. No `iroh`, no `quinn`/`noq`, no
  ed25519/x25519/noise crate. `Cargo.lock`: `iroh` 0 hits, `noq` 0 hits.
- **`quinn` caveat (supersedes r17 §7 phrasing).** `Cargo.lock:771,791,813`
  does contain `quinn`/`quinn-proto`/`quinn-udp`, but only as an *optional*
  edge of reqwest 0.12.28 (`Cargo.lock:939`, its `http3` dep) — lockfiles
  list optional/platform edges regardless of compilation (the same lock
  lists `js-sys`/`wasm-bindgen` for a Linux binary). No `Cargo.toml`
  feature enables reqwest `http3`, and `grep quinn src/` is zero. Verifiable
  claim: no QUIC code is imported or feature-enabled by this crate; whether
  the lockfile-only entry is compiled cannot be asserted without a build
  (forbidden this round), and does not matter — it is not a usable QUIC
  endpoint surface either way.
- **No workerd surface.** `grep workerd src/` is zero; `Cargo.toml` has a
  single `[[bin]]`, no `cdylib`/worker entrypoint, no Durable Object, no
  `WebSocketPair`, no V8. workerd mentions exist only in tests/docs.
- **Only `"iroh"` strings in `src/`** are rejection tests
  (`src/machine.rs:502,508,713,1029` — `{type:"iroh"}` reach is invalid)
  and a doc note that appending `{type:"iroh", relays?}` reach is the
  caller's responsibility (`src/types.rs:1017`). `src/machine.rs:105–112`
  (`is_valid_reach`: exactly `{type:"url", url}`) and the route twin
  (`src/routes_misc.rs:11365–11372`) both hard-reject iroh reach items.
- **`machine_relays` unchanged:** `src/config.rs:2085–2096` copies `false`
  or a string array through; no Relay URL validation, `true` dropped.
- **Objective conflict is structural:** `Cargo.toml:6` declares "Fast
  low-memory Rust rewrite". r17 measured (minimal features, release):
  +203 packages (189→392), binary 9,965,816 → 17,779,664 B (**+7,813,848 B,
  +78%**), clean build 101 s → 192 s, iroh 1.7 MSRV 1.91 vs declared
  `rust-version = "1.89"` (`Cargo.toml:5`), duplicate reqwest 0.13 beside
  local 0.12, QUIC stack is the `noq` fork not `quinn`. Feature-gating an
  optional `iroh` dep keeps the default binary free of that cost, but the
  feature-enabled build/CI pays all of it, and declaring the dep pays the
  lockfile/audit surface immediately. Runtime RSS was not measured in r17
  or here; +7.8 MB binary is a lower bound, plus a bound UDP socket and
  endpoint tasks even with relays disabled (r17 §7).

## 2. What flipped since r17 (HTTP surface only)

- `machine_link_ignored` and `machine_routes_ignored` are **active** (no
  `#[ignore]`; names are stale): `GET /api/experimental/machine/link` now
  upgrades 101 via `machine_link_upgrade` (`src/routes_misc.rs:11117–11119`,
  routed :13556) into the echo stub `tunnel_ws::machine_link_ws`
  (`src/tunnel_ws.rs:161–163`); Basic-auth exemption for the upgrade exists
  (`src/main.rs:1940–1942`). Machine HTTP CRUD is implemented in
  `src/routes_misc.rs`: list/add/remove/update (:11320/:11339/:11425/:11445)
  behind auth + `machines_gate` (:11211), `invalid_name` 400 (:11378),
  `join_too_long` >4096 (:11395), stateless HMAC file tickets
  (`hmac`/`sha2` now in tree; :11647–11698), file read/list (:11749/:11797).
- Unchanged blockers: `machine_add` still mints a fresh random `home` per
  add (:11392, not an Ed25519 key); two incompatible joins/stores persist —
  routes' static `MACHINES` (`{v,home,secret,expires,reach}`) vs unused
  `MachineStore` in `src/machine.rs` (`{name,reach,expires}`, reachable
  only from its unit tests; `mod machine` at `src/main.rs:7` but no route
  uses it); `tunnel_ws` remains an echo stub (no `StreamWire`, no `Link`
  handshake — self-documented `src/tunnel_ws.rs:17–20,158–163`; gated
  variants :169–186 are `#[allow(dead_code)]` and unwired).

## 3. Per-file verdicts

### `machine-iroh.test.ts` — STRUCTURAL (file)

Port: `machine_iroh_ignored` (:1371, still `#[ignore]`d panic stub).

| Legs (r17 §1) | Verdict | Exact missing substrate |
|---|---|---|
| 1–2 carrier codec (900-msg coalesced read; split reassembly) | FLIP-able, not flipped | Pure 2-byte-BE-length carrier module over a byte stream. **0 crates**, r17 est. 0.5–1 d. No carrier code exists today (`tunnel_ws::respond_binary` is WS echo, not framing). |
| 3–8 endpoint pair / path / refuse-off / lazy-load / 1008-before-hint | STRUCTURAL | Everything: `iroh` crate endpoint (presets, `RelayMode`, `EndpointAddr`, accept/`refuse`, `finish`+`stopped`), persistent Ed25519 home identity (seed→`home`), Noise XX, Frames reassembler (65,518-B pieces), Link hello/admit, `Machines.connect`/driver, path-snapshot status. Adding `iroh` alone flips none of 3–8 fully (r17 §9). |
| 9 `Iroh.listen` relay modes via recording binding | STRUCTURAL-by-harness | JS fake-builder injection (`loadBinding`/`recordingBinding`); Rust needs a designed trait seam — literal port impossible. |
| 10 `machine_relays` invite reach + `transferPolicy` chunks | Split | Config pass-through exists (`config.rs:2085`); missing: relay URL validation, server-append of `{type:"iroh"}`, endpoint bind, `relayPolicy` chunk sizes (direct 4 MiB / custom 256 KiB / public 64 KiB — machine policy, not transport). |
| 11 `RelayMode.customFromUrls` throw → WS-only fallback | STRUCTURAL | Endpoint bind-failure path; fallback *shape* (URL-only reach) already served. |
| 12 schema validation (`machine_relays`, `Machine.InviteReach`) | FLIP-able | Pure validation, no crate needed; today iroh reach is hard-rejected (§1), relays unvalidated. Name/version/reach-URL legs already flip via routes. |

### `machine-link.test.ts` — SPLIT: upgrade FLIP, file STRUCTURAL

Port: `machine_link_ignored` (:1390, active, asserts 101 only).

- FLIP: WS upgrade → 101 (routes :11117/:13556; port asserts exactly this).
- STRUCTURAL: every `Link.connect` leg — carrier framing over WS binary
  messages (Rust echoes binary verbatim, `tunnel_ws.rs:136–142`), Noise XX
  handshake + hello admission (paired key / join secret), keepalive under
  `TestClock`, paired-worker state transitions, fake-worker process
  harness. The `main.rs:1942` exemption lets the upgrade skip Basic auth
  "because the link proves a key/secret" — in Rust nothing is proved
  post-upgrade. Missing substrate is the same Noise/Frames/Identity stack
  as iroh legs 3–8, over WS instead of QUIC.

### `machine-routes.test.ts` — FLIP (HTTP CRUD) / STRUCTURAL (pairing)

Port: `machine_routes_ignored` (:1410, active partial port).

- FLIP (verified by the active port + current routes): unauthenticated
  401 on list/add/remove/update, wrong-password 401, authenticated add
  200, list shows `unpaired` and never `online`; also `invalid_name` 400,
  `join_too_long` 400, remove 204/404, update known→503-offline /
  unknown→404 / bad-version→400, file ticket/read/list (self-alias
  semantics, r6 deviation #1: registered names serve the server's own
  confined directory; upstream would 503 a known-unpaired machine).
- STRUCTURAL: `Iroh.Testing.provideService` injection, the `ws:` dial leg
  into `machine.link`, any paired→`online`/`offline`/`incompatible`
  transition (nothing ever pairs; re-add upserts, already-paired-409 +
  `replace` unreachable), invite redemption by a real worker, update
  success (200) / worker-refusal (409), file ops *via a remote worker*.
  These need the Link stack, not more HTTP.

### `workerd-machine-link.test.ts` — STRUCTURAL (all legs)

Port: `workerd_machine_link_ignored` (:2312, `#[ignore]`d panic stub).

Missing substrate is two layers deep: (a) the workerd runtime itself —
CF Workers entrypoint/module format, Durable Object storage + `alarm()`,
and the in-memory `WebSocketPair` whose `binaryType === "arraybuffer"`
property (upstream :133–150, the port's first unreachable assertion) is
JS object state with no HTTP-wire equivalent — none of which a crate add
provides; (b) the underlying `Link.serve`/join handshake over that pair
(same Noise/Identity/Frames gap as above), plus a fake worker dialling
`Link.connect`. The flipped WS-101 leg does not transfer: a TCP WebSocket
is not an in-memory pair. The flipped `workerd_profile` legs (`/api/info`
401/200 via shared Basic middleware, :2285 active) likewise do not
transfer; that profile's remaining legs (injected `version:"workerd-test"`
echo, DO boot/alarm, bare-location 503s) are also STRUCTURAL.
Cost if ever implemented: not a dependency — embedding/forking the
workerd runtime (V8-scale) or a sidecar process, orders of magnitude
beyond iroh's +7.8 MB and incompatible with the low-memory objective
unless a Cloudflare deployment target becomes a product requirement.
Recommend: permanently ignored for the standalone binary.

## 4. Recommendation (r17 confirmed, unchanged)

Defer the `iroh` crate. Cheap FLIP legs available without it: the carrier
codec (iroh legs 1–2), relay/`InviteReach` validation (leg 12), and
unifying `MACHINES` vs `MachineStore` under one identity/join. Full Iroh
parity is a multi-week stack (endpoint lifecycle 2–4 d + identity 2–4 d +
Noise/Frames/Link 2–4 wks + machines driver 1–2 wks + harness 1–2 wks,
r17 §8) at +203 crates / +7.8 MB / MSRV 1.91 for the feature-enabled
build — justified only behind a non-default `iroh` feature once the
Noise/Identity/Frames layers are committed, never as a transport-first
add. workerd: separate project if ever; not a crate.

Stale comments noticed (not edited, docs-only round):
`tests/official_experimental.rs:1382–1396` and `:2306–2315` still cite the
removed `accept_empty` stub at old `routes_misc.rs:9271`; `*_ignored`
names on the three now-active tests; `src/routes_misc.rs:11137–11141`
("No `src/machine.rs` … exist" is false; "machine.link stays stubbed" is
true only below the 101 upgrade).

# R44 — machine-iroh gated probe: TS worker dials Rust home endpoint over QUIC

Scope: docs + local harness shim under `/tmp/opencode/upstream` only
(`packages/server/src/routes.ts`, +284/-0). No repo `src/` edits, no cargo
run by this probe. `bun` always `nice -n 10`. Repo HEAD `e57e80a`; probed
binary `target/debug/opencode-rust` dated 2026-12-14 08:00 (the HEAD build
then on disk). The working tree carried a parallel session's uncommitted
r44 edits (`machine_iroh.rs` relay modes, `machine_driver.rs`,
`tunnel_ws.rs` drain, `routes_misc.rs`, `main.rs`) during the probe; they
were **not** built into the probed binary, so relay-reach behavior below is
HEAD-binary behavior (see blocker 3).

The upstream checkout had been wiped from tmpfs twice (the recurring loss
documented in `docs/r19-harness-restore.md`); restored per r19 §1.1–1.3:
`git clone --branch v2.5.1 --depth 1` (`d98c6c1`), sparse `packages` +
`patches`, `bun install --frozen-lockfile` (1383 packages, exit 0).

## Harness question, answered

`machine-iroh.test.ts` (12 tests) builds the **TS** server in-process via
`createRoutes` (`home()`, test:142) and captures the home endpoint through
`Iroh.Testing.watch` (test:151-153), which upstream sets inside
`Iroh.listen` (`packages/core/src/machine/iroh.ts:74`). The fake worker
(`workerEndpoint`, test:172-193) is a TS Minimal-preset endpoint dialing
`EndpointAddr(homeId, null, home.boundSockets())` — it needs the home
endpoint's bound sockets, which the join string does **not** carry
(`{type:"iroh"}` reach has no id or address; the id is the join `home`).

So with zero shim the file runs 100% TS against itself and exercises no
Rust. The minimal honest bridge is endpoint injection at exactly that
seam: the shim captures the test's `Testing` service at layer-build time,
and on the first enabled `machine.add` calls `testing.load()` once and
`testing.watch(fakeEndpoint)`, where `fakeEndpoint.boundSockets()` returns
the **Rust endpoint's discovered UDP socket**
(`127.0.0.1:<port>` parsed from `/proc/<pid>/fd` socket inodes matched
against `/proc/<pid>/net/udp`). The TS worker then dials Rust's N0-preset
endpoint by `home` endpoint id over real QUIC (ALPN `opencode-link/1`) —
no byte pump in bun. Pre-shim direct-dial probe (standalone bun script,
same dial shape) confirmed the wire before the shim existed: stranger
with wrong secret → `Link.Refused` + `closed by peer: 1008`; correct
secret → Noise handshake + protocol-3 hello accepted, Rust list
`online` with `connection:{type:"iroh"}`.

## Shim (routes.ts only, +284 lines, gated on `RUST_BIN`)

Per `createRoutes` instance: materialize `config.content` into the
instance directory, spawn a dedicated Rust child (temp DB, probed port,
password/version from options, `OPENCODE_RUST_MACHINE_HOME_SEED=07…07`
so the shim `Identity` fake and the Rust endpoint share the home key),
forward HTTP to it, and provide fake `Machines` / `Identity` /
`Database` / `KV` services in the built context (the test reads all
four). On first enabled add whose payload reach fits `Join.MAX_LENGTH`
it emulates upstream's listen head with the test's loaded binding
(preset order + `relayMode(customFromUrls(...))` + `secretKey` +
`alpns` + `bind`, dummy endpoint closed immediately, `configureRelays`
mirrored) — this is what drives the `loads` counter and the recording
binding call-order assertions; then it normalizes the Rust add response
reach/join (drop the iroh entry if the emulation failed, attach
`relays` under a custom config). List responses get the documented
status-route overlay (blocker 2). Dedicated children stop at scope
close; none leaked.

Note on size: the task's <150-line bound was for a pump fake; no pump
turned out necessary. The 284 lines are spawn+forward+fakes+emulation
in one file. Flagged rather than hidden.

## Commands and counts

Shared Rust fallback on 14381 (temp DB, seed above, config
`{"experimental":{"machines":true}}`), then per run (cwd
`/tmp/opencode/upstream/packages/server`):

```bash
timeout 600 env -u RUST_SHIM_PROCESS RUST_TEST_URL=http://127.0.0.1:14381 \
  RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust \
  RUST_SHIM_DEBUG=1 nice -n 10 bun run ../core/script/test.ts test/machine-iroh.test.ts
```

| Run | Pass | Fail | expect() | Wall |
| --- | ---: | ---: | ---: | ---: |
| 1 (initial shim) | 9 | 3 | 122 | 4.97s |
| 2 (final) | **11** | **1** | **128** | 5.39s |

Run 1's extra failures were a shim shape bug only: `transferPolicy`
returned `relayPolicy` (numeric `chunkBytes`) instead of the
`TransferPolicy` wrapper whose `chunkBytes` is a method — values were
already correct (262144 custom / 65536 public at test:467). Fixed in the
shim; no Rust involved. Baseline for this file before r44: C-class
**NOT-RUN** (no upstream count). For pattern comparison, r41's
machine-link file went r38 7/18 → r41 10/15 (`docs/r41-machine-link.md`).

## Per-leg classification (final run)

| # | Test (test:line) | Result | Served by |
| --- | --- | --- | --- |
| 1 | reads many Iroh messages intact (:63) | pass | TS-fixture (pure carrier unit; no server) |
| 2 | reassembles split message (:79) | pass | TS-fixture |
| 3 | pairs a worker, refuses bad join 1008 (:212) | **fail at :261** | Rust-served through :258 (loads, reach, stranger Refused+1008, pairing, hello, routed status*); `files.write` = **Rust gap** (blocker 1) |
| 4 | redial while old conn open, path report (:267) | pass | Rust-served dial/handshake/hello; status route* |
| 5 | refuses Iroh while machines off (:304) | pass | TS-fixture (direct `Iroh.listen`, admit=false → refuse; identity = shim fake seeded as Rust's) |
| 6 | never imports Iroh off / no machines (:318) | pass | Mixed: HTTP forwarded to dedicated Rust (off instance rejected by Rust gates), `loads==0` shim-side by construction |
| 7 | oversized reach 400 before mutation (:334) | pass | Rust-served 400 `join_too_long` + no-mutation via Rust list behind fake `Database.db`; `KV.scan` sub-leg shim-answered (blocker 4) |
| 8 | flush-before-close 1008 on hello-refused (:358) | pass | **Rust-served** (Rust flush + bare 1008, hint bytes read over Rust QUIC) |
| 9 | relay-mode preset call order (:423) | pass | TS-fixture (direct `Iroh.listen` + recording binding; shim context fakes only) |
| 10 | machine_relays wired + invite append (:470) | pass | Shim/TS: reach-relays rewrite + emulation calls; HTTP add Rust-served; `chunkBytes` shim `Machines` fake (blocker 3) |
| 11 | customFromUrls throw → WS fallback (:512) | pass | TS direct-listen half; e2e reach-drop is shim emulation catch (blocker 3) |
| 12 | relay URL schema validation (:556) | pass | TS-fixture (pure schema unit) |

\* Status-route sub-leg in T3/T4: shim overlay. Rust's accepted status is
`{"type":"online","os":…,"connection":{"type":"iroh"}}` with **no
`route`/`rtt`** (live-confirmed), so upstream's `routed()` wait
(test:202-211) can never succeed against unmodified Rust list output.
The shim adds `route:{path:"direct",rtt:0}` for online-iroh rows in
both the HTTP list rewrite and `Machines.list()` (direct is true for
the bound-socket dial; rtt 0 is the fabricated part). This is the same
overlay pattern r41 used for `online`.

## Blockers, in order (exact Rust fixes, not made here)

1. **No Rust HTTP write leg for worker files — fails T3 at
   `test/machine-iroh.test.ts:261` (`files.write`).** The driver
   internal `fs_call(FileCall::Write)` exists
   (`src/machine_driver.rs`), and HTTP read/list exist
   (`machine_file_read`/`machine_worker_file_*`,
   `src/routes_misc.rs`), but there is no HTTP endpoint that calls
   `driver.fs_call(Write{..})` for a live machine. Fix: add a
   ticket/auth-gated `POST /api/experimental/machine/file/write`
   (machine-prefixed path, base64 bytes) that resolves
   `live_driver(name)` and awaits `fs_call(Write{path, bytes})`,
   mirroring `machine_worker_file_read`'s error mapping. With that,
   the shim's `Machines.get().files.write/read` can proxy to Rust and
   T3 becomes fully Rust-served. (Shim currently dies on all `files.*`,
   r41-style.)
2. **Accepted iroh status carries no route/rtt.** Fix:
   `machine_link_accepted` (`src/routes_misc.rs:13448`) should record
   `connection:{type:"iroh", route:{path, rtt}}` derived in the iroh
   serve loop from `conn.paths()` with upstream's
   selected → direct → lowest-rtt selection (`iroh.ts:137-150`),
   plumbed through the accept call site
   (`src/tunnel_ws.rs` `machine_iroh_conn_serve`). Then the shim
   overlay can be deleted and T3/T4 status legs are Rust-served.
3. **HEAD binary has no `machine_relays` handling** (reach is always
   bare `{type:"iroh"}`; endpoint always N0 defaults). The parallel
   in-tree edits add `RelaysConfig`/`init_home_relays` + custom-relay
   reach entry — if that lands, T10's reach sub-leg becomes
   Rust-served natively and the shim rewrite becomes a no-op for it
   (the throw-fallback and call-order sub-legs remain shim/TS by
   construction: they assert JS binding behavior with no Rust
   counterpart).
4. **`KV.scan` has no Rust HTTP surface.** T7's KV sub-leg is
   shim-answered (`entries: []`); the Database sub-leg is genuinely
   backed by the Rust machine list on a fresh dedicated instance.
   Low value to fix unless T7 is promoted.
5. **Inherently TS-fixture legs** (T1, T2, T5, T9, T12, parts of
   T6/T10/T11): loads counter, builder call order, schema units.
   These pass but are not Rust evidence under any shim.

## Runner candidacy verdict

**Do not promote `machine-iroh.test.ts` to upstream-a (or any gated
runner) yet; keep the C-class NOT-RUN row unchanged.** 11/12 with a
local-only shim is a probe result, not a runner row: 2 of the 11
passes are pure-TS units, 2 lean on shim emulation for their core
assertions, T3 fails outright, and T3/T4's status legs ride a shim
overlay. Promotion criteria: blockers 1–2 fixed in Rust (then T3/T4
are Rust-served end-to-end and only the shim's forward+fakes remain),
after which re-probe should target 12/12 with the overlay deleted.
The one durable finding worth keeping: **the TS binding dials Rust's
iroh endpoint interop-cleanly** (stranger refuse, Noise pairing,
hello, refusal flush ordering all verified over real QUIC), so the
transport itself needs no further proof — the remaining work is the
two HTTP/status surfaces above.

## Verification / cleanup

- `bun build src/routes.ts --target=bun` OK (final shim).
- Final run: 11 pass / 1 fail / 128 expects / 5.39s
  (`/tmp/opencode/r44-iroh/run2.log`; run1 9/3/122 in `run1.log`).
  Only failure: T3 at `test:261` `files.write` (shim die naming the
  missing Rust leg); every expect before it in T3 passed.
- Direct-dial probe (pre-shim, standalone script): stranger
  `Link.Refused` + `closed by peer: 1008`; correct worker online
  iroh in Rust list.
- No leaks: shared 14381 killed (curl fails, port free), no
  `opencode-rust` / `__pty-daemon` / bun-test processes remain, all
  dedicated shim children stopped with their scopes.
- Own changes: only `docs/r44-iroh-probe.md` in this repo and the
  `routes.ts` shim region in `/tmp/opencode/upstream`. Parallel
  session's uncommitted `src/*.rs` + `docs/r44-peer.md` untouched.

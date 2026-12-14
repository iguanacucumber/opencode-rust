# R44 peer-* worker links: upstream reconstruction, Rust gap, bounded plan

Scope: docs only, new file `docs/r44-peer.md`. No code edits, no cargo, no live
probes (none needed). Sources: upstream `anomalyco/opencode` @ v2.5.1
(`d98c6c1`, pinned per `docs/PORTING.md:3`) at
`/tmp/opencode/r44-peer/upstream` — sparse-fetch this round because the usual
`/tmp/opencode/upstream` checkout no longer existed; citations below are
upstream-tree paths (`packages/core/src/machine/{wire,driver,link,iroh,machines}.ts`,
`packages/core/test/{machines,machine,tool-machine}.test.ts`,
`packages/core/test/fixture/machine-worker.ts`,
`packages/server/test/{machine-link,machine-iroh}.test.ts`,
`packages/core/src/tool/plugin/machine.ts`) — and Rust HEAD `e57e80a`
(`src/machine_wire.rs`, `src/machine_driver.rs`, `src/machine_iroh.rs`,
`src/tunnel_ws.rs`, `src/routes_misc.rs`; a parallel session had
uncommitted edits in `routes_misc.rs`/`machine_*.rs` mid-round — symbol
names given for relocation where lines may drift). Prior rounds:
`docs/r42-worker-protocol.md` §1.3–1.4 (wire/driver summary, peer row at its
`:102,123,165,331`), `docs/r42-iroh.md` (transport adoption).

## 0. Bottom line up front

- The peer protocol is **home→worker control only** on the existing Noise
  Link. The home sends 8 `peer-*` RPCs and receives `peer{req,ok}` replies
  plus unsolicited `peer-closed{link}`. **File bytes and forwarded port
  streams never traverse the home connection**: after the home grants
  `peer-accept`/`peer-connect`, the two *workers* talk Iroh endpoint-to-
  endpoint (§1.4). The worker-side data plane (dial/accept, file send/receive,
  TCP forwarding) is **not implemented anywhere in the upstream core tree**
  (grep `peer-accept` over `packages/`: only `wire.ts`, `machines.ts`,
  `driver.ts`, tests/fixture) — it lives in the external `opencode-worker`
  binary. Rust here is home-only, so Rust can implement everything in §1.5–1.6
  and still cannot move one byte worker↔worker.
- Home-side consumers of peer *data*: **none** — no data arrives home-side.
  Consumers of peer *control*: exactly `Machines.copy/forward/unforward`
  (`machines.ts:655-710`), exposed to users only as the `machine.copy`,
  `machine.move`, `machine.forward`, `machine.unforward` **agent tools**
  (`tool/plugin/machine.ts:88-102,221-252`). There is no HTTP copy/forward
  route upstream (grep `copy|forward` in
  `packages/server/src/handlers/machine.ts` and
  `packages/protocol/src/groups/machine.ts`: zero hits) and Rust has no
  equivalent tool either (§2) — so home peer dispatch would be dead code
  until a Rust machine-tool consumer exists.
- **Verdict (§6): implement-now a narrow home-dispatch slice (P1, S)** —
  wire types + `driver.peer_call` on the shared pending counter + links-set
  tracking + stop echoing `peer`/`peer-closed` (today they are echoed
  verbatim back at the worker, `src/tunnel_ws.rs:6372-6382`, an actively
  wrong wire behavior for any real worker reporting a closed link).
  Defer `Machines` orchestration (pair reuse, ended-link replay, copy/
  forward semantics, P2) until the Rust tool consumer (P3) is scheduled;
  P2 without P3 has no caller and its replay inputs (remove/re-pair
  recordings) have no producer in current Rust routes.

## 1. Upstream protocol, exact

### 1.1 The 8 peer calls (`wire.ts:193-210`, in `ToWorker` via `:232`)

`PeerCall` is a union member of `ToWorker` (`wire.ts:212-251`). Common
fields: `req` (non-negative int, `wire.ts:110` `{req: NonNegativeInt}`),
`link: PeerLink` (branded string, `wire.ts:64-66` — **not** `LinkID`; the
home mints it, §1.3). Doc header (`wire.ts:189-192`): *"the home links two
workers over Iroh, then grants single file transfers and port forwards on
that link. `key` is the other worker's key, which is also its Iroh endpoint
id. Nothing on a link runs without a grant."*

| `type` | extra fields | answered when (doc + semantics) |
| --- | --- | --- |
| `peer-accept` | `link, key` | once the connection from `key` naming `link` is up, or after **30 s** with none (`wire.ts:194-195`) — the 30 s is worker-side |
| `peer-connect` | `link, key` | once the other worker accepted (`wire.ts:196-197`) |
| `peer-receive` | `link, token, path` | once the file presenting `token` is written to `path` **atomically** (`wire.ts:198-199`) |
| `peer-send` | `link, token, path` | once the other worker wrote it (`wire.ts:200-201`) |
| `peer-allow` | `link, token, port:1..=65535` | each stream presenting `token` connects to this worker's own `127.0.0.1:port` (`wire.ts:202-203`, `Port` at `:109`) |
| `peer-forward` | `link, token, port:1..=65535` | this worker listens on `127.0.0.1:port`, carries each connection over `link` with `token` (`wire.ts:204-205`) |
| `peer-revoke` | `token` only (no `link`) | ends the grant/listener of `token`; a pending receive **fails** (`wire.ts:206-207`) |
| `peer-close` | `link` | link ended (`wire.ts:208`) |

### 1.2 Replies (`wire.ts:153-157`, `FromWorker` at `:112-172`)

- `{type:"peer", req, ok:true}` — the one answer to each peer request.
  `ok:false` carries `message: String`. No other payload fields ever.
- `{type:"peer-closed", link}` — unsolicited, no `req`; *"a link that was up
  ended, on either side"*. Sent by the worker when its side of the link ends
  for any reason (its own close, the remote end closing, local failure).
- Failure at the home driver: `PeerFailed{machine, reason}` tagged error
  (`driver.ts:102-110`), `reason` = the worker's `message` verbatim.

### 1.3 Ids, tokens, keys, reach — no ticket

- **`link` (`PeerLink`)**: home-minted `crypto.randomUUID()`
  (`machines.ts:456`), branded string (`wire.ts:65`). One per machine pair;
  pair key is the two machine ids sorted and joined with `" "`
  (`machines.ts:447`), stored in `links: Map<pair, PeerLink>` (`:261`).
- **`key`**: the *other* worker's paired Ed25519 public key, base64url
  string. Source: the pairing key store (`machines.ts:252-254` `keys` map,
  written at join `:622-635`). It doubles as that worker's Iroh endpoint id
  (`wire.ts:191`) because the worker binds its endpoint from its own seed
  the same way the home does (`iroh.ts:58-63` `secretKey(seed)`; home side
  verified byte-identical in `src/machine_iroh.rs:47-54`). Workers therefore
  dial **by endpoint id** (`EndpointAddr::new(id)`, pkarr/relay lookup) —
  there is no Iroh ticket and no address in `PeerCall`.
- **`token` (grant)**: home-minted `randomBytes(32).toString("base64url")`
  (`machines.ts:203` `token()`), one per copy (`:657`) / forward (`:672`).
  Bearer-style capability: receiver checks (link, token) pairs — nothing on
  a link runs without a grant (`wire.ts:191`). Single-transfer: sender
  looks up and **deletes** the receive entry on use (fixture
  `machine-worker.ts:278-280`); `peer-revoke` fails a pending receive with
  `"revoked"` and deletes allow/forward entries (fixture `:303-308`).
- **`reach` strings are home-invite only, never peer**: join strings carry
  `reach: InviteReach[]` = `{type:"url",…} | {type:"iroh", relays?}`
  (`packages/schema/src/machine.ts:157-165`); `"iroh"` dials the join
  string's `home` key (`:157` doc). Peer dialing uses the paired `key`
  directly; no reach entry is consulted.

### 1.4 Who dials whom, and the data plane (the point most often misread)

`Machines.link(from, to)` (`machines.ts:440-475`) is the only place links
are made:

```ts
to.machine.peer({type:"peer-accept",  link: next, key: from.key})
from.machine.peer({type:"peer-connect", link: next, key: to.key})
// concurrency: "unbounded"  (machines.ts:457-463)
```

So the **copy/forward source dials the destination**: `from` =
`peer-connect`, `to` = `peer-accept` (test pin:
`machines.test.ts:904-907` connects carry the receiver's key, accepts the
sender's). Both calls run concurrently; the accept typically waits
(worker-side up to 30 s, `wire.ts:194`) until the connect lands, and both
answer `ok` only once the worker↔worker Iroh connection is up. Either
failing ⇒ `endPair` closes the half-made link on both ends (`:463`).

From then on the home is **out of the data path**:

- copy: `peer-receive{link,token,path}` to `to` and `peer-send{link,token,path}`
  to `from`, concurrently (`machines.ts:660-661`). Bytes flow
  worker↔worker over the Iroh streams; the home only ever sees two `peer`
  acks. Tool doc, verbatim: *"Two paired workers transfer directly"*
  (`tool/plugin/machine.ts:206`), *"each connection … reaches `to`, directly
  between the two machines"* (`:224`).
- forward: `peer-allow{link,token,port:to.port}` to `to`, then
  `peer-forward{link,token,port:from.port}` to `from` (`machines.ts:674-675`).
  The TCP stream is spliced worker↔worker; the home holds only the
  `forwards` map entry `{from,to,token}` (`:698`).
- The Iroh *relay* may still carry the bytes (public n0 or custom relays,
  worker endpoint preset) — that is transport relaying between the two
  worker endpoints, not home relaying; the home's own endpoint, Frames and
  Noise link carry none of it. Contrast the through-server path
  `relayCopy` (`tool/plugin/machine.ts:114-184`), used only when a machine
  is actually this server or a workspace sandbox: chunked `fs read/write`
  RPCs *through* the home — policy-gated, §1.7. Peer copy never uses it.

`Link.serve`/`Link.serveDirect` (`link.ts:391-433`, authenticate at
`:150-166`) are **not** the peer data plane and not the home-side consumer
of peer data: they serve one home↔worker Noise link over an arbitrary
carrier (WS route, home Iroh endpoint `iroh.ts:134-168`, or a direct/
relay-bridged carrier with a pinned `peerKey` and no join secret,
`link.ts:413-415`). The peer links a worker accepts/dials are its own
endpoint business, invisible to `link.ts` entirely.

### 1.5 Home driver peer handling (`driver.ts`)

- **API**: `Interface.peer(request: PeerRequest) -> Effect<void,
  PeerFailed|NotSent|Unknown>` and `Interface.links() -> ReadonlySet<PeerLink>`
  (`driver.ts:227-230`); `PeerRequest` = `PeerCall` minus `req`
  (`:159-160`). Implementation (`:942-961`): offline ⇒ `NotSent` before
  sending; otherwise `sendRequest` (§1.5 core below) with a matcher that
  maps `ok:false` to `PeerFailed{reason: message}`.
- **Shared pending counter**: `sendRequest` (`:371-393`) does
  `requestID = ++req` on the per-driver counter (`let req = 0`, `:336;
  first req is 1`), registers `pending[req]`, sends, awaits one-shot;
  entry deleted on delivery **and** on waiter exit (`:385,392`) — a late/
  duplicate reply matches nothing, silently dropped (`deliverPending`
  `:530-537`, receive `:556-558`). The same counter serves fs, stdin, peer,
  update **and the synthetic peer-close replays** (`:492`). **No timeout**
  on peer waits (only update has one, `UPDATE_DEADLINE` 30 s at `:31,985`);
  link loss fails them `Unknown` (`lose`, `:357-359`).
- **Links set** (per active connection, `Link.links`, `:266`): seeded from
  `hello.links` minus ended links (`:453-456`); on `peer` ok for
  `peer-accept`/`peer-connect` the link is **added**, on `peer-close` ok
  **deleted** — recorded on the *active* link, not the (possibly draining)
  link the call was sent on, before pending deletion so `busy` never dips
  (`:952-957`). Unsolicited `peer-closed` deletes + fires the connection's
  `closed` callback (`:561-565`). `lose()` clears the set (`:360`).
  `links()` returns the active link's set or empty (`:1022`). The set
  counts toward `busy` (`report`, `:325-332`: processes ∪ pending ∪ links
  ∪ draining) — the hibernation-safety signal (`Connection.busy` doc,
  `:187-193`); a live peer link keeps the home from resuming the worker
  connection statelessly.
- **Synthetic peer-close replays on reconnect** (`connect`, `:488-503`):
  `ConnectOptions{closeLinks, linkClosed}` (`:165-171`) — links the home
  ended while the worker was away. After reconcile and *before* the
  message pump starts serving, each stale link gets a fresh `++req`
  `peer-close` sent on the new connection with a special pending entry:
  **any** `peer` reply (ok or not — a worker without Iroh replies
  `ok:false`, and a pending/absent link sends no `peer-closed`) deletes the
  entry and calls `linkClosed(stale)`; `fail` is a no-op (link loss leaves
  it queued upstream). `hello.links` entries in `ended` are excluded from
  the seed set first (`:439,453-456`), so `busy` never counts them.
- **Draining replies**: same-instance replacement keeps the old link
  draining up to `DRAIN_GRACE` 5 s (`:29,507-518`); a `peer` reply arriving
  on a draining link still settles the waiter and records the link on the
  active link (test `machine.test.ts:1532-1552`).

### 1.6 Machines orchestration (`machines.ts`)

All peer policy lives here, above the driver:

- **`link(from,to)`** (`:441-475`): same-machine ⇒ `PeerFailed{"both ends
  are on the same machine"}` (`:443-444`); unpaired end ⇒ `PeerFailed{
  "not paired"}` (`paired`, `:313-320`). Under a per-pair lock: reuse the
  mapped link **iff both workers currently report it up**
  (`from.machine.links().has(current) && to…`, `:452`); otherwise close the
  stale one (`endPair`, `:454`) and mint a new UUID, accept+connect
  concurrently, on error close both, then verify nothing changed
  mid-flight (`unchanged`: same instances, same keys, `:322-327,467-469`;
  else `endPair` + `changed` error `:329-338`).
- **`copy(from,to)`** (`:655-669`): `link()` → mint grant → concurrent
  `peer-receive(to)` + `peer-send(from)`. Error policy: a **lost answer**
  (`Unknown` — link died mid-call) is *not* a failure and does **not**
  revoke ("the transfer goes on between the workers", `:665-667`); any
  other failure/interruption revokes the receive (`PeerFailed` from a
  missing source file ⇒ `peer-revoke`, test `machines.test.ts:927-945`).
- **`forward(from,to)`** (`:670-700`): `link()` → `peer-allow(to)` →
  `peer-forward(from)` → re-check `unchanged` (else revoke both ends +
  `endPair` + `changed`); record forward id (UUID) → `{from,to,token}`.
  On error revoke the far end, and also the near listener if it
  `maybeListening` (interrupted or lost answer, `:230-231,678-685`).
  `unforward(id)` revokes both ends (`:701-710`).
- **`endLinks`/`endedLinks`** (`:340-388`): ending a link first *records*
  it per surviving machine (`recordEndedLinks`, skipping removed
  machines), then best-effort `peer-close` to each with a **5 s**
  `PEER_CLOSE_WAIT` (`:191,371-378`); any *answer* (including
  `PeerFailed` from a no-Iroh worker) forgets it; `NotSent`/`Unknown`/
  timeout keeps it queued for reconnect replay (§1.5). Unsolicited
  `peer-closed` also forgets (`forgetEndedLink` via `linkClosed`,
  `:341-346,569`). Triggered by: pair replacement (`link`, `:454`), failed
  link creation (`:463`), mid-flight change (`:468`), machine **removal**
  (`takeLinks` + record before unlocking, `ensuring endLinks`, `:514-522`),
  and **re-pairing under a new key** (disconnect + record + `endLinks`,
  `:638-646`; old forwards forgotten, `:641`).
- **`connect` replay wiring** (`:557-571`): `Machines.connect` passes
  `closeLinks: [...endedLinks.get(machine)]` and
  `linkClosed: forgetEndedLink` into `driver.connect`. A restarted home
  starts with empty `endedLinks`, so a live link it never ended is left
  alone (test `machines.test.ts:1113-1155`: hello lists a link, home sends
  nothing).

### 1.7 Lifecycle, timeouts, flow control

- **Lifecycle**: `peer-accept`+`peer-connect` (link up, both sides report
  it) → grants (`peer-receive/send` per transfer; `peer-allow/forward`
  per forward; token deletes/eats on use/revoke) → `peer-close` ⇒ worker
  deletes+acks+emits `peer-closed`; remote-initiated end ⇒ unsolicited
  `peer-closed` only. Links **outlive the home connection** (`wire.ts:98`
  *"they outlive the worker's connection to the home"*; fixture `up` set
  persists across `cut`, `machine-worker.ts:103-104,412` hello re-lists
  them) and are reused across reconnects while both ends report them
  (`machines.ts:452`, test `:909-916`).
- **Timeouts**: home `peer()` waits are unbounded (link loss ⇒ `Unknown`);
  worker-side accept timeout 30 s (`wire.ts:194`); home-side revoke/close
  abandonment 5 s (`PEER_CLOSE_WAIT`, `machines.ts:191,311,376`) —
  abandonment only, the worker operation may still complete, hence
  `lostAnswer`/`maybeListening` recovery rules.
- **Flow control/backpressure — home side**: none specific to peer. Peer
  control frames are tiny JSON over the ordered Frames channel (FIFO
  writer, fs-write deprioritisation does not apply, `docs/r42-worker-protocol.md`
  §1.1). The relay bulk gates (`relayPolicy` chunk sizes 64 KiB public /
  256 KiB custom / 4 MiB direct, 1 resp. 4 permits per direction,
  `machines.ts:100-109,266-281`, `transferPolicy` `:539-556`) apply
  **only** to through-server `relayCopy` reads/writes (home↔worker link
  relayed-ness, `:287-294`) — never to direct peer transfers, whose
  chunking/backpressure is inside the external workers' Iroh streams and
  unknowable from this checkout. Home pending map is uncapped (one entry
  per in-flight req); `busy` (§1.5) is the only aggregate signal.

### 1.8 Who consumes peer data home-side? Nobody — by design

No HTTP route, no tool, and no driver queue receives peer payload bytes;
the home's entire peer-visible state is the links set (§1.5) and the
Machines maps (`links`, `forwards`, `endedLinks`, §1.6). The only
user-visible surfaces are the four agent tools
(`tool/plugin/machine.ts:203-252`: `machine.list/copy/move/forward/
unforward`, gated on the machines flag + local environment, `:51`;
two-machine copy short-circuits at `:88-100`, everything else falls back
to through-server `relayCopy`). `machine.move` = copy + source `fs remove`
after the peer ack (`:98`).

### 1.9 Upstream test legs

Peer-* is tested only against the **in-memory fake worker** — no live
sockets: the fixture's peer network is two maps (`waiting`, `receives`,
`allows`, `forwards`, `machine-worker.ts:55-68`) with exact semantics
(accept/connect rendezvous `:266-274`, send/receive token check `:277-296`,
revoke `:303-308`, close emits `peer-closed` `:309-312`).

- `machines.test.ts`: link-once + sender-dials-receiver + reuse across
  reconnect + new-instance relink + remove closes survivor (`:891-925`);
  revoke-on-send-failure (`:927-945`); revoke-on-interrupt (`:947-971`);
  same-machine/unpaired refusals (`:973-992`); lost answer finishes
  transfer, no revoke (`:994-1021`); re-pair disconnects+unlinks+forgets
  forwards (`:1023-1059`); ended-link replay on reconnect (`:1061-1085`);
  live link left alone by a home that never ended it (`:1113-1155`).
  The `driven` harness auto-answers every peer call `ok:true`
  (`:1170-1195`).
- `machine.test.ts`: busy never dips when accept settles into a live link;
  close clears it (`:839-861`); accept reply on a draining link records
  on the active link (`:1532-1552`).
- `tool-machine.test.ts`: `machine.copy/move` over the peer link with
  matching tokens (`:226-265`), through-server fallback asserts **no**
  peer-* sent (`:267-305`), `machine.forward/unforward` (`:307-…`).
- `machine-link.test.ts` / `machine-iroh.test.ts` (server): **zero**
  `peer-*` legs — `peer` there is a generic Noise dialer variable
  (`machine-link.test.ts:255-259` etc.); `machine-iroh.test.ts` covers the
  home endpoint serve/dial only. No upstream live-socket test flips green
  from Rust home peer work alone.

## 2. Rust today (HEAD `e57e80a`): the remainder

| piece | state | citation |
| --- | --- | --- |
| Wire types for peer | **absent** — `machine_wire.rs` has fs (`:171-180` `FileCall`), update (`:258`), spawn/process (`:338-374` `ProcessMsg`, builders `:534-575`); no `PeerCall`/`PeerReply`/`parse_peer*`, no `PeerLink` brand | `src/machine_wire.rs:1-17` header scopes itself to files+spawn legs |
| Driver pending core | present, peer-ready: shared counter (`:348`, doc `:343-345` already anticipates "stdin/peer/replays"), `pending: HashMap<u64, oneshot<Value>>` (`:349`), `call_raw` (`:540-587`) exactly mirrors `sendRequest` (offline ⇒ `Offline` before alloc, waiter-drop cleanup `:558-570`, lost ⇒ `Lost`); `call_update` (`:664-674`) is the template a `peer_call` copies | `src/machine_driver.rs:343-358,540-587,664-674` |
| Reply dispatch | `deliver_value` routes only `fs\|update` (RPC) + process family; `peer`/`peer-closed` fall through to `false` (`:519-521`) | `src/machine_driver.rs:514-533` |
| Tunnel dispatch + echo | `deliver_machine_app` admits only `fs\|update` + process (`:3023-3026`); responder echo-suppression list is `update\|fs\|started\|failed\|output\|exit\|stdin` (`:4042-4050`) — **`peer` and `peer-closed` are echoed verbatim** back to the worker, pinned by test (`:6372-6382`: `{"type":"peer-closed","link":"l1"}` echoed). Comments name this the documented `peer-*` remainder (`:3013,4032`) | `src/tunnel_ws.rs:3000-3039,4021-4052,6372-6382` |
| `hello.links` | parsed (`:3341,3433-3434`) and stored on the socket entry (`:2895`), readable via `live_machine_hello` (`:2945-2952`) — but `claim_link_socket_machine` forwards only `capabilities`+`processes` to the driver (`:2887-2914`); links never reach the driver, there is no links set, no `busy` | `src/tunnel_ws.rs:2882-2916,3326-3344` |
| Ended-link replay | absent: no `endedLinks`, no `closeLinks`/`linkClosed` options; `machine_remove` just closes the socket (`src/routes_misc.rs:13896-13900`), so a survivor worker keeps a zombie link forever; re-pair (`record_proven_worker_key`, `src/routes_misc.rs:13434-13437`) just overwrites the key with no disconnect/unlink | `src/routes_misc.rs:13358-13378,13434-13475,13883-13904` |
| Iroh endpoints | home-only, as upstream home: singleton home endpoint bound from home seed (`src/machine_iroh.rs:117-130`, ALPN `opencode-link/1` `:34-35`), by-id dial helper (`:152-167`, `dial_reach` dials the *home*), loopback test binder (`:137-146`); serve loop `spawn_machine_iroh_serve` (`src/tunnel_ws.rs:4503-4550`). No worker endpoint, no peer ALPN — and none needed home-side (§1.4); Rust `bind_loopback`+`dial_endpoint` show a second endpoint *could* be bound, but that would be implementing a worker, not the home | `src/machine_iroh.rs:1-23,109-167` |
| Paired key (the `key` arg source) | present: `MachineRecord.worker_key: Option<String>` base64url, persisted at join/accept (`src/routes_misc.rs:13364-13368,13466-13471`, `machine_link_accepted` `:13448-13475`) | `src/routes_misc.rs:13358-13368` |
| Consumer (copy/forward tools) | **absent**: no `machine.copy/move/forward/unforward` tool in Rust (grep `src/tools.rs`: machine handling is cwd-prefix validation only); driver callers today are fs read/list routes and shell spawn (`src/routes_misc.rs:8704,14428,14479`). Matches upstream HTTP (also none) — the gap is the tool plugin, not routes | `docs/r42-worker-protocol.md:284-286` (upstream HTTP surface) |

Net shaping: everything peer-* needs *at the driver* (`call_raw`, counter,
pending, deliver, hello seed plumbing) already exists; what's missing is
(a) wire types + dispatch (S), (b) links-set bookkeeping (S), (c) Machines
orchestration + replay (M), (d) the tool consumer (M–L), (e) the worker
data plane (external, not this repo).

## 3. Data-plane clarification (one paragraph, for the record)

Home relays control only. `peer-accept`/`peer-connect` instruct two
workers to open a direct Iroh connection to each other's endpoint id
(their paired keys); file bytes (`peer-send`/`peer-receive`) and TCP
streams (`peer-forward`/`peer-allow`) then flow worker↔worker, possibly
over Iroh relays as transport but never through the home's Frames/Noise
link, endpoint, or process. The Rust binary in this repo is the home: it
binds only the home endpoint (`src/machine_iroh.rs:117-130`) and serves
worker→home links (`src/tunnel_ws.rs:4503+`); worker-to-worker would
require worker-side Iroh **in the worker program**, which is not Rust-home
code and not in the upstream core tree at all (§1.4, §1.9). Any Rust test
of copy/forward *semantics* must therefore fake the data plane in-process
(upstream fixture pattern, §1.9), exactly as upstream's own tests do.

## 4. Bounded plan

### P1 — home dispatch only (S, ≤1 d): wire + `peer_call` + links set + un-echo

Exact first-leg spec in §6. No Machines orchestration, no replay, no HTTP,
no tools. Removes the live echo bug and gives any future consumer a
correct substrate.

### P2 — Machines orchestration + replay (M, 2–4 d, on P1)

Pair map + per-pair lock (Rust: keyed mutex or single registry mutex),
`paired()` key lookup via a new `MachineRecord.worker_key` accessor,
token mint (32 random bytes → base64url; reuse existing `random_bytes`/
`base64url` helpers in `src/routes_misc.rs:13694,13835`), `link()` reuse
check against drivers' links sets, concurrent accept+connect (tokio
`join!`), `copy`/`forward`/`unforward` with the `lostAnswer`/
`maybeListening`/`unchanged`/`changed` rules (§1.6), `revoke` bounded 5 s,
`endedLinks` record on remove/re-pair/stale-pair, and replay: at
hello-accept (`claim_link_socket_machine` / `machine_link_accepted`
point, `src/tunnel_ws.rs:2882-2916`), for each ended link spawn a
fire-and-forget `peer_call(peer-close)` whose completion (Ok **or**
`PeerFailed`) forgets the link, `Lost` keeps it queued; unsolicited
`peer-closed` delivery also forgets (driver callback — a per-driver
`closed_hook: Mutex<Option<Arc<dyn Fn(&str)+Send+Sync>>>` set by the
registry, or a closed-events queue the registry drains; upstream shape is
the callback, `driver.ts:170,445,497,563`). `machine_remove`
(`src/routes_misc.rs:13883-13904`) and key replacement must record ended
links *before* closing/unlinking, mirroring `machines.ts:514-522,642-646`.

### P3 — tool consumer (M–L, separate decision)

Rust `machine.copy/move/forward/unforward` tools (namespace `machine`)
with permission/FileAccess equivalents, two-machine direct path calling
P2 `copy`/`forward`, server-involved path falling back to through-server
chunked fs (ranged `FileCall::Read` exists, `src/machine_wire.rs:176`;
whole-file `fs_call` read/write already routed, `src/routes_misc.rs:14428`).
This is tool-infra work, not peer work; it is also the only slice a user
can observe.

### P4 — worker data plane (L+, **not this repo**)

Real `opencode-worker` peer Iroh implementation (endpoint lifecycle,
accept/connect rendezvous with 30 s accept timeout, atomic receive,
forward listeners, stream splicing, ALPN/protocol). Blocked on the
external worker; home-side Rust cannot implement or verify it. In-repo
equivalent is test-only fake (§5).

Explicit non-goals for P1/P2: no new HTTP routes (upstream has none), no
`tunnel_mux` changes (wrong protocol family, `docs/r42-worker-protocol.md`
§2.2), no home endpoint changes (peer dialing is worker-side), no
`busy`/hibernation callback (Rust driver has no such consumer yet — note
as deviation if P2 lands; upstream `busy` only matters to keep a
hibernatable endpoint from resuming statelessly).

## 5. Test strategy

Existing Rust harnesses, no new infra: `fake_driver` (in-process channel +
`deliver_app`, `src/machine_driver.rs:1270-1275`, pattern at `:1291+`) and
the snow initiator pair (`src/tunnel_ws.rs:6148-6227` `frames_encrypt`/
`link_start`/`link_admitted`, echo test at `:6372-6382`).

- **P1 unit (`machine_driver` tests, fake_driver):** table-drive all 8
  `to_wire` shapes exact-JSON; interleave fs+peer+update calls asserting
  shared req sequence 1,2,3…; `ok:true` settles, `ok:false` ⇒
  `PeerFailed{reason}` verbatim; offline ⇒ `NotSent` and **no frame sent,
  req not consumed** (mirrors `call_raw` alloc order, `:549-552`);
  `conn_lost` mid-peer ⇒ `Unknown`; duplicate/late `peer` reply returns
  `false`, link stays open; accept/connect ok adds to `links()`, close ok
  and unsolicited `peer-closed` remove; seed from hello links; `lose`
  clears. Assert worker→home `peer` reply with wrong type for the pending
  call (e.g. fs reply to a peer req) follows upstream `match` semantics —
  note Rust `call_raw` is type-agnostic (raw Value), so `peer_call` must
  re-check `type=="peer"` itself, as `fs_call` re-parses (§2 template).
- **P1 unit (`tunnel_ws` responder):** flip the `:6372-6382` leg —
  `peer-closed` (and a canned `peer` reply) must produce
  `reply.send.is_empty()` (suppressed, captured for delivery), `ping`
  still echoes. Two-initiator snow pair: two workers joined as two
  machines, home `peer_call`s cross-answer via the initiators (the
  "two fake workers + home" shape without sockets).
- **P2 unit (in-process pair, mirrors `machines.test.ts:1170-1195`
  `driven` + fixture `:258-314`):** two `fake_driver`s + a scripted
  peer-network in the test (waiting/receives maps) answering through
  `deliver_app`; assert link-once reuse, sender-dials-receiver keys,
  revoke on send failure, lost-answer no-revoke (drop the `peer-send`
  reply, deliver file anyway, cut link ⇒ `Unknown` but bytes landed),
  remove/re-pair ⇒ survivor gets `peer-close` ⇒ `peer-closed` ⇒ forgotten,
  reconnect replay of ended links, live-link-left-alone. A fake-worker
  data plane in the test (files map per worker) proves copy semantics
  byte-for-byte end-to-end *in process*.
- **Black-box:** none available for P1/P2 (no HTTP trigger exists upstream
  either) — say so in the change. P3 gives the first black-box leg (tool
  call through a session). Upstream machine-link/iroh test files stay
  structurally unaffected (§1.9); do not chase shim greens for peer.

## 6. Verdict

**Implement P1 now (home dispatch only); defer P2 until a consumer is
scheduled; P3/P4 are separate/external.** Rationale: P1 is S, sits on the
proven `call_raw` substrate, fixes a live wire bug (echoed `peer-closed`),
and is fully testable with existing harnesses — while P2's replay
machinery has no producer until remove/re-pair recording lands with it,
and no caller until P3. Landing P1 alone must not be described as
"peer links working": no byte moves worker↔worker until the external
worker does it, and no Rust user surface exists until P3.

### Exact first-leg spec (P1)

1. `src/machine_wire.rs`: `PeerCall` enum (8 variants mirroring
   `wire.ts:193-210`), `to_wire(req) -> Value` exact JSON (port validated
   `1..=65535` at construction; `peer-revoke` carries no `link`),
   `parse_peer_reply(&Value) -> Option<PeerReply{req, ok, message:
   Option<String>}>` (strict: `ok:false` requires string `message`,
   `ok:true` requires its absence tolerated like `wire.ts:154-155` —
   upstream variant has no `message` key; mirror `parse_process_reply`
   leniency noted at `src/machine_wire.rs:417-426`), `parse_peer_closed
   (&Value) -> Option<String>` (link string).
2. `src/machine_driver.rs`: `PeerError::{PeerFailed{reason}, NotSent,
   Unknown}`; `peer_call(self: &Arc<Self>, call: PeerCall) ->
   Result<(), PeerError>` via `call_raw(..., None)` (no timeout, §1.5),
   mapping `Offline→NotSent`, `Lost→Unknown`, reply re-checked
   `type=="peer"` else `PeerFailed{"unexpected reply"}`-style failure
   (document choice; upstream matcher returns `undefined` and keeps
   waiting — Rust raw-Value core cannot keep waiting, deviation to note,
   same class as the malformed-spawn deviation at
   `src/tunnel_ws.rs:3009-3012`). On ok: accept/connect ⇒
   `links.insert`, close ⇒ `links.remove`, applied to the driver's
   current set before returning (`driver.ts:956-957`). Add
   `links: Mutex<HashSet<String>>` + `links()` + `set_links_seed(Vec<String>)`
   (hello seed, driver.ts:453-456 minus nothing in P1 — no ended set yet),
   cleared in `lose()` (`src/machine_driver.rs:440-462`).
   `deliver_value`: add `"peer"` to the RPC match (`:519`) and a
   `peer-closed` branch before it: parse ⇒ `links.remove(link)`, return
   true (consumed); malformed ⇒ false (dropped, never echoed — tunnel
   suppression is by type).
3. `src/tunnel_ws.rs`: `deliver_machine_app` (`:3023-3026`) admit
   `peer`/`peer-closed` to the driver; responder suppression list
   (`:4042-4045`) add both; `claim_link_socket_machine` (`:2887-2914`)
   also pass `hello.links` to `driver.set_links_seed` next to
   capabilities/processes. Update the `:6372-6382` test (peer-closed
   suppressed; ping still echoes) and the remainder comments (`:3013`,
   `:4032`: remainder now `ping`, …).
4. Acceptance: §5 P1 tests green; req-sequence interleave pinned
   (fs=1, peer=2, update=3 on one machine); no other behavior change
   (echo for unknown types unchanged, garbage legs unchanged).
   Explicit non-goals stated in the change: no Machines copy/forward, no
   ended-link replay, no HTTP/tools, no worker changes.

Deferred-leg triggers to schedule P2: a dated decision to build the Rust
`machine.*` tool namespace (P3), or a real-worker interop report showing
zombie peer links after machine removal (which would pull just the
remove/re-pair recording + replay half of P2 forward).

# R42 worker protocol over the Noise Link: upstream reconstruction + Rust gap + first-leg spec

Scope: research only, new file `docs/r42-worker-protocol.md`. No code edits, no
cargo builds. Sources: upstream checkout `/tmp/opencode/upstream`
(`packages/core/src/machine/*`, `environment/*`, `packages/server/src/handlers/machine.ts`,
`packages/server/test/machine-link.test.ts`, `packages/core/test/fixture/machine-worker.ts`)
and Rust HEAD `a29c5a5` (`src/tunnel_ws.rs`, `src/tunnel_mux.rs`, `src/machine_noise.rs`,
`src/routes_misc.rs`, `tests/official_experimental.rs`).
**Working-tree caveat:** a parallel session's uncommitted `src/tunnel_ws.rs`
diff landed mid-round (+232 lines below old `:2793`: `LinkKeepalive` 30 s
ping/terminate state machine wired into `machine_link_ws_run`, plus
same-machine socket replacement via `claim_link_socket_machine`). Citations
below are `a29c5a5` unless a row says otherwise; `tunnel_ws.rs` line numbers
after `:2793` have shifted (echo is now `:3685–3695`, run loop `:3784`), symbol
names are given for relocation. Context:
`docs/r41-machine-link.md` blocker #1 (lines 90, 77–78), `docs/r36-final-assessment.md`
rows 9–10 (lines 47–48).

## 0. Live probe (this round, read-only)

Isolated Rust (`OPENCODE_RUST_PORT=14442`, DB/directory under
`/tmp/opencode/r42-worker/`, `OPENCODE_FLAGS=machines`, password `secret`) + a bun
script driving upstream's own `Link.dial` + `Frames.write/read`
(`/tmp/opencode/upstream/packages/core/src/machine/link.ts:473`,
`frames.ts:52,77`) as the worker initiator: machine add → join decode → Noise XX →
welcome `r42probe` → protocol-3 hello accepted, then four post-hello JSON messages
each **echoed verbatim** by Rust:

```text
ping      {"type":"ping"}                                                    -> echoed
fs-write  {"type":"fs","req":1,"call":"write","path":"/note",...}           -> echoed
started   {"type":"started","id":"p1","pid":1000}                           -> echoed
start     {"type":"start","id":"p2","argv":["/bin/echo","x"],...}           -> echoed
```

Rust never initiates a worker-protocol message and never dispatches on `type`.
Server killed by pid after; curl to 14442 returns `000` (port free). This matches
the code: the post-hello branch is an echo stand-in (`src/tunnel_ws.rs:3560–3572` at `a29c5a5`, now `:3685–3695`).

One accidental early probe note: `./target/debug/opencode-rust --help` boots a
server (args other than `--port` are ignored); it was timeout-killed, port 4096
verified free, no other session's processes touched.

## 1. (a) Upstream protocol, exact

### 1.1 Stack (bottom to top)

```text
WebSocket binary messages (handlers/machine.ts carrier, :244)
  = Noise XX handshake, then one Noise transport message per carrier message
    (link.ts:24–28; welcome is the first transport message, raw name bytes)
  = Frames pieces: tag byte 0x00 final / 0x01 more (exactly 65,518 B payload),
    0x01 pieces in order reassemble one application message (frames.ts:7–15,52–90)
  = one wire.ts message: UTF-8 JSON, bytes fields standard base64 (wire.ts:6–9, `Bytes` :9–26)
```

Transport facts the home side must keep: `MIN_FRAME=16`, `MAX_FRAME=65,535`,
`PIECE=65,518`, `MAX_MESSAGE=160 MiB` of JSON per application message
(`frames.ts:20–30`); per-direction rekey every `2^20` transport messages, welcome
included (`link.ts:57–58`, `frames.ts:183–206`); every decrypt/reassemble/decode
failure ends the link silently — nothing is skipped or answered (`frames.ts:13–15`).
One writer fiber + FIFO outbox per direction; pieces of two messages never
interleave (`frames.ts:105–118`); `fs write|append` payloads over 16 KiB are
deprioritised behind all other `ToWorker` messages (`link.ts:59–65,318`).

### 1.2 Connection establishment (already mirrored Rust-side, for reference)

Noise XX, worker-initiator: msg1 32 B ephemeral; msg2 192 B
`home_key‖sign(home, "opencode-link-v1/home:"‖home_static‖h1)`;
msg3 193 B `worker_key‖sign(worker,"opencode-link-v1/machine:"‖worker_static‖h2)‖flag‖secret`
(`link.ts:18–28,435–461`; dial side `:473–499`). Authenticate: paired key =
reconnect whatever the secret; unknown key needs a valid join secret, spent on
the try (`link.ts:156–166`; `machines.ts:597–648`, spend at `:613–614`). Welcome =
machine name as first raw transport message (`link.ts:459`). Then the worker's
first Frames message must be `hello` (`link.ts:224–261`); a second hello anywhere
later fails decode and ends the link (`link.ts:542–549`). Hello shape
(`wire.ts:75–105`): `{type:"hello", protocol:3, os, arch, home, shell?, instance,
processes:[{id,pid,bytes,state:"running"|"exited",code?|signal?}], links?, version?,
capabilities?}`. `protocol` is the literal `3` (`wire.ts:78`); mismatch gets a
best-effort `hello-refused` hint `{reason:"protocol-mismatch", minProtocol:3,
maxProtocol:3, recommendedVersion:"0.2.0" if worker older}` then close
(`link.ts:242–258`, test expectation `machine-link.test.ts:893–899`). The hello
names no machine — identity comes from the handshake (`wire.ts:71–74`), rechecked
against the machine's current key at serve time (`machines.ts:557–562`).

### 1.3 Wire messages (`packages/core/src/machine/wire.ts`)

Two unions over the same Frames channel. Correlation is by embedded id, never by
order: RPCs carry `req` (per-machine counter, see §1.4); processes carry `id`
(home-minted UUID, `wire.ts:28–29`, driver `:624`).

`ToWorker` (home → worker), `wire.ts:212–251`:

| type | fields | answered by |
| --- | --- | --- |
| `start` | `id, argv[], cwd, env{str:str}, stdin:bool, outputFile?` | `started{id,pid}` or `failed{id,request:"start",message}` — **no `req`** |
| `stdin` | `id, req, data: Bytes\|null` (null = EOF, never replayed) | `stdin{id,req,ok:true}` / `{…,ok:false,message}` |
| `attach` | `id, from` (byte offset to resume output from) | none directly; `output` stream then `exit`, or `failed{request:"attach"}` |
| `kill` | `id, signal: SIGTERM\|SIGKILL\|SIGINT` (`wire.ts:37–38`) | none; `exit` follows, or `failed{request:"kill"}` |
| `release` | `id` — home has the exit; worker may forget process+output | none |
| `fs` (`FileCall`, `:176–187`) | `req` + one of: `stat\|list\|remove\|mkdir{path}`; `read{path,range?{offset,length}}`; `write\|append{path,bytes}`; `move{from,to}` | `fs{req,ok,result\|error}` (§1.5) |
| `peer-*` (8 calls, `:193–210`) | `req,link,key/token/path/port…` | `peer{req,ok,message?}`; link end unsolicited `peer-closed{link}` |
| `update` | `req?,version,mode?` | `update{req?,ok,state?,…}` then progress with same/no req |
| `hello-refused` | `reason,minProtocol?,maxProtocol?,recommendedVersion?` | terminal hint before close |

`FromWorker` (worker → home), `wire.ts:112–172` (excluding `hello`):

- `started{id,pid}`, `failed{id,request:"start"|"attach"|"kill",message}`
- `output{id,offset,stream:"stdout"|"stderr",data:Bytes}` — `offset` = position of
  `data[0]` in the merged stdout+stderr byte stream (`:122`)
- `stdin{…}` replies above; `exit{id,bytes, code:int, lines?,outputError?}` or
  `{…,code:null,signal,lines?,outputError?}` (`:56–60,138–139`) — `bytes` is the
  total merged byte count, `lines/outputError` only meaningful for `outputFile` runs
- `fs` replies, `peer`/`peer-closed`, `update` progress (above)

### 1.4 Home-side driver: ids, call semantics (`packages/core/src/machine/driver.ts`)

`Machine.make(id)` (`:316`) is the home driver. One instance per machine for the
process lifetime; processes survive reconnects (`machines.ts:249–250`).

- **RPC core** `sendRequest` (`driver.ts:371–393`): `req = ++counter` (counter
  starts 0 per driver instance, `:336`, so first req is 1; shared by fs, stdin,
  peer, update, and the synthetic peer-close replays at `:492`). Registers
  `pending[req]`, sends, awaits a one-shot; the entry is deleted on delivery
  **and** on waiter exit (`:385,392`), so a late/duplicate reply with that `req`
  matches nothing and is silently dropped (`deliverPending` `:530–537`, receive
  `:556–558`). No timeout on fs/stdin/peer waits — only link loss fails them
  (`Unknown`, `:357–359`).
- **Files** `call()` (`:895–940`) sends `{type:"fs",req,…}` and post-validates the
  reply (§1.5). Pre-send rejections: offline → `Failed{cause:NotSent, transient}`
  (`:898–906`); invalid read range → `Failed{"Invalid read range"}` (`:908–910`,
  `isValidReadRange` `environment/files.ts:14–15`); encoded JSON over
  `MAX_MESSAGE` → `Failed` before sending, sized exactly incl. base64 expansion
  (`:883–892,911–918`).
- **Spawn** `startProcess` (`:613–709`): mints `ProcessID=crypto.randomUUID()`,
  registers the process and sends `start` in one synchronous step on the current
  link (`:672–685`); `env` is the call's env only — the server's env never crosses
  (`:663–666`); waits `started`(pid) racing link-loss + `START_GRACE` 15 s →
  `Unknown` (`:698–707`, `:27`). `outputFile` requires worker capability
  `"output-file"` in hello (`:676–681`). Output handling (`:589–600`): chunks at
  or before `delivered` are deduped by offset; a chunk starting past `delivered`
  means a gap → ignored, and `exit` with `bytes > delivered` triggers a re-`attach`
  from `delivered` instead of resolving (`:601–605`). Queues: stdout/stderr/all
  with a one-shot merged-vs-separate view choice; reading both views fails
  (`:809–828`). `failed` handling (`:572–588`): start→settle error; kill→re-attach
  (exit may never have arrived); attach→kill SIGKILL + release + `ProcessLost{Refused}`.
  On settled exit the home sends `release` and deletes the process (`:606–609`).
- **Stdin** (`:746–791`): each write is its own `stdin` RPC, chunked at 64 KiB
  (`:33,784–789`), one pending stdin RPC per process (`:750–755`), EOF is
  `write(null)` (`:790`); `NotSent`/`Unknown` on the stdin stream stops the process
  (`:802–804`) — unacknowledged input is never replayed.
- **Spawner surface** (`:711–850`): piped commands, `shell:true`, extra fds,
  missing cwd, other stdin modes, non-listed kill signals are `unsupported`
  (`:713–725`); handle exposes `pid, exitCode, isRunning, kill, stdin, stdout,
  stderr, all` (`:829–848`); `exitCode` maps `code:null` to `KilledBySignal`
  (`:831–837`). `spawnToFile` (`:852–880`) is the same `start` with `outputFile`,
  no output queues.
- **Connect/reconcile** (`:427–526`): newer connection replaces the old. Same
  `instance` (hello `:90`): previous link drains up to `DRAIN_GRACE` 5 s for
  in-flight RPC replies (`:28–29,507–518`), known processes re-`attach` from
  `delivered` (`:470–474`). New instance: previous lost immediately (`:432–435`).
  Processes listed in hello but unknown at home: `kill SIGKILL` if running +
  `release` (`:462–466`). Started-but-unlisted after reconnect: `NotSent` (same
  instance, retry-safe) / `Unknown` (restarted) / `ProcessLost{Restarted|Missing}`
  if `started` had settled (`:478–484`). Outstanding `peer-close` replays ride
  the same req counter (`:491–503`).
- **Environment/Files/Spawner interfaces** the driver presents:
  `Environment.Interface{files, spawner, spawnToFile, path, shell, home, …}`
  (`environment/index.ts:89–100`); `FilesImpl` is exactly 8 ops —
  `read(path,range?), write, stat, list, remove, move, mkdir, append`
  (`environment/files.ts:17–38`) — wired 1:1 to the 8 `FileCall`s at
  `driver.ts:1038–1048`, which makes `makeFiles` skip the process-backed
  fallbacks (`environment/exec-defaults.ts:259–261`). Path rules/shell/case
  come from the newest hello (`driver.ts:153–157,1054–1062`); `home` resolves
  from hello (`:1051`). `Machines.get(id)` returns this environment connected or
  not; calls on an offline machine fail `NotSent` (`machines.ts:130–131,530–534`).
  `Machines.connect(id, connection)` is called by the endpoint after `Link.serve`
  (`handlers/machine.ts:360–379`); endpoint also forks keepalive: ping every
  30 s, terminate after a full silent interval (`handlers/machine.ts:278–294`).

### 1.5 Error mapping (files), exact

Worker fs error union (`wire.ts:145–152`): `{kind:"not_found"|"failed",message}` or
`{kind:"wrong_kind",message,actual:FileType}`,
`FileType = file|directory|symlink|other` (`schema/environment.ts:23`).
Home mapping (`driver.ts:310–313,924–940`):

| worker reply | `stat`/`move` | `list`/`read` | `write`/`append`/`remove`/`mkdir` |
| --- | --- | --- | --- |
| `not_found` | `NotFound{path}` | `NotFound{path}` | `Failed{cause:Error(message)}` |
| `wrong_kind` | `Failed{…}` | `WrongKind{path,actual}` | `Failed{…}` |
| `failed` | `Failed{cause:Error(message)}` | same | same |
| `ok:true`, wrong result shape (`matchesReply`, `:292–307`) | `Failed{"Worker answered {call} with an unexpected result"}` | same | same (write-class success result must be `null`) |

Link-level: offline → `Failed{cause:NotSent,transient:true iff Disconnected}`
(`:898–906`); lost mid-call → pending fails `Unknown` → `Failed{transient:true}`
(`:923`). HTTP translation (for the Rust routes that already exist):
`NotFound`/`WrongKind` → 404 `FileNotFoundError`; `Failed` transient or
`NotSent` → 503 offline; other `Failed` → 409 `ConflictError`, or 403
`ForbiddenError` when the cause matches `/EACCES|EPERM|permission denied|access is denied/i`
(`handlers/machine.ts:517–547`).

### 1.6 Cancel semantics — there is no cancel frame

No `cancel` type exists in `wire.ts` (grep over `machine/*.ts` +
`environment/*.ts`: zero hits). Cancellation is four distinct local acts:

1. **RPC waiter dropped/interrupted** (fs read, stdin write, update, peer):
   pending entry deleted, late reply ignored, **worker operation continues**
   (an interrupted `fs write` may still land). `driver.ts:392,530–558`.
2. **Process kill**: `kill{signal}`; the home repeats it on every connection
   that becomes current until `exit` or detach — a kill is safe to repeat
   (`driver.ts:634–647`). Signal must be `SIGTERM|SIGKILL|SIGINT` (`:650`).
   `forceKillAfter` (default 3 s on scope release,
   `util/cross-spawn-spawner.ts:39` at driver `:687`) escalates to SIGKILL
   (`:648–656`). Scope close kills but races link-loss and never waits for an
   absent machine (`:686–697`).
3. **Release**: after exit / failed attach / unknown-listed cleanup (§1.4).
4. **Link loss**: pending RPCs fail `Unknown` ("may or may not have started",
   `:69–73`); processes settle per §1.4 reconcile rules; output queues fail
   (`:395–403`).

### 1.7 Test legs that exercise this (T1/T2)

`machine-link.test.ts:377–405` (T1): `get().spawner.spawn(/bin/echo)` (`:388`) →
fake worker records argv/cwd, `print`+`exit(0)` → handle streams/exitCode
(`:389–394`); then 1 MiB `files.write` + both-side `files.read` (~22 Frames
pieces each way, `:396–400`). `:407–433` (T2): same key reconnects **without**
secret (`:417`), `files.write` (`:420`), spent secret refused (`:424–431`).
Second-connection spawn at `:758–792` (spawn must land on the *second* fake
worker, first gets nothing). The fake worker (`core/test/fixture/machine-worker.ts`)
is the executable spec for the worker side: `start`→`started` (`:152–230`),
fs dispatch incl. error-kind mapping (`:232–256,321–342`), stdin ok/Broken-pipe
(`:358–365`), kill/attach (`:367–373`), hello with processes (`:398–415`).

## 2. (b) Gap analysis vs Rust today

### 2.1 What Rust has

| piece | state | citation |
| --- | --- | --- |
| Noise XX responder, lengths, rekey 2^20 | done (snow) | `src/machine_noise.rs:139–158`; snapshot-key limitation `:69–83` |
| Handshake+welcome+hello parse+`hello-refused`+2nd-hello refuse | done, protocol-3 only served | `src/tunnel_ws.rs:3120–3146,3470–3607` |
| Frames reassembly/encryption, `MAX_MESSAGE` 160 MiB, piece cap | done | `src/tunnel_ws.rs:3102–3104,3400–3418,3529–3572` |
| Post-hello application handling | **echo verbatim** (any JSON incl. `start`/`fs`) | `src/tunnel_ws.rs:3560–3572` (`a29c5a5`); live probe §0 |
| Handshake cap 32, pre-upgrade 503, 10 s pre-hello timeout, shutdown close | done | `src/tunnel_ws.rs:2744,3639–3814`; `src/routes_misc.rs:12971–13017` |
| Keepalive ping/terminate (30 s) | **absent at `a29c5a5`** (Ping/Pong ignored, no timer); parallel uncommitted diff adds `LinkKeepalive` + wiring — recheck at integration | `src/tunnel_ws.rs` old `:3771` (cf. upstream `handlers/machine.ts:278–294`) |
| Paired-key persistence | **absent in route wiring**: `paired: Vec::new()` always; `MachineRecord` has no worker-key field; invite never spent; `machine_list` always `unpaired` | `src/routes_misc.rs:13011–13015,13044–13050,13227–13236` (responder supports paired at `tunnel_ws.rs:2886–2898`, unreachable) |
| `LinkHello` fields | subset: protocol/os/arch/home/instance/version only; no `shell`, `capabilities`, `processes[]` detail, `links[]` | `src/tunnel_ws.rs:2973–2984,3025–3061` |
| Protocol range | accepts 3 **and 4** in parser, hint advertises max 4, then silently refuses 4; upstream is literal 3 / hint 3/3 | `src/tunnel_ws.rs:2838–2840,3036–3042,3578–3581,3593–3594` vs `wire.ts:78`, `link.ts:247–248` |
| Typed worker messages (`ToWorker`/`FromWorker`) | **none** — grep: no `start`/`fs`/`started` handling anywhere in `src/` | §0 probe + code read |
| Machine registry / driver (`Machines.get().spawner/files` equivalent) | **none**; HTTP machine file read/list resolve to a local directory alias; `machine_update` is a canned 503; shell tool with `machine:` cwd returns unavailable | `src/routes_misc.rs:13040,13678+,13406–13413,8449–8452` |
| Outbound injection into a live link | none: responder is synchronous `handle_carrier_message -> reply`; run loop only sends replies to inbound messages | `src/tunnel_ws.rs:3422–3429,3779–3814` |

### 2.2 Can worker requests ride `StreamMux` (`src/tunnel_mux.rs`)?

**No — wrong protocol family, and unnecessary.** `tunnel_mux.rs` is the browser
tunnel's `StreamWire` (`plugin-browser/src/stream-wire.ts`): 10-byte header,
OPEN/DATA/WINDOW_UPDATE/FIN/RESET streams to TCP ports (`tunnel_mux.rs:6–29,123–136,201–238`),
typed and complete for *that* surface. The worker protocol (protocol 3) has no
streams at all: one ordered Frames channel multiplexed by `req` (RPC) and `id`
(process) — §1.4. A worker speaking `wire.ts` JSON cannot be spoken to in
StreamWire frames; the fake worker and any real `opencode-worker` expect
`start`/`fs` JSON. Rust's comments about a future protocol-4 "mux-v1"
(`tunnel_ws.rs:2836–2837,3143–3146`) refer to an upstream mux that **does not
exist in this checkout's core machine code** (grep: no mux under
`packages/core/src/machine/`); do not assume it equals browser StreamWire.
Conclusion: implement worker messages as typed serde enums over the existing
Frames codec in `MachineLinkResponder`; leave `tunnel_mux` untouched.

Are link frames "already typed"? Transport yes (Noise lengths
`machine_noise.rs:139–151`, Frames tag/piece rules `tunnel_ws.rs:3102,3540–3545`),
application no: post-hello payloads are opaque `Vec<u8>` echoed
(`tunnel_ws.rs:3556–3572`). The only typed app message is the hello parser.

### 2.3 Architectural consequence (why r41 T1/T2 cannot pass Rust-only)

In the ungated shim harness, `Machines.get()` is a TS fake whose
`files`/`spawner` die in-process (`routes.ts` shim, r41 lines 44–46,77–78)
**before any Rust call exists**, and the shim bridge pumps only ciphertext
between the downstream socket and Rust — TS cannot inject a plaintext `start`
into Rust's Noise link. So: Rust must gain (i) the home driver and (ii) *some*
trigger surface a caller can invoke. The trigger-surface choice is the main
design decision (§4.1); it does not exist upstream as HTTP (upstream machine
HTTP surface is only list/add/remove/update/file-ticket/file-read/file-list —
`handlers/machine.ts:549–748`).

## 3. (c) Bounded plan per leg (S ≤ ~1 d, M ≈ 2–4 d, L ≈ 1–2 wk, one agent)

### Leg F — files (`fs` RPC, 8 ops)

| sub-leg | size | content |
| --- | --- | --- |
| F1 wire types + `call()` | S | serde `ToWorker::Fs`/`FromWorker::Fs` (§4.3), pending map, req counter, §1.5 mapping incl. `matchesReply`/`allowsRefusal`, `MAX_MESSAGE` precheck, invalid-range check |
| F2 registry + injection | M | per-machine connection registry (§4.4), responder outbound queue + run-loop select wakeup, register on hello-accept / unregister on exit, `lose()` = pending→`Unknown`, offline→`Failed{transient}` |
| F3 HTTP read/list reroute | M | `machine_file_read/list`: if registry has a live link for the machine, call driver (`read` whole-file first leg; `list` direct) and map errors per `handlers/machine.ts:517–547`; else keep today's local alias (documented deviation) |
| F4 paired persistence (prereq for reconnect) | S–M | persist proven worker key on join into `MachineRecord`, spend invite on join, pass `paired` snapshot at upgrade, `machine_list` status from registry (`online`/`offline`/`unpaired`) |

Not in F: ranged streaming reads (`readAhead`, `environment/files.ts:118–156`;
upstream HTTP file-read probes 1 byte then ranges, `handlers/machine.ts:572–604`)
— whole-file `read` is wire-identical, only memory/latency differs; cap is
`MAX_MESSAGE` by construction. Priority lanes (§1.1) also deferred: synchronous
FIFO encrypt is correct, just unprioritised.

### Leg S — spawn (`start`/`output`/`exit`/`kill`/`attach`/`release`/`stdin`)

| sub-leg | size | content |
| --- | --- | --- |
| S1 core lifecycle | M | process table, `started`/`exit` oneshots, spawn handle (pid/exitCode/isRunning), output queues with offset dedup + merged/separate view rule, `exit` gap→re-attach, `release` on exit, spawner restrictions (`driver.ts:713–725` list) |
| S2 stdin RPC | S (on F1) | `stdin{req}` pending variant keyed by process, 64 KiB chunking, EOF null, one-pending-per-process, Broken-pipe error passthrough |
| S3 kill/cancel repeat | M | §1.6.2: repeat-on-new-link until exit/detach, `forceKillAfter`→SIGKILL (default 3 s), scope-close race |
| S4 reconnect reconcile | M–L | hello `processes[]` (needs hello extension, §4.2), unknown→kill+release, known→attach from `delivered`, same-instance 5 s drain of pending replies, new-instance fail-fast, started-grace 15 s → `Unknown` |
| S5 `spawnToFile`/`outputFile` | S (on S1+S4) | capability gate, exit `bytes/lines/outputError` mapping (§1.3) |

### Leg C — cancel

No standalone wire work (§1.6). F1 buys RPC-drop semantics (S: unknown-`req`
replies ignored, never link-fatal — new behaviour vs today's echo). S3 buys
kill semantics. Link-loss error matrix rides F2/S4. **Do not schedule C
separately**; scheduling it alone would invent a cancel frame upstream does not
have.

### Adjacent (named, not in legs F/S/C)

- Keepalive 30 s ping + silent-interval terminate: **in flight** in the
  parallel `tunnel_ws.rs` diff (header caveat); remaining fidelity work
  (paused-reading rule, TestClock legs stay structurally red) **S** once it
  lands. Coordinate F2's run-loop select with that diff, don't duplicate it.
- `update` RPC: route exists (`machine_update` canned 503); wire leg is one
  more `sendRequest` variant + 30 s timeout — **S** once F1 lands, separate decision.
- `peer-*` (Iroh peer links between workers): **L**, blocked on Iroh transport
  (r36 row 8); explicitly out.
- Protocol-4/mux: **L+**, no upstream source in checkout; out, and align the
  advertised range to 3 (§4.2, S).

### Test strategy (per leg)

Existing assets: in-process snow initiator pair helpers
(`tunnel_ws.rs:5221–5333` `link_start`/`link_admitted`, echo duplex test
`:5334`) and the black-box initiator
(`tests/official_experimental.rs:4501` `machine_link_bb_dial`, interop test
`:4613–4705`). Extend pattern, don't invent new harness:

- **F (unit, in `tunnel_ws.rs` tests or new `machine_driver.rs` tests):**
  scripted initiator=worker: complete handshake+hello, inject driver's queued
  `fs` frame, assert decrypted JSON equals expected `FileCall` (req sequence
  1,2,…), reply canned `fs` results/errors, assert driver returns. Table-drive
  the §1.5 matrix (8 calls × ok/not_found/wrong_kind/failed/mismatch) and
  offline/lost cases. 1 MiB write/read round-trip (multi-piece both ways).
- **F (black-box, `official_experimental.rs`):** snow initiator as worker
  (answer `fs read`/`list` with canned bytes from test memory), real HTTP
  `GET /api/experimental/machine/file/read?path=r42bb:/note` + `file/list`
  against spawned server; assert served bytes/listing and 404/409/503 mapping.
  This is the first end-to-end proof and needs F3+F4 (initiator joins with
  secret, then may reconnect flag=0 same key — pins F4).
- **S (unit):** initiator captures `start` (assert argv/cwd/env/stdin/outputFile
  exact vs `driver.ts:657–668`), replies `started`/`output` (incl. gap +
  overlap dedup)/`exit`; assert handle pid/output/exitCode; `failed{start}`
  path; kill→`exit{code:null,signal}`→`KilledBySignal` analogue; stdin RPC
  chunk boundaries at 64 KiB + EOF null; second-link replacement (spawn lands
  on link 2 only — mirrors `machine-link.test.ts:784–791`).
- **S/C (unit):** late reply after waiter drop is ignored and link stays open;
  link loss mid-`started` → `Unknown` after grace (shorten grace in test like
  `Fixed.rekeyInterval` precedent); kill repeat count across a replacement link.
- **Shim/upstream T1/T2:** only after a trigger-surface decision (§4.1 option
  B or C). Re-run shape-A single file per r41 command (bun `nice -n 10`); expect
  T2 to clear before T1 (files.write is T2's first blocker after `:420`).
  No cargo needed for the probe itself; Rust changes verified per repo flock rule.

## 4. (d) Recommendation: implement-now first leg = F4 + F1 + F2 (+F3 proof)

Ship order for one follow-up agent: **F4 (paired persistence) → wire types →
F1 (files call) → F2 (registry/injection) → hello extension (§4.2) → F3 (HTTP
reroute) → tests**. Spawn (S1–S5) is the immediate second leg reusing F1/F2
machinery; cancel rides along (§3). Rationale: files is stateless per call, has
an existing HTTP trigger for black-box proof, and its `sendRequest` core is the
exact substrate spawn's stdin and update need. Known cost: T1 (spawn-first)
stays red until S-leg + a trigger decision; T2's Rust-side blocker clears.

### 4.1 Trigger surface decision (owed, ranked)

- **A. Internal-only (recommended now).** Driver registry is a Rust library
  surface (`MachineDriver` handle per machine); no new HTTP routes. Black-box
  proof via F3 (existing read/list routes). Spawn/write get black-box proof
  only when a real internal caller lands.
- **B. Shim-only HTTP endpoints (owner waiver required).** Invented
  `POST /api/experimental/machine/{name}/spawn` + file-write route consumed
  solely by the `routes.ts` shim fake `get()`. Non-spec surface (route
  coverage is spec-matched 212/212; extras need a waiver note). This is the
  *only* path that turns upstream T1/T2 green in the harness, because the
  bridge pastes ciphertext (§2.3).
- **C. Session/shell execution caller (eventual, L).** Wire machine-`cwd`
  shell execution (`src/routes_misc.rs:8449–8452` today: `machine:` cwd →
  "Working directory does not exist on {machine}") and machine paths in
  session file ops through the driver. Organic trigger for S-leg; depends on
  a Rust `Environment` abstraction that does not yet exist.

### 4.2 Hello + protocol alignment (S, do with F2)

Extend `LinkHello` (`tunnel_ws.rs:2977–2984`) with `shell: Option<String>`,
`links: Vec<String>`, `capabilities: Vec<String>`, and
`processes: Vec<ListedProcess{id,pid,bytes,state,code?,signal?}>`, parsed after
the existing protocol check (order per `link.ts:208–218`: UTF-8/JSON →
`{type:"hello",protocol}` → range → full decode). Store `rules()` equivalents:
`case_insensitive = os=="darwin"||os=="win32"`, `shell = shell.unwrap_or("sh")`
(`driver.ts:153–157`). Align `LINK_PROTOCOL_MAX` 4→3 so the `hello-refused`
hint matches upstream `{minProtocol:3,maxProtocol:3}` (update test
`link_hello_protocol_mismatch_gets_hello_refused_hint`); protocol-4 acceptance returns when a mux source
exists. Until then a protocol-4 hello is a mismatch (hint), not a silent close.

### 4.3 Frame types (new `src/machine_wire.rs`, serde, `#[serde(tag="type")]`)

Exact JSON keys per §1.3; `Bytes` = standard base64 string field
(`wire.ts:9–26`, util `base64.ts:7–8` "standard base64").

```rust
enum ToWorker {            // home -> worker (first leg: Fs only; Spawn leg adds rest)
  Start { id: String, argv: Vec<String>, cwd: String,
          env: HashMap<String,String>, stdin: bool, output_file: Option<String> },
  Stdin { id: String, req: u64, data: Option<Bytes> },        // null = EOF
  Attach { id: String, from: u64 },
  Kill { id: String, signal: Signal },                        // SIGTERM|SIGKILL|SIGINT
  Release { id: String },
  Fs(FileCall),               // {type:"fs", req, call, ...} flattened
}
enum FileCall {
  Stat{path}, List{path}, Remove{path}, Mkdir{path},
  Read{path, range: Option<{offset:u64,length:u64}>},
  Write{path, bytes: Bytes}, Append{path, bytes: Bytes}, Move{from,to},
}
enum FromWorker {            // worker -> home (Hello handled separately, second = refuse)
  Started{id,pid:u64}, Failed{id,request:Start|Attach|Kill,message:String},
  Output{id,offset:u64,stream:Stdout|Stderr,data:Bytes},
  Stdin{id,req,ok:true} | Stdin{id,req,ok:false,message},
  Exit{id,bytes:u64,code:Option<i64>,signal:Option<String>,lines:Option<u64>,output_error:Option<String>},
  Fs{req, ok:true, result: Option<FsResult>} | Fs{req, ok:false, error: FsError},
}
enum FsResult { Stat(FileInfo{type,size,mtime_ms}), List(Vec<{name,type}>), Read{info,bytes} }
   // write/append/remove/mkdir/move success result is JSON null -> Option::None (wire.ts:140-144)
enum FsError { NotFound{kind:"not_found",message}, Failed{kind:"failed",message},
               WrongKind{kind:"wrong_kind",message,actual:FileType} }
```

Unknown `type` in a post-hello message: upstream fails codec decode → link ends
(`frames.ts:132–146`); mirror that (refuse/close 1008), **except** valid
`FromWorker` with unmatched `req`/`id`, which is dropped (§1.6.1). Oversized
message (>160 MiB reassembled) already refuses (`tunnel_ws.rs:3547–3549`).
Serialize with `serde_json`; key order is not specified upstream (Schema
encode), tests must compare parsed JSON, not bytes.

### 4.4 Server state + injection mechanics

New `src/machine_driver.rs` (keep `tunnel_ws.rs` from growing further):

- `MachineRegistry`: `Mutex<HashMap<String /*machine*/, Arc<MachineConn>>>`
  (static like `LINK_SOCKETS`, `tunnel_ws.rs:2796`), one current conn per machine.
- `MachineConn { machine, worker_key: [u8;32], hello: LinkHello,
  out_tx: mpsc::UnboundedSender<Vec<u8>> /*app JSON bytes*/,
  pending: Mutex<HashMap<u64, Pending>>, next_req: AtomicU64 (from 0),
  processes: Mutex<HashMap<String, Process>>, closed: watch/AtomicBool }`.
  `Pending { tx: oneshot::Sender<Result<Value,Unknown>>, stdin_process: Option<String> }`
  (Value = raw `result` JSON for fs; typed match per §1.5 — keep first leg
  untyped-at-transport, typed-at-mapping, mirroring `matchesReply`).
- Responder changes (small): add `queued_app: VecDeque<Vec<u8>>` +
  `push_app(bytes) -> Vec<carrier_msgs>` (encrypt via existing
  `encrypt_frames`, `tunnel_ws.rs:3400–3418`) and `take_queued()`; in
  `handle_frame` OPEN phase, replace echo with: parse `FromWire` → deliver to a
  callback/queue the conn owns (`conn.deliver(msg)`), second-hello still refuses.
  Simplest bounded shape: responder exposes `on_app_message: Option<Arc<dyn Fn(Vec<u8>)>>`
  set at registration; unit tests set a capturing closure. No async in responder.
- Run loop (`machine_link_ws_run`, `tunnel_ws.rs:3646+`): add biased select on
  the conn's `out_tx` receiver (same pattern as `close_rx` `:3676–3687`):
  received app bytes → `session.push_app` → send carrier frames (raw or
  framed mode as today). At hello-accept (permit-release point `:3801–3807`)
  register; on loop exit unregister + `lose()` (fail all pending `Unknown`,
  mark processes per §1.6.4) and signal the old conn if replaced (existing
  `LINK_SOCKETS` close channel, `:2796–2833`).
- Replacement: registering a newer conn for the same machine supersedes the old
  (close it 1008 via existing signal); first leg has no drain (S4 adds it).
  Key recheck at registration: proven key must equal stored paired key when one
  exists (`machines.ts:562`), else refuse before register.
- F4 persistence: add `worker_key: Option<String /*b64url*/>` to `MachineRecord`
  (`routes_misc.rs:13044–13050`); on flag=1 join success in responder auth path
  the route layer must learn it — bounded approach: responder returns proven
  `(key, machine, joined: bool)` via a registration callback into the run loop,
  which writes key + clears `invite_secret` (spend) under `lock_machines()`.
  `machine_link_upgrade` snapshot (`routes_misc.rs:12999–13016`) gains
  `paired` from records with keys. (Process-local static store remains;
  cross-restart persistence is a pre-existing deviation, out of scope.)
- Driver API (first leg): `async fn fs_call(&self, call: FileCall) ->
  Result<FsResult, FileError>` implementing §1.5 exactly, where
  `FileError = NotFound{path} | WrongKind{path,actual} | Failed{path,cause:String,transient:bool}`
  (Rust-side mirror of `schema/environment.ts:37–53`). Offline: `Failed{NotSent, transient:true}`;
  lost mid-call: `Failed{Unknown, transient:true}`.
- F3 reroute: in `machine_file_read/list`, after existing auth/gate/parse, if
  `MachineRegistry::get(machine)` is live → driver call + §1.5 HTTP mapping
  (reuse error bodies already emitted by `machine_serve_error`/`file_not_found`
  helpers); read serves driver bytes (first leg whole-file; range via
  `FileCall::Read.range` when implementing streaming later).

### 4.5 Acceptance checklist for the follow-up agent

1. Unit: §3 F-unit matrix green incl. 1 MiB round-trip and unknown-req drop.
2. Black-box: new/extended test in `tests/official_experimental.rs` — initiator
   joins (flag=1), reconnects flag=0 same key (F4), HTTP file/read + file/list
   served from worker bytes; wrong-kind/not-found/offline statuses pinned.
3. No regression: `link_handshake_hello_and_frames_echo_duplex` updated (echo
   replaced by dispatch), garbage-frame 1008 legs unchanged, protocol-2 hint
   now `{min:3,max:3,recommendedVersion:"0.2.0"}`.
4. Ports/processes: any live probe on owned ports under `/tmp/opencode/r42*`,
   killed + verified free (per §0 pattern). Cargo only via flock rule.
5. Explicit non-goals stated in the change: no `tunnel_mux` changes, no new
   HTTP routes (option A), no spawn processes yet, no cancel frame.

## 5. Bottom line

Rust today implements the Noise Link *transport* faithfully and the worker
*protocol* not at all: post-hello traffic is echoed, no `start`/`fs` is ever
sent or answered, reconnect-by-key is unreachable from the route wiring, and
hello metadata the driver needs is dropped. The protocol is smaller than it
looks — one JSON message space, `req`/`id` correlation, no cancel frame — and
the files leg (**S–M core + M wiring**, §3) is the right first implement-now
leg: it proves registry, injection, pending-RPC and error mapping end-to-end
over the real socket via existing HTTP read/list, and it is the substrate the
spawn leg (**M**, then S4 reconcile **M–L**) stands on. Upstream T1/T2 greens
additionally require the §4.1 trigger decision, because the dies happen in the
TS shim before Rust is ever called.

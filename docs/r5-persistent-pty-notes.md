# R5 subagent 23 — Persistent PTY design notes (docs only)

Owner file: **this document only**. No `src/` edits.

Sources read (upstream checkout is outside this repo):

- Upstream tests: `/tmp/opencode/upstream/packages/server/test/persistent-pty.test.ts`
  (990 lines, skimmed in full) and `persistent-pty-handoff.test.ts` (236 lines).
- Upstream handlers/core behind them (for semantics the tests only imply):
  `packages/server/src/handlers/persistent-pty.ts`,
  `.../handlers/persistent-pty-handoff.ts`,
  `packages/core/src/persistent-pty/index.ts` (service layer),
  `.../persistent-pty/daemon.ts` (daemon transport),
  `packages/core/src/pty/ticket.ts` (ticket service),
  `packages/protocol/src/groups/persistent-pty.ts` + `pty.ts` (route group, ticket constants),
  `packages/process-daemon/src/service.rs` (daemon actor, replay buffer, snapshot),
  `.../process-daemon/src/ownership.rs` (handoff ownership).
- Spec: the 11 `experimental.persistentPty.*` ops extracted from
  `docs/spec/openapi.json` with python (operationIds, wrappers, error sets,
  schemas `PersistentPty.{Info,CreateInput,UpdateInput,Snapshot,ReadResult,Handoff}`,
  `PtyTicket.ConnectToken`).
- This repo: `src/pty_ws.rs` (hub + `TicketStore` as-is at time of writing),
  `src/main.rs:46,64,746,870`,
  `src/routes_misc.rs:4755-4796,5885-5887` (ordinary-pty stubs),
  `tests/official_pty.rs:690-835` (18 ignored persistent/handoff cases),
  `docs/r4-pty-notes.md`, `docs/spec-matrix.md`, `docs/route-coverage.md:93-103`.
  (Line numbers in this repo drift as concurrent rounds land; re-grep
  before relying on them.)

Current repo state: **0/11 routes registered** (`docs/route-coverage.md:34`),
`capabilities.persistentPty: true` is already advertised in `GET /api/info`
(`src/main.rs:64`, pinned by `tests/official_mcp.rs:290`) despite the routes
being absent — that advertisement is a lie until at least the control plane
lands. A `TicketStore` now exists in `src/pty_ws.rs` (peer round, see §4)
but is **not wired** into `AppState` or any route yet: ordinary
`pty_connect_token` still mints-and-forgets via `gen_id` directly.

## Key corrections to the brief's hypotheses

1. **Replay ring is 2 MiB, not 64 KiB.** Upstream daemon:
   `REPLAY_CAPACITY: usize = 2 * 1024 * 1024` (`process-daemon/src/service.rs:28`).
   The 64 KiB figure is only the `VecDeque` *initial* allocation
   (`with_capacity(capacity.min(64 * 1024))`, `service.rs:1987`). The same
   constant is also passed as the ghostty emulator's `max_scrollback`
   (`service.rs:1187`).
2. **Handoff is not an HTTP data transfer between servers.** The processes
   (and their output) live in a separate long-lived **daemon process**
   (`opencode-pty daemon`), per-server-instance runtime directory
   `<pty-root>/<instanceID>/` containing `service.json`
   `{instance_id,pid,protocol,socket,token,features}` over a unix socket
   (protocol v9, 4-byte BE length-framed JSON, 8 MiB max frame;
   `core/.../daemon.ts:8-9,58-66`). `POST .../handoff` only *prepares* a
   one-shot ownership ticket in that daemon; the **successor server process
   must be launched with that handoff object**
   (`ServerProcess.start({ pty: { root, handoff } })`,
   `persistent-pty.test.ts:551`) and claims ownership on startup
   (`{op:"own", instance_id, ticket}`, daemon.ts:459-481,511). A second
   server sharing the same DB without the handoff sees **no** terminals
   (test:537-538) — isolation is by daemon instance, not by database.
   This is shim/host launch scope, not something HTTP handlers alone can do.
3. **Snapshot shape** (`PersistentPty.Snapshot`, schema
   `persistent-pty.ts:44-50`): `{ info: Info, text: string,
   checkpoint: string(byte/base64), cursor: {x,y} }` — see §3.
4. **Connect-token TTL upstream is 60 s**, ticket is a bare UUID
   (`core/src/pty/ticket.ts:9-10,62-64`), whereas this repo's ordinary-pty
   stub mints `ticket_...` with `expires_in: 300` (`routes_misc.rs:4794`,
   pinned by active tests). The tests for persistent PTY only assert
   `typeof ticket === "string"`, so either TTL passes them — but the shared
   store must pick one policy before either surface is un-ignored (§4).

## 1. Op-by-op table (11 ops)

Wrappers are from the spec per-op schemas. Error tags: `400
InvalidRequestError`, `401 UnauthorizedError`, `403 ForbiddenError`,
`404 PtyNotFoundError`, `501 PtyFeatureUnsupportedError`, `503
ServiceUnavailableError{service:"opencode-pty"}` (handler `persistent-pty.ts:319-323`).

| # | Operation | Method + path | Success | Errors | Semantics (upstream behaviour) |
|---|---|---|---|---|---|
| 1 | `experimental.persistentPty.list` | `GET /api/experimental/session/{sessionID}/terminal` | `200 {data: Info[]}` | 400,401,503 | Terminals whose `group_id == sessionID` in this server's daemon instance. No daemon running → `[]` (never starts it; `requestIfRunning`). Exited-but-not-removed terminals **are included** (test:459-471). `sessionID` need not exist in the session DB (tests use invented IDs throughout). |
| 2 | `experimental.persistentPty.create` | `POST /api/experimental/session/{sessionID}/terminal` | `200 {data: Info}` | 400,401,503 | Body `CreateInput`: required `args:string[]`, `title:string`, `env:Record<string,string>`; optional `command`, `cwd`, `size:{cols,rows}`. Defaults: `command` absent → server `$SHELL` selection (`/bin/sh` fallback chain, core `index.ts:242`), `cwd` absent → `"/"` resolved (`path.resolve(cwd ?? "/")`, test:361 root), `size` absent → 80×24 (`index.ts:248-249`). `env` is the child's **whole** environment (nothing inherited; daemon then forces `TERM=xterm-256color`, `COLORTERM=truecolor`, `process-daemon/service.rs:279,745-749`). **cwd validated in the server layer before the daemon is even started**: missing/non-directory → `400 {_tag:"InvalidRequestError", message:"cwd is not a directory: <cwd>", kind:"invalid_cwd", field:"cwd"}` and the daemon runtime dir is never created (test:287-308). Relative cwd resolves against the *server process* cwd. Multiple terminals per session allowed (pinned, test:318). Publishes `persistent-pty.added` (see §2). |
| 3 | `experimental.persistentPty.read` | `GET /api/experimental/session/{sessionID}/terminal/read?lines=` | `200 {data: ReadResult \| null}` | 400 (`lines` invalid),401,503 | Reads the session's **most recently controlled** terminal (server-local `current` map, §3) without taking control or changing selection. `null` when no current terminal, current was removed, or other session. `lines`: omitted → live terminal height; `1..=65535` valid; `"0","-1","1.5","65536","nope"` → 400 (test:44-50; schema `ReadLines`, `schema/persistent-pty.ts:52-54`). Larger counts include retained history; blank rows preserved; `screen.rows` stays the *live* size, `screen.text` is the last N physical rows joined `"\n"` (test:96-104). Full shape/derivation in §3. |
| 4 | `experimental.persistentPty.get` | `GET /api/experimental/persistent-pty/{ptyID}` | `200 {data: Info}` | 400,401,404,503 | Unknown or malformed ID → 404. Upstream IDs are `pty_persistent_<int ≥1>` (daemon numeric id); anything else parses to `undefined` → `NotFoundError` without daemon contact (`index.ts:216-223,610-618`). |
| 5 | `experimental.persistentPty.update` | `PUT /api/experimental/persistent-pty/{ptyID}` | `200 {data: Info}` | 400,401,404,**501**,503 | Body `UpdateInput`: all optional `{attachmentID?, size?, title?: string\|null}`. Order (handler:167-173): **resize first** if `size` present (daemon resize op, `attachmentID` passed through; on success marks terminal as session's current), then if `title === undefined` return current `Info`, else **rename** and return renamed `Info` + publish `persistent-pty.updated`. Both present = resize *then* rename. `title:null` clears user title → effective title falls back to shell OSC title, else creation title (test:192-198; daemon `refresh_title` `service.rs:1892-1897`). Empty-string title is filtered to `None` daemon-side (`service.rs:1432`). 501 (`PtyFeatureUnsupportedError`) exists in the protocol for daemons predating rename — the current core handler does **no** feature check (test:215-241 asserts daemon ops contain `rename`, not `list`); an in-process Rust implementation should simply never 501. Unknown ID → 404 on either path (test:200-209,243-250). |
| 6 | `experimental.persistentPty.snapshot` | `GET /api/experimental/persistent-pty/{ptyID}/snapshot` | `200 {data: Snapshot}` | 400,401,404,503 | `get` first (unknown → 404), then daemon snapshot. Shape in §3. Tests poll `snapshot.text` (`waitForText`, test:718-732) and assert `checkpoint` base64 decodes to >0 bytes and `info.output.tail > 0` (test:405-415). |
| 7 | `experimental.persistentPty.remove` | `DELETE /api/experimental/persistent-pty/{ptyID}` | `204` (empty) | 400,401,404,503 | `get` first (404 unknown) → daemon `terminate` (kill + forget) → clears `current[sessionID]` if it pointed here → publishes `persistent-pty.removed{sessionID,ptyID}` (test:451-453). Removing twice → second is 404. |
| 8 | `experimental.persistentPty.connectToken` | `POST /api/experimental/persistent-pty/{ptyID}/connect-token` | `200 {data:{ticket,expires_in}}` | 400,401,**403**,404,503 | Guards **before** existence: header `x-opencode-ticket: 1` **and** allowed Origin (same `isAllowedRequestOrigin` as connect) else `403 ForbiddenError{"Invalid persistent PTY connect token request"}` (handler:192-196; the custom header forces a CORS preflight so cross-origin pages can't mint). Then `get` → 404 if unknown. Then issue single-use ticket (§4). Tests always send the header, no `Origin` (non-browser fetch ⇒ allowed) (test:417-425,751-753). |
| 9 | `experimental.persistentPty.connect` | `GET /api/experimental/persistent-pty/{ptyID}/connect` (WebSocket; spec's bare-boolean 200 is a trap, `docs/spec-matrix.md:1090`) | WS upgrade | HTTP 400/401/403 pre-upgrade; WS close `4404 "terminal unavailable"` post-upgrade | Full contract in §3. Query: `ticket`, `cursor` (default `"0"`), `role` (`"observer"` exact, else controller), `takeover` (`"true"`), `input_protocol` (`"1"` = framed), `attachment_id` (default UUID). |
| 10 | `experimental.persistentPty.handoff` | `POST /api/experimental/persistent-pty/handoff` | `200 {handoff: Handoff \| null}` (note: **not** `{data}`) | 400,401,503 | Prepares successor ownership in the *daemon*; `{handoff:null}` when no daemon/owner connection exists — still a success, and the Code Mode prepare hook + in-flight signal still run (handoff test:27-42; persistent-pty test:335-337: handoff before any create → `{handoff:null}`, daemon dir still not created). Contract in §5. |
| 11 | `experimental.persistentPty.shutdown` | `POST /api/experimental/persistent-pty/shutdown` | `204` | 400,401,503 | Order matters (handler:147-149): **endpoint shutdown first** (clear handoff signal, discard saved Code Mode scripts, invalidate cached handoff — §5), then daemon shutdown (stop daemon if running, wait ≤5 s for registration to vanish; no daemon → no-op success). Clears agent-side `current` map and handoff expiry. Terminals die with the daemon; a later `create` transparently starts a fresh daemon (test:134-135,457-468). |

### `Info` shape (`PersistentPty.Info`, required fields)

`{id, title, command, args, cwd, status:"running"|"exited", pid,
sessionID, userTitle:string|null, foregroundProcess:string|null,
size:{cols,rows}, output:{head,tail}}` plus optional `exitCode`
(present only when exited with a code; daemon `failed` lifecycle maps to
`status:"exited", pid:0`, `index.ts:550-571`). `title` is the *effective*
title (user title → OSC shell title → creation title). `output.head/tail`
are the replay buffer's absolute byte offsets (§3) — `tail` is monotonic
for the terminal's lifetime, `head = tail - retained_bytes`.

## 2. Events (`GET /api/event`, ephemeral bus events)

Schema (`schema/persistent-pty.ts:70-72`), envelope via existing
`EventBus::session_event`/`envelope` (`src/events.rs:235,272`):

| Type | `data` | Published when |
|---|---|---|
| `persistent-pty.added` | `{sessionID, terminal: Info}` | successful `create` (test:379-381) |
| `persistent-pty.updated` | `{sessionID, terminal: Info}` | **rename only** (core `rename`, `index.ts:282-289`; test:180-182,196-198). Resize-only HTTP update does *not* publish; daemon OSC title changes broadcast to sockets (`title_changed`) but no bus event is asserted. |
| `persistent-pty.removed` | `{sessionID, ptyID}` | `remove`, visible-exit auto-remove, session-deleted cleanup (test:451-453) |

Upstream side-effects beyond HTTP (note for parity, phase-gated in §6):
session deletion removes that session's terminals (`index.ts:372-402`),
and a terminal that exits **while attached** is auto-removed
(`removeVisibleExit`, `index.ts:357-370,413`) — an unattended exit stays
listed as `exited` until `DELETE` (test:459-472 vs 474-484).

## 3. Replay / snapshot / connect contract (from test expectations)

### Replay buffer (daemon `ReplayBuffer`, `service.rs:1977-2026`)

- Ring of the **raw output byte stream** (pre-emulator), capacity
  **2 MiB**; `append` returns absolute `(start,end)` offsets; excess bytes
  drained from the front; `head = tail - len`, `tail` never resets.
- `read_from(requested)`: `requested > tail` → error; else
  `availableOffset = max(requested, head)`, `truncated = requested < head`,
  `endOffset = tail`, bytes = retained slice `[availableOffset, tail)`.
  Surfaced on attach as `replay{requestedOffset, availableOffset,
  endOffset, truncated}` + one `replay_base64` blob (daemon wire,
  `daemon.ts:98-107`) which the server forwards as **one binary frame**
  before `replay_complete` (`persistent-pty.ts:272-276`).

### Snapshot (daemon `make_snapshot`, `service.rs:1905-1919,1953-1965`)

```jsonc
{ "data": {
  "info": { /* Info, incl. output:{head,tail} */ },
  "text": "<Format::Plain dump of the ghostty emulator: scrollback + screen as plain text>",
  "checkpoint": "<base64 of Format::Vt dump, with ESC[<y+1>;<x+1>H appended to park the cursor>",
  "cursor": { "x": 0, "y": 3 }   // 0-based; test:91 pins {x:0,y:3} after seq 1..20 on 40x4
}}
```

Two *different* things go by similar names and must not be conflated in
the Rust design: `text` is for polling/Rust-side reads; `checkpoint` is a
**VT byte stream a client terminal emulator can be seeded with** — it is
also sent on every resize (`{type:"resized",cols,rows,generation,
checkpoint:<base64>}`, test:881-889 asserts its presence). A faithful
Rust `checkpoint` therefore requires a real VT emulator state (ghostty
upstream). §6 phases a minimal screen model first and labels its
checkpoint synthetic/internal-only.

### `read` (`ReadResult`, `index.ts:303-329`; daemon `format_rows` `service.rs:1921-1951`)

`{ptyID, title, cwd, foregroundProcess, screen:{text, cols, rows, cursor}}`
from the *current* terminal: `text` = last `lines` **physical** rows
(1 row = 1 emulator row, soft wraps not joined, blank rows preserved,
≥1 MiB guard), `cols/rows` = live size, `cursor` 0-based.
Selection (`current: Map<sessionID, ptyID>`, `index.ts:204-266,419`) is
set **only** by controller activity: controller `attach`, and any
successful `command()` (`resize`/`control`/`input` daemon ops — including
framed-input promotion, below). Observer attach, `create`, `snapshot`,
`update`-rename do not select; test timeline: create-only → `null`
(:75), controller attach → selected (:84-86), takeover controller attach
to the other terminal → selection moves (:120-126), remove selected →
falls back to `null`/other (:128-133), `shutdown` → cleared (:134-135).

### WebSocket connect lifecycle (`persistent-pty.ts:201-303`, test helpers :780-920)

Order is load-bearing and mirrors the ordinary-pty trap in
`docs/spec-matrix.md:1090` — the spec's boolean 200 describes nothing:

1. **Origin** not allowed → HTTP `403` empty, no upgrade.
2. **Ticket**: if `?ticket=` present, `consume(ticket, ptyID)` must
   succeed else HTTP `403` empty — consumed *atomically before* any
   existence check, so a valid ticket for a deleted terminal upgrades and
   then closes `4404`, while replaying it gives `403` (test:429-446).
   If ticket absent: allowed only when server auth is not required or the
   request is otherwise authorized, else `401`.
3. **Cursor** parse: `Number(cursor ?? "0")`, must be safe-integer `≥0`
   else `400` (persistent connect has no `-1` “at end” convention —
   that's ordinary `pty.connect`).
4. **Upgrade first**, attach async inside `onOpen` (Bun must start the
   upgrade before async daemon I/O). Attach `NotFound/Unavailable` →
   WS close **`4404 "terminal unavailable"`** (test:445-446). This also
   covers controller-conflict (below) and `cursor > tail`.
5. On success the server queues, in order: text JSON
   `{"type":"attached","attachmentID","inputProtocol":1|0,"info":Info,
   "role","generation","replay":{requestedOffset,availableOffset,
   endOffset,truncated}}`, then the replay bytes as one binary frame
   (if any), then text `{"type":"replay_complete","endOffset"}` — test
   helper resolves exactly at `replay_complete` (:909-910) — and only
   then `attachment.activate()` starts the live pump (daemon buffers
   until activated, `daemon.ts:672-676`).
6. **Live events**: output → raw binary frames (never interleaved with
   text); `resized{cols,rows,generation,checkpoint(base64)}`,
   `controller_changed{attachmentID?,generation}`,
   `title_changed{title}`, `foreground_process_changed{process}`,
   `exited{exitCode?,finalOffset}` → text JSON; daemon stream end →
   close `1000`.
7. **Detach ≠ death**: socket close calls `detach()` only; the process
   and ring keep running, output keeps accumulating for the next attach
   (the core persistence property; `verifySharedControl` replay leg,
   test:824-834). Detach of the controller promotes a successor (§3.1).
8. **Exit while attached**: `exited` JSON is delivered, then core
   auto-removes the terminal (§2); a *fresh* attach to an
   already-exited terminal gets `attached` → replay → `replay_complete`
   → immediate `exited` (daemon queues `Exited` to fresh subscribers,
   `service.rs:1505-1510`; test `attachAndExit` :747-778 — note it works
   in raw mode, sending byte `0x04`).

#### 3.1 Shared control (daemon actor, `service.rs:1270-1560,2028-2113`)

- Any number of attachments per terminal. `role=controller` attach while
  a controller exists: `takeover=false` → attach **fails** (→ 4404);
  `takeover=true` → old controller demoted to observer,
  `controller_generation += 1`, `ControllerChanged` broadcast.
  Test helper always sends `takeover=true` (`:859`), so every helper
  controller attach seizes control.
- Framed input (`input_protocol=1`): binary, min 5 bytes:
  `byte0: 0`=control-only / `1`=input, `u16BE cols@1`, `u16BE rows@3`,
  payload `@5` (test:941-958). `<5B`, bad type, or `cols/rows==0` →
  silently dropped. Both types route to the daemon **control** op, which
  *promotes the sender to controller* (demoting the incumbent,
  bumping generation, `service.rs:1335-1357`), resizes the PTY if
  changed (broadcasting `resized`+checkpoint to all), then writes the
  payload if type 1. This is why an “observer” sending input works and
  becomes controller (test:788-789,816).
- Raw input (`input_protocol` absent/0): whole frame → daemon **write**
  op, which is strict: only the current controller (or anyone if there
  is none and no `attachment_id`) may write (`authorize_controller`,
  `service.rs:2102-2113`); errors are swallowed server-side
  (`Effect.ignore`). HTTP `update` resize uses the daemon resize op
  with the same authorization when `attachmentID` is given.
- Subscriber queues: bounded 1024 events (`service.rs:31,1493`); the
  controller's broadcast send blocks (select vs disconnect/shutdown),
  observers are `try_send` — a full observer is dropped from the
  subscriber set (`service.rs:2041-2053`).
- On controller detach/drop: promote the remaining subscriber with the
  greatest `last_control` sequence (`promote_latest`, `service.rs:2086-2100`),
  bump generation, broadcast. Test:816-822 (second closes → first is
  controller again, then input still delivers).
- `foregroundProcess`: daemon reads the PTY's foreground process
  (Linux `/proc`, else `null`; test:791-797) and broadcasts
  `foreground_process_changed`. **Blocked on a real PTY** in the Rust
  stdio slice (no controlling terminal → nothing meaningful to read);
  report `null` until Phase 5.

## 4. Connect-token flow — shared `TicketStore` (exists in `pty_ws.rs`, unwired)

**Repo reality check (updated mid-round):** a peer round landed
`pty_ws::TicketStore` (`src/pty_ws.rs:517-624`): `TICKET_TTL_SECS = 300`,
`inner: Mutex<HashMap<String,(String,Instant)>>` (ticket → `(pty_id,
expiry)`), `mint(pty_id) -> String` (`ticket_...` via `gen_id`, prunes
expired first), `consume(ticket, pty_id) -> bool` (matching+unexpired →
removed, single-use; expired → rejected+removed; **wrong-PTY → rejected
but NOT removed** — the peer's documented choice, upstream-unverified).
It is **not wired in**: no `AppState` field, and ordinary
`pty_connect_token` (`routes_misc.rs:4791-4796`) still mints-and-forgets
(`gen_id("ticket")`, `expires_in:300`, no existence check, no
header/origin guard — divergences from upstream `pty.ts:88-106`).
The persistent surface should reuse this exact store (one instance,
shared by both route families — target binding by `pty_id` already
prevents cross-terminal use, and the `pty_` vs `pty_persistent_`
namespaces cannot collide).

Upstream semantics for comparison (`core/src/pty/ticket.ts:30-70`):
`issue(scope)` → `{ticket: uuid, expires_in: ttl_secs}` in a
capacity-10 000 TTL cache, value `{target:"pty:<ptyID>"}` (+ optional
`directory`/`workspaceID` scope for ordinary location-scoped PTYs);
`consume` atomically removes **iff** scope matches. Divergences of the
Rust store to keep consciously: TTL 300 s vs upstream 60 s; no capacity
bound (prune-on-mint only); `mint` returns just the string, so routes
must pair it with `expires_in: TICKET_TTL_SECS` themselves; wrong-PTY
non-consumption (upstream `invalidateWhen` also only evicts on match,
so this one is plausibly compatible).

Wiring contract for **both** `POST /api/pty/{id}/connect-token` and
`POST /api/experimental/persistent-pty/{id}/connect-token`:

0. Add one `Arc<pty_ws::TicketStore>` to `AppState` (beside `pty_hub`,
   `main.rs:46`) and share it between both route families — upstream
   has a single `PtyTicket.Service`; do not give the persistent hub a
   private second store.
1. Require header `x-opencode-ticket == "1"` **and** allowed origin
   (`is_allowed_request_origin`, `main.rs:746` — currently a private
   `main.rs` fn; route layer needs it `pub(crate)` or a helper in
   `pty_ws`). Fail → `403`.
2. Existence check (`get`) → `404`. (Persistent handler:197; ordering
   pinned by test:428-446 together with step 3.)
3. `mint(pty_id)`, answered as `{ticket, expires_in: TICKET_TTL_SECS}`.
   Wrapper: ordinary route is location-wrapped today
   (`located(...)`, `routes_misc.rs:4792`) — keep; persistent route is
   bare `{data:{ticket,expires_in}}` per spec (no `location`).
4. Connect side (`GET .../connect`): origin → `403`; ticket present →
   `consume` **before** upgrade/existence → `403` on false; ticket
   absent → fall back to normal server auth → `401` if required+absent.
   (For persistent endpoints `ServerAuth` in this repo is effectively
   the global middleware's concern; keep the branch explicit anyway.)

Decisions for the integrator (flagged, not silently chosen):
**(a)** TTL: upstream 60 s vs the landed store's 300 s
(`TICKET_TTL_SECS`, matching this repo's pinned ordinary-stub tests) —
300 s is now the de-facto choice; changing it means updating
`official_pty.rs` expectations deliberately. Persistent tests only
assert `typeof ticket === "string"`, so they pass either way.
**(b)** Scope: upstream ordinary tickets bind
`directory+workspaceID`; this server has a single fixed directory, so
binding `pty_id` only (both surfaces, as the landed store does) is a
documented simplification — revisit only if location-scoping lands.
**(c)** Ticket format: upstream UUID vs repo `ticket_...` prefix (landed
store uses `gen_id("ticket")`) — tests only check prefix for the
*ordinary* stub (`official_pty.rs:401`) and `typeof string` for
persistent; wire-compatible with the persistent tests as-is.

## 5. Handoff contract (`{directory, instanceID, ticket, expiresAt}`)

`PersistentPty.Handoff` (schema:19-25): `directory` = daemon runtime dir
`<root>/<instanceID>`, `instanceID`, `ticket` = daemon ownership ticket
(32-hex, `ownership.rs:85-96`), `expiresAt` = unix ms, **120 s** lifetime
(`HANDOFF_TIMEOUT`, `ownership.rs:6`; daemon `prepare` is idempotent
per ownership generation — re-preparing returns the same ticket).

Endpoint wrapper (`makePersistentPtyHandoff`, `handlers/persistent-pty-handoff.ts:14-77`)
— this is the part the handoff tests pin, and **all of it is in-process
server state**, independent of any daemon:

1. `handoff.begin()` — set the Code Mode “server is being replaced”
   signal (`ServerHandoff`, TTL 120 s, `core/.../codemode/handoff-signal.ts:7,30-42`)
   **first, unconditionally** — even if no daemon exists (returns
   `{handoff:null}` but signal stays active; test:27-42).
2. `prepare()` hook (Code Mode script saving; returns whether scripts
   were saved) — runs before the daemon call, order `["prepare","pty"]`.
3. Daemon `prepare_handoff` on the **owner connection only**; 5 s
   transport timeout. Budget rule: explicit `timeout` wins; else if
   `prepare` reported scripts → cap daemon call at **1 s**
   (`PTY_TIMEOUT`), failure message contains `"handoff preparation
   timed out"`; else (`null`/no scripts/no hook) uncapped. Test matrix:
   explicit cap :105-118, `timeout:null` :120-136, no-scripts uncapped
   even at 10 min :138-155, default-cap-when-scripts :157-168.
4. **Single-flight**: concurrent requests share one run (`calls==1`,
   test:170-195) — upstream `Effect.cachedInvalidateWithTTL(run, 120s)`;
   a *completed* handoff is cached until TTL expiry or invalidation.
5. **Failure path = `reset`, uninterruptible, order pinned**: clear
   signal → `discard()` saved scripts (errors ignored) → invalidate
   cache. Signal must already read `false` *while* discard runs
   (test:63-88). Retry after failure re-runs from scratch (:45-61).
6. Success keeps signal active + scripts kept (test:90-103).
7. `endpoint.shutdown` (used by op 11) = same `reset`; a later request
   prepares a fresh handoff (test:197-235).

Successor side (daemon transport boot, `daemon.ts:457-481`): if the
process was launched with a `Handoff`: reject if `expiresAt <= now`;
set instance id from `basename(directory)`; read `service.json`
(registration mismatch/instance drift → abandon); `own` with ticket
(ticket is single-use: second claim fails, `ownership.rs:67-73`).
**Any** failure → log, best-effort `shutdown` the old daemon, boot
fresh — restart always succeeds (test:571-624: `service.json` deleted
while waiting → fresh server, `list == []`, new terminals work).
On clean successor shutdown the old daemon stops and removes its
registration (test:563-566).

**Scope verdict for this repo:** steps 1–7 are implementable in-process
once a `HandoffSignal` + cached-single-flight state exists, with
`prepare`/`discard` as no-ops unless/until this server has Code Mode
saved-script state to suspend. But the *terminal-survival* tests
(:490-569) additionally require (i) a daemon process that outlives the
server, and (ii) a **host/shim launch contract**: something must start
the successor server process passing it `{directory,instanceID,ticket,
expiresAt}` (env var or flag — upstream uses `ServerProcess` options).
That launcher is outside `src/pty_ws.rs`; until it exists, an honest
Rust `POST /handoff` can only return `{handoff:null}` (correct for the
no-daemon cases) and the two multi-process tests stay ignored.

## 6. Data model — hub extensions needed in `src/pty_ws.rs`

Today (`pty_ws.rs:173-371`, plus `TicketStore` at `:517-624`): `PtyHub{sessions: Mutex<HashMap<String,
PtyHandle>>}`; handle = `{id,pid,cmd,cwd, child, stdin, size}`, spawned
with **null stdout/stderr**; `ws_handler` spawns a *separate* child per
socket; no env/title/session/exit-code/replay/subscribers/tickets.
Ordinary-pty routes don't even use the hub yet (`routes_misc.rs:4755+`
stubs; hub is wired in `AppState` at `main.rs:46,870` but unread).

**Recommendation: a separate `PersistentPtyHub` in `pty_ws.rs`**
(reusing `TerminalSize`, spawn helpers, and the new `TicketStore`),
rather than growing `PtyHandle` — the two surfaces differ in ID scheme
(`pty_` vs `pty_persistent_N`), cursor conventions, exited-retention,
and the ordinary hub is still stub-wired. Merge/reuse can be revisited
when ordinary `pty.connect` lands its own replay design.

```rust
pub struct PersistentPtyHub {
    sessions: Mutex<HashMap<String, Arc<PersistentHandle>>>, // pty_persistent_N -> handle
    current:  Mutex<HashMap<String, String>>,   // sessionID -> ptyID (server-local, resets on restart)
    next_id:  AtomicU64,                        // monotonic; seeded max(existing)+1 on handoff import
    // tickets live in the shared AppState TicketStore (§4), not per-hub
    handoff:  HandoffState,                     // §5: signal expiry + cached single-flight result
}

pub struct PersistentHandle {
    id: String, session_id: String,
    create_title: String,                       // effective-title fallback chain (user → OSC → create)
    user_title: Mutex<Option<String>>,
    osc_title: Mutex<Option<String>>,           // captured from OSC 2 sequences in output (Phase 2 screen model)
    command: String, args: Vec<String>, cwd: PathBuf, env: HashMap<String,String>,
    pid: u32,
    child: Arc<Mutex<Child>>, stdin: Arc<Mutex<Option<ChildStdin>>>,
    size: Arc<Mutex<TerminalSize>>,             // existing type; resize = record (+ ioctl in Phase 5)
    replay: Arc<Mutex<ReplayBuffer>>,           // §3: VecDeque<u8>, cap 2MiB, head/tail u64
    subscribers: Mutex<HashMap<String, Subscriber>>, // attachment_id -> {tx, role, last_control_seq}
    controller: Mutex<Option<String>>, generation: AtomicU64,
    lifecycle: Mutex<Lifecycle>,                // Running | Exited{exit_code: Option<i32>} | Failed(String)
    foreground: Mutex<Option<String>>,          // null until Phase 5
    screen: Mutex<ScreenModel>,                 // Phase 2: rows+cursor+history for snapshot/read/checkpoint
    ever_attached: AtomicBool,                  // visible-exit auto-remove (§2)
}
```

`ReplayBuffer` mirrors daemon semantics exactly (append/read_from
clamping per §3). `Info` is a pure projection of the handle
(`id,title(effective),command,args,cwd,status,pid,[exitCode],
sessionID,userTitle,foregroundProcess,size,output:{head,tail}`).

**Critical structural change vs today:** the hub child must own the
data plane — spawn once at `create` with piped stdout/stderr, reader
threads append to `replay` (assigning offsets under the handle lock) and
fan out to subscribers, stdio stdin thread as in `ws_handler`. This is
the unification `r4-pty-notes.md` “choice A” deferred. Concurrency
shape: upstream serialises everything through one actor per terminal —
the Rust equivalent is one `Mutex<Inner>` (or an actor thread) per
handle ordering output-append, resize, control promotion,
snapshot/read_rows; subscriber sends must not block readers (bounded
queues, §3.1 drop policy). Background reader/exit-watcher threads
lifecycle: exited status must be observed without `DELETE`
(`try_wait` polling thread like the daemon's exit watcher, which also
triggers visible-exit auto-remove and `exited` broadcast).

Spawn changes needed in the existing helpers: `envs` support
(whole-environment replacement + forced `TERM`/`COLORTERM`), cwd
existence is the *route layer's* job (400 mapping, §1 op 2), and —
Phase 5 — a real PTY master instead of pipes.

## 7. Phased implementation order

Phases are ordered so each is testable against the ignored
`tests/official_pty.rs` persistent cases (`:692-835`) plus new hub unit
tests. Route registration: all 11 paths in `routes_misc.rs` next to the
ordinary-pty block (`:5885-5887`), handlers delegating to the hub;
nothing here requires touching `main.rs` beyond `pub(crate)` on the
origin helper and one `AppState` field (`Arc<PersistentPtyHub>`).

- **Phase 0 — decisions + store wiring.** `TicketStore` already exists
  (§4; wire one shared `Arc` into `AppState`, confirm the 300 s TTL
  decision), `pty_persistent_N` ID minting, error-shape helpers
  (`PtyNotFoundError{ptyID}`, `InvalidRequestError{kind,field}`,
  `ServiceUnavailableError{service:"opencode-pty"}` via existing
  `err_body`).
- **Phase 1 — control plane, in-process, no WS.** Hub with
  reader-thread output capture into `ReplayBuffer` + lifecycle watcher
  (no subscribers yet). Ops: `create` (cwd 400 exact shape, defaults,
  env), `list`, `get`, `update` (rename incl. `null`-clear + effective
  title w/o OSC yet, resize record-only), `remove`. Events `added/
  removed/updated`. Unblocks: cwd-reject (:269), rename/resize CRUD
  parts of :140, two-terminals create/list/DELETE parts of :318,
  fake-daemon-equivalent rename unit test (internal, replaces :215's
  injection point — that upstream case itself is class C, stays ignored).
  Exited retention (unattended) per §2.
- **Phase 2 — screen model + `snapshot`/`read`.** Minimal VT screen
  (rows, cursor, history, OSC-title capture, CSI/OSC stripping) feeding
  `snapshot{info,text,checkpoint,cursor}` and `read` (+ `current` map,
  `lines` strict parse). Checkpoint = internally-rendered VT bytes
  (documented divergence: not ghostty-compatible). Unblocks :24 in its
  simple cases (`seq`, `cat`, blank-row preservation) — full-screen/ANSI
  cursor-movement output will diverge; say so in the module docs,
  don't fake `supports` claims.
- **Phase 3 — WS connect.** Ticket-gated upgrade ordering (§3 steps
  1–5), `attached`/replay/`replay_complete`, raw + framed input,
  shared-control promotion/detach-promotion/generation, `4404`
  post-upgrade path, detached-survives + replay-on-reattach, visible-exit
  auto-remove on `exited`. Unblocks :318's socket legs and :490's
  in-process half. `foregroundProcess` stays `null` on Linux here
  (known divergence vs `verifySharedControl`, test:793).
- **Phase 4 — handoff/shutdown (in-process fidelity).** `HandoffState`
  (signal + single-flight cache + reset ordering), `shutdown` op,
  `{handoff:null}` with no daemon. Covers handoff-test *shape* in ported
  form (class C upstream; keep ignored or rewrite as hub unit tests).
  **Real multi-process survival (test:490,571) additionally needs the
  external daemon + successor-launch contract (§5) — shim/host scope,
  separate subagent.** Do not claim handoff works across processes
  until the daemon child exists.
- **Phase 5 — real PTY.** `openpty` + `TIOCSWINSZ` + termios (echo/
  canonical handled by the terminal, as tests assume when they
  `stty -echo`), process-group kill (today SIGKILL-direct-child only,
  `pty_ws.rs:51-53`), real resize, `/proc` foreground process. This is
  also where a ghostty-class checkpoint emulator would attach.

## 8. Open questions / risks for the integrator

- **`env` replacement**: upstream replaces the whole environment;
  `/bin/sh -c "seq …"` under `env:{}` depends on the shell's default
  `PATH` fallback. Verify on Linux with the stdio spawn before pinning.
- **Controller attach conflict** returns 4404-visible failure only
  post-upgrade; confirm no HTTP-status expectation hides in the SDK
  client (`connect` spec errors list 403/404/503 — handler actually
  returns bare empty responses/4404, trust the handler+tests).
- **`cursor` beyond tail** on attach → daemon errors → 4404; spec
  doesn't say. Keep daemon behaviour.
- **Ordinary vs persistent ticket TTL/format** (§4 decisions a/c; store
  landed at 300 s/`ticket_...`, upstream is 60 s/UUID) and whether the
  ordinary `pty_connect_token` gains the header/origin guard + store
  wiring in the same change (upstream has it; current stub lacks it).
- **Session-deleted cleanup** (§2) needs a bus subscription point in
  this repo's session-delete path — check who owns session deletion
  events before promising it in Phase 1.
- **Code Mode `prepare`/`discard`** (§5): no-op in Rust until an
  equivalent saved-script state exists; timeout budget rule (1 s vs
  uncapped) is then moot — keep the structure, document the no-op.
- `next_id` seeding after a Phase-4 daemon import must exceed every
  imported numeric id, or `create` can collide with a handed-off
  terminal (`AlreadyExists` guard in `create_with_id` exists today).

## Verification

Docs-only change: this file added; no `src/`/`tests/` edits.
Op table cross-checked against a python extraction of
`docs/spec/openapi.json` (11 `experimental.persistentPty.*` operations:
GET×5 incl. connect, POST×4, PUT×1, DELETE×1), handler
`persistent-pty.ts`, and the two upstream test files cited inline.
Ring size, ticket TTL, handoff TTL (120 s), and framed-input layout
verified in daemon/ticket sources cited above.

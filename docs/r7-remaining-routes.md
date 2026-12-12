# R7 remaining routes — round-8 plan (docs only)

Scope: the 23 missing operations in `docs/route-coverage.md`, per-op effort,
design sketch, and dependencies. No `src/` changes. Sources: the coverage
doc itself, `docs/spec/openapi.json` (extracted per-op), upstream handlers
under `/tmp/opencode/upstream/packages/{server,core}/src`, and the local
design notes `r5-session-notes`, `r6-inbox-notes`, `r6-machine-notes`,
`r4-pty-notes`/`r5-persistent-pty-notes`, `official-mcp-notes`.

## 0. Baseline verification + live drift (read first)

Frozen baseline (`docs/route-coverage.md` as committed): 212 ops, 189
registered, **23 missing** — `session` 14, `experimental` 3, `mcp` 2,
`server` 2, `project` 1, `pty` 1. This matches the brief exactly.

A live `python3 scripts/route-coverage.py` run during this round reported
**190 registered / 22 missing (session 13)**: a concurrent R7 agent landed
`POST /api/session/{sessionID}/view` (`session_view`, `src/main.rs`) while
this note was written, and an untracked `src/pairing.rs` (`PairingStore`)
also appeared unwired. Consequences for round 8:

- `session.view` below is an **audit/fix** task, not a fresh route. Current
  handler ignores the `{idle}` body and stamps `time.viewed = now`; upstream
  (`core/session/session.ts:70`, projector `:1059`) takes `viewed` from the
  supplied `idle` watermark, monotone (`max`), and no-ops when
  `idle > time.idle` or already viewed past it.
- Re-run the coverage script before assigning round-8 work; the count will
  move again as peer R7 agents land. This doc covers the frozen 23 so
  nothing is silently dropped.

## 1. Effort scale and dependency codes

Effort = round-8 subagent units for one op *including* tests, assuming the
named prerequisites exist. `XS` handler-only over existing engine data;
`S` small new store/stateless compute; `M` new engine subsystem, still
local; `L` runner/transport integration; `XL` remote transport or
full-fidelity subsystem. Where a phased slice differs from faithful scope,
both are given.

Dependency codes (the four asked about, plus local prerequisites):

| Code | Meaning |
|---|---|
| `INB=Y/N` | Needs the engine inbox (`Engine.inbox`, `session.rs:235`; kinds `user\|synthetic\|compaction\|move`) |
| `SNAP` | Needs per-turn file snapshots. **No remaining op needs them** — the local snapshot store (`tools.rs:1595`, content-addressed per-file, written by write/edit) is not read by any of the 23; `session.message.get` merely passes the wire `snapshot{start,end,files}` key through `message_wire` when present (locally never populated) |
| `MTIX` | Machine-file tickets (`r6-machine-notes §4.6`: multi-use, 1 h, exact-path; **not** the single-use PTY `TicketStore`) |
| `CMCP` | Client-MCP WS token (single-use, name+directory bound; `official-mcp-notes P3`) |
| `RUNREG` | New process-local running-execution registry on `Engine` (see §3 P0) — prerequisite for wait/skill/background |
| `MSTORE` | Machine store + machines-flag gate (`r6-machine-notes §4.2–4.5`, not yet implemented: today's machine routes are ungated stubs) |
| `AUTHTIX` | Pairing session-token issuance/verification in the auth middleware (`main.rs:1009` currently Basic-password only, comment: pairing tokens "not minted here") |

## 2. Summary table (assignment order for round 8 is §4)

| # | Op (operationId) | Effort | INB | Other deps | Sketch in § |
|---|---|---|---|---|---|
| 1 | `session.message.get` | XS | N | — | 3.1 |
| 2 | `session.view` (audit/fix, landed) | XS | N | `time.idle/viewed` stamps exist in `types.rs:551` (unused by runner) | 3.1 |
| 3 | `project.update` | S | N | new project store (today `project_list` hardcodes `global`) | 3.1 |
| 4 | `experimental.session.instructions.entry.list` | S (trio) | N | new entries store; prompt injection = phase 2 (`M`) | 3.2 |
| 5 | `experimental.session.instructions.entry.put` | S (trio) | N | key regex + 256 KiB value cap → 413 | 3.2 |
| 6 | `experimental.session.instructions.entry.remove` | S (trio) | N | tombstone (`removed`) semantics upstream | 3.2 |
| 7 | `session.environment` | S | N | per-session env map; plumb into bash/shell execution | 3.2 |
| 8 | `experimental.machine.file.ticket` | S | N | `MTIX`, `MSTORE`, flag gate, `AppState.password` (landed) | 3.5 |
| 9 | `experimental.machine.file.read` | M | N | `MTIX`; shared parse/dispatch pipeline with #8/#10 | 3.5 |
| 10 | `experimental.machine.file.list` | M (≈S after #9) | N | no ticket param in spec | 3.5 |
| 11 | `server.pair` | XS | N | `PairingStore` exists (concurrent R7, unwired); deviations §3.6 | 3.6 |
| 12 | `server.connect` | M | N | `AUTHTIX` (cookie/token verify in middleware) | 3.6 |
| 13 | `experimental.session.wait` | S after P0 | N | `RUNREG` | 3.3 |
| 14 | `experimental.session.skill` | M | resume-only | `RUNREG` + resume-loop refactor; `discover_skills` exists | 3.3 |
| 15 | `session.background` | M slice / L faithful | Y (synthetic notice) | `RUNREG`; upstream = Job registry, absent locally | 3.3 |
| 16 | `session.generate` | M | N (must not enqueue) | transient `stream_chat` over `to_chat()` | 3.3 |
| 17 | `session.command` | M slice / L full | Y (delivery) | command registry does not exist (`list_commands` hardcodes `init`) | 3.3 |
| 18 | `experimental.session.stats` | M | N | no tz database dep in `Cargo.toml` | 3.4 |
| 19 | `experimental.session.contextRaw` | M | N (pending inbox excluded) | reuse `context_usage` estimators (private to `session.rs`) | 3.4 |
| 20 | `experimental.session.log` | M (S non-follow) | N (reads `inbox.*` events) | session-filtered event query + Synced marker | 3.4 |
| 21 | `pty.connect` | M as package | N | PTY ticket wiring (`TicketStore` exists, ordinary token route still fakes it) + hub-backed ordinary PTY | 3.7 |
| 22 | `experimental.mcp.client.token` | S | N | `CMCP` mint; useless until #23 exists | 3.8 |
| 23 | `experimental.mcp.client` (WS) | L / XL full | N (session tool-loop = XL part) | `CMCP` consume, origin/auth gates, MCP host registry (absent) | 3.8 |

## 3. Design sketches per group

### 3.1 Quick wins (existing data, no new subsystem)

- **`session.message.get`** — `GET /api/session/{sessionID}/message/{messageID}`.
  Handler beside `session_messages` (`main.rs:847`): `!exists(id)` → 404
  `SessionNotFoundError`; else `messages(id).find(id == messageID)` →
  `{"data": message_wire(m)}`, absent → 404 `MessageNotFoundError{sessionID,
  messageID}`. Upstream also has a media-refs variant behind a request
  header (`handlers/session.ts:695`) — skip, note as deviation. `SNAP`=pass-through only.
- **`session.view`** (fix) — parse `{idle*: number}` (missing/non-number →
  400); upstream guard: no-op 204 if `time.idle` undefined, `idle > time.idle`,
  or `time.viewed >= idle`; else set `time.viewed = idle` (the *supplied*
  value, not `now`) in memory + DB, leave `time.updated` untouched, publish
  `session.viewed {sessionID, idle}` via bus + `record_event` (feeds §3.4 log).
- **`project.update`** — `PATCH /api/project/{projectID}`, body
  `{canonical?, name?, icon{url,override,color}?, commands{start}?}` → bare
  project object (no `data` wrapper). Seed a process-local store with the
  one project `project_list` already claims (`global`, canonical =
  `AppState.directory`); note `project_list` currently stamps
  `created/updated = now` on every call — the store fixes that too.
  Upstream update semantics (`core/project.ts:272`): empty string → `null`
  for `name`, `icon.override`, `commands.start`; `icon.url/color` in the
  payload are *not* written by update (only `override`); `time_updated = now`;
  unknown id → 404 `ProjectNotFoundError` (handler maps *any* core error to
  it). Deviation to document: changing `canonical` does not move the single
  server directory or existing sessions' locations. INB/SNAP/MTIX/CMCP all N.

### 3.2 Small new stores on `Engine`/statics

- **Instruction entries (×3)** — durable per-session `key → {value, removed}`
  (upstream: `session/instruction-entry.ts`, table in `sql.ts:155`).
  Local home: new rusqlite table `instruction_entries(session_id, key,
  value_json, removed, time_updated)` via migration in `storage.rs`
  (durable beats in-memory here because spec says "durable"), or
  `info["instructionEntries"]` snapshot field if minimal. List: non-removed
  rows ordered by key → `{"data":[{key,value}]}`. Put: validate key
  `^[a-z0-9][a-z0-9._-]*$`, `value` required (any JSON incl. `null`);
  `actualBytes = len(JSON(value))`, cap `MaxValueBytes = 256*1024` →
  413 `InstructionEntryValueTooLargeError{actualBytes,maxBytes}`; upsert
  `removed=false` (upstream only writes when changed; identical put is a
  no-op — replicate cheaply). Remove: tombstone `removed=true, value=null`
  (not row delete — phase-2 narration needs it); unknown session → 404 all
  three (handler `requireSession` first). **Phase 2 (`M`, deferrable):**
  inject into prompt context — upstream renders `<context key="…">` blocks
  into instructions with changed/removed narration at step boundaries;
  locally `system_prompt(dir)` is static AGENTS.md only, so this needs
  per-session dynamic system assembly in `run_prompt`. Phase 1 (store +
  routes) is honest without it if documented.
- **`session.environment`** — `PUT …/environment {variables*: {string:string}}`
  → 204, *replace* semantics. Upstream is a process-local
  `Map<sessionID, Variables>` (`session/environment.ts:18`); mirror on
  `Engine` (`Mutex<HashMap<String, Value>>`,
  dropped in `Engine::delete` next to the inbox entries). Consumption is
  the work: `tools::execute(name, args, cwd)` is synchronous with no env
  parameter and bash branches spawn `Command::new("bash")` bare
  (`tools.rs:707,800`); add `execute_with_env(..., Option<&Map>)` applying
  `.envs()` (merge over process env — upstream replaces only the session
  layer, it does not clear `PATH` etc.), called from `run_prompt` with the
  session's map; also apply in `session_shell` (`run_shell_capture` needs
  the same extra parameter). Unknown session → 404.

### 3.3 Runner-coupled session ops (shared prerequisite P0)

**P0 — `RUNREG`:** `Engine` has no running registry today (`cancelled` set
only; `session_prompt` fire-and-forget `tokio::spawn`, `main.rs:648`;
`touch_session_times` exists in `types.rs:551` but the runner never calls
it). Add `running: Mutex<HashSet<String>>` + a `tokio::sync::Notify` (or
per-session oneshot map). In the `session_prompt` spawn wrapper: insert on
start, `touch_session_times(busy=true)`, remove + notify + idle stamp on
completion (success *and* failure paths). ~S, one owner (`session.rs` +
one `main.rs` hunk). Everything in this section except generate depends on it.

- **`experimental.session.wait`** — 404 if `!exists`; loop `while running.contains(id) { notify.notified().await }` → 204.
  Idle returns immediately (spec). No timeout parameter in spec; upstream
  `execution.awaitIdle` likewise unbounded. INB=N.
- **`experimental.session.skill`** — body `{id*, resume?}`. Resolve via
  existing `config::discover_skills(directory)` (`skill_file_route` precedent,
  `main.rs:351`): unknown → 404 `SkillNotFoundError{skill}`; push a
  `type:"skill", skill, name, text: content` message (`message_wire` already
  filters this variant) + `record_event("session.skill.activated")`; then
  if `resume != false`, resume execution. Resume is the `M` part: upstream
  `execution.resume` drains context *without* a new user message, but local
  `run_prompt(id, text)` always pushes one (`session.rs:1469`). Refactor the
  loop body into `run_loop(id)` shared by `run_prompt` (after pushing the
  user msg) and `resume(id)` (no push), registered under `RUNREG`.
  `SkillLoadError` 502 exists upstream but local discovery has no load-error
  path — unreachable locally, don't fake it. INB=resume-only (a resume may
  drain a queued user item exactly as `run_prompt` does today).
- **`session.background`** — spec: move active foreground *backgroundable*
  tools into background observation; idle = no-op 204. Upstream needs the
  Job registry (`jobs.backgroundAll` + synthetic notice listing jobs,
  `core/session.ts:558`). Locally tools run synchronously inside
  `run_prompt` (`tools::execute` blocking), so there is nothing to detach
  mid-call. Honest slice (`M`): with `RUNREG`, set a per-session
  `background_requested` flag checked at each step boundary — loop breaks
  after the current tool call, pushes the upstream synthetic text via
  `add_synthetic` (INB=Y through the existing synthetic path, not queue
  drain), stamps idle. Document deviation: in-flight tool call completes
  first; no job list exists to enumerate. Faithful async-tool backgrounding
  is `L` and should not be attempted in the same round.
- **`session.generate`** — `{prompt*}` → `{data:{text, tokens, cost}}`,
  history **not** mutated, usage counts toward session totals. Extract the
  model/provider resolution from `run_prompt` start (`session.rs:1451`)
  into a shared helper; build messages as `system_prompt` + `to_chat(id)` +
  transient `ChatMessage::text("user", prompt)`; call
  `provider.stream_chat(&model, &msgs, &[], session_id)` (no tools),
  collect `TextDelta` + final `Usage` event the way the loop does
  (`prompt_tokens`/`completion_tokens` → `tokens{input,output,reasoning:0,
  cache{read,write}}`, cost `0` — local runner never prices either, keep
  consistent and note it). Bump `info.tokens` via `update_info`
  (`session.rs:1047`) to honor "counts toward totals"; do **not** push any
  message, do **not** enqueue (INB=N — this is the anti-pattern to avoid).
  No provider/model → 503 `ServiceUnavailableError{service}` (spec).
  Success-path test needs a stub provider — unit-test in `session.rs`
  (existing fake-provider tests in `providers/` are the pattern); HTTP test
  can only cover 404/400/503 honestly.
- **`session.command`** — `{name*, text*, files?, agents?, skills?,
  delivery?}` → 204. Upstream: a plugin-fed command registry
  (`core/command.ts`); built-ins `init`/`review` append a template then
  prompt (`plugin/command.ts:46`); config commands from
  `{command,commands}/**/*.md` + config `command` objects evaluate templates
  (`$ARGUMENTS`, `!shell`, `@file`) and prompt, or spawn a subagent session
  (`config/plugin/command.ts`). Locally **none of this exists**:
  `list_commands` hardcodes `[{name:"init"}]` (`main.rs:337`), no template
  texts, no `.opencode/command` scan. Slice (`M`): registry = hardcode-free
  lookup over (a) config-raw `command` definitions if present and
  (b) a minimal built-in table with template strings owned by the
  implementer (flag: template text is behavior — upstream `init.txt`/
  `review.txt` contents are not in this repo; shipping invented templates
  is a documented deviation or defer those two names); execute = evaluate
  `$ARGUMENTS` substitution only, then the exact `session_prompt` path
  (enqueue `user` inbox item with `delivery`, spawn `run_prompt` under
  `RUNREG`) — INB=Y. Unknown name → 404 `CommandNotFoundError{command}`;
  execution failure → 500 `CommandExecutionError{command}`. Subagent-type
  and MCP-prompt commands (`L` tail) return the 500 shape — or better,
  are simply not registered (404), documented.

### 3.4 Read-side experimental session ops

- **`experimental.session.stats`** — aggregate over all sessions (optional
  `project` filter), `from`/`to` ms strings (parse i64; `from >= to` →
  400 — upstream `InvalidRangeError`), `tools=none|summary|detail`
  (default summary; invalid → 400), `timezone` IANA for day grouping.
  Compute in Rust from `Engine::list()` + `messages(id)` (JSON blobs, unlike
  upstream's normalized tables, `core/session/stats.ts` 463 lines):
  sessions = distinct ids with ≥1 user/assistant msg in range; subagents =
  those with `parentID`; prompts = user msgs; steps = assistant msgs;
  tokens/cost summed from stored assistant `tokens`/`cost` (compaction
  messages carry none locally — upstream adds `UsageRecorded(source=
  compaction)` events to totals only; deviation, note it); models[] grouped
  by `{id,providerID,variant}` sorted by total tokens desc; tools from
  assistant tool parts' `state.status` (completed/error → succeeded/failed,
  else unfinished), `durationP50` = median of part durations when present,
  omitted when no samples (spec field is optional). **Timezone blocker:**
  no tz/`chrono` dep in `Cargo.toml`; `Intl.DateTimeFormat` has no std
  equivalent. Options: add `chrono-tz` (new dep — flag it), or support UTC
  + fixed-offset forms and treat unknown IANA as UTC with documented
  deviation. Recommend the dep decision be explicit in the work item.
  Activity/streak from the day map (upstream helpers are ~20 lines).
- **`experimental.session.contextRaw`** — `?includePrompt=true` adds `text`
  on system/tools parts only. Build inside `session.rs` (estimators
  `message_char_estimate`/`estimate_tokens` are private there — new
  `Engine::context_raw(id)` method next to `context_usage`, reusing its
  epoch slicing): `throughSeq` = durable msg count, `source:"estimated"`,
  `model` from session info, `measuredPrompt` = prompt estimate from
  `context_usage`. Parts in wire order: system slices (AGENTS.md chain as
  one/few parts, category from the spec enum), one `tools` part per built-in
  tool def (`wire:"tools.definitions[]"` locally — upstream builds one
  snapshot blob), then one part per active-epoch message
  (`slot:"messages"`, role from message, `ref{kind:"message",messageID}`),
  `index` sequential, `offsetTokens` cumulative. Pending **inbox items are
  excluded** (they are not in `context_messages` — deviation vs upstream
  selection, note it). Fidelity ceiling: upstream categories/titles come
  from real prompt assembly (`context-usage.ts` 1033 lines); local output
  is an honest estimate-shaped index, `source` says so.
- **`experimental.session.log`** — SSE (`text/event-stream`), `?after=`
  (exclusive seq), `?follow=true|false`. Storage already records durable
  events (`Db::insert_event`, called via `record_event` across the engine)
  but `Db::list_events` is global-seq with no session filter
  (`storage.rs:1238`): add `list_session_events(session_id, after_seq, limit)`
  (one SQL predicate) and map rows to the wire item
  (`{id?, event, data: SessionLogItem}` where data is the durable-event
  envelope `{id, created, type, durable:{aggregateID,seq,version}, data}` —
  local rows have `{seq, sessionID, type, data, time.created}`; transform,
  don't invent `version` values without noting them). Non-follow (`S`):
  replay stored, close. Follow (`M`): after replay emit
  `EventLog.Synced` marker at the captured watermark (upstream marker seq
  may exceed last event — its seq space is shared; locally seq is global
  already, so the marker is well-defined), then tail the bus
  (`EventBus::subscribe`, filter `sessionID`) and/or poll the DB by seq —
  pick bus-subscribe with a DB catch-up poll on each wake to avoid missing
  events between replay and subscribe (subscribe **before** replay).
  Unknown session → 404 JSON before any SSE. Existing ignored tests
  `session_log_failure_*` (`tests/official_events.rs:927`) cover the
  failure-event envelope — reuse their expectations.

### 3.5 Machine file ops (experimental ×3) — design exists, store doesn't

Full implementer contract already written: `r6-machine-notes §4.6–4.7`.
State today: routes unregistered; sibling machine routes are ungated stubs
(`machine/remove` always 404 with wrong message, `routes_misc.rs:6358`).
Prerequisite inside the same work item: `MSTORE` (in-memory
`Mutex<HashMap<name, record>>`, flag gate via `resolve_feature_flags` +
`machines_enabled` accessor, 403 when off) per r6 §4.1–4.5 — without it
file ops can only 404. `AppState.password` (landed R7) is the ticket-signing
password source; `basic_auth_matches` helper exists (`routes_misc.rs:3636`).

- **`…/file/ticket`** (`MTIX` mint): parse-only gate — `?path=` required,
  must match `<prefix>:<rooted rest>` (prefix `wrk_*` or
  `^[a-z][a-z0-9-]{1,62}$` ≠ `local`), else 400 `field:path`. **No existence
  check, no 404.** With password: store-based ticket
  `gen_id("ticket") → (exact path, now+3600s)` in a static
  `Mutex<HashMap>` (multi-use — do **not** reuse PTY `TicketStore.consume`;
  verify-without-consume), URL
  `/api/experimental/machine/file/read?path=<enc>&ticket=<t>`, `expires`
  ms. Without password: bare URL, no `expires` key. Deviations vs upstream
  stateless HMAC (restart loses tickets, rotation doesn't revoke) documented
  in r6 §5.4 — revisit only if a crypto dep lands for pairing (§3.6).
- **`…/file/read`** (`MTIX` verify): ticket check first when password set
  (present-but-invalid/expired/wrong-path → 401 even with credentials),
  then flag/parse, then dispatch: `wrk_*` → 404 `MachineNotFoundError`
  ("No workspace named …", no workspace registry locally); unregistered
  name → 404 `MachineNotFoundError`; registered → confine to
  `AppState.directory` (`confine()` exists) and serve via extracted
  `fs_read` core (ETag/Last-Modified/single-range/416 inherited —
  extraction is the `M` in this op). Escape → 404 `FileNotFoundError`
  (repo precedent, r6 §5.6). Registered-name-serves-local-dir is the r6
  §0/§5.1 documented local extension — keep the doc pointer in code.
  Middleware note: global auth must exempt `file/read?ticket=…` (upstream
  pre-verifies the same ticket in middleware); currently the R7 Basic
  middleware would 401 ticketed media requests when a password is set —
  add the exemption in the same change.
- **`…/file/list`**: same pipeline minus ticket (spec has no ticket param;
  password check is handler-level only). Direct children, symlink classified
  by target (dangling omitted — do not reuse `fs_entry`), directories
  first then path asc, entry paths full `<prefix>:<absolute>`.
  `{"data":[{path,type}]}` bare, no `location`.

### 3.6 Server pairing (server ×2)

Store exists: `src/pairing.rs` `PairingStore` (concurrent R7, currently
**unwired** — no `AppState` field, no routes). Two deliberate-looking
deviations from upstream (`server/pairing.ts`: TTL **5 min**, code = 16
random bytes base64url; `server/auth.ts:54`: session token =
`<expiry>.<hmac>` good 400 days, password-rotation revokes):

| | Upstream | `pairing.rs` today | R8 decision needed |
|---|---|---|---|
| TTL | 300 s | 600 s | align or document |
| Code | 16 B b64url (22 chars) | 6-digit | align or document (6-digit is brute-forceable online — no rate limit exists) |
| Token | signed, stateless | 32-hex random, **not stored/verified anywhere** | `AUTHTIX` below |
| Browser | `Accept: text/html` → redirect `/` + `opencode_session[_port]` cookie (HttpOnly, Lax, 400 d) | n/a | implement in connect handler |

- **`server.pair`** (`XS` once store is in `AppState`): `POST /api/pair` →
  bare `{"code","expires_in"}` (spec has no `data` wrapper — return
  `PairingStore::create()` verbatim). Already behind the R7 Basic
  middleware on `/api/*` (upstream also gates via RemoteAccess — no local
  equivalent, skip). Spec declares 403 — reachable only if a future
  remote-access gate lands.
- **`server.connect`** (`M`): `GET /auth/connect/{code}` (middleware already
  exempts `/auth/`). Redeem single-use (store marks redeemed, expired →
  purge; unknown/expired/reused all collapse to the same 401 upstream —
  keep store error kinds internal). Non-browser → bare `{"token"}`;
  browser → 302 `/` + session cookie as above; failure → 401
  (`UnauthorizedError` JSON, or plain text for browsers). The `M` is
  `AUTHTIX`: middleware must accept the issued token (a) as
  `Authorization: Basic opencode:<token>` (upstream `authorized()` treats
  the token as the password field) and (b) as the session cookie. Two
  honest implementations: **store-based** (keep issued tokens in
  `PairingStore`, middleware checks membership — deviation: no
  rotation-revocation, restart loses sessions, same class as MTIX) or
  **HMAC-signed** (add `hmac`+`sha2` deps; then machine tickets §3.5 should
  switch to stateless too — decide once, together). Recommend deciding in
  the pairing work item and noting the machine-ticket consequence.

### 3.7 `pty.connect` — route is `S`, honest package is `M`

Upstream (`handlers/pty.ts:118`): origin → 403 empty; ticket consumed
atomically *before* existence (valid ticket + deleted PTY → upgrade then
close `4404`; replay → 403); no ticket → password auth or 401; cursor:
`Number`, safe-integer `≥ -1` (`-1` = at end; invalid → silent `undefined`,
not 400, for ordinary PTY — contrast persistent's 400); attach replays
chunks + meta frame with cursor, detach ≠ death.

Local blockers, in order: (1) ordinary PTY routes are shape stubs —
`pty_create/get/update/list` never touch `pty_hub` (pid 0, synthesized
shapes, `routes_misc.rs:4775`); (2) `pty_connect_token` mints a bare
`gen_id("ticket")` not in `TicketStore` (`routes_misc.rs:4799`) — a connect
route consuming from the store would reject every legitimately minted
ticket; (3) `ws_handler` spawns a **fresh child per socket** and kills it
on close (`pty_ws.rs:45-51` limitations) — choice-A incoherence already
accepted for persistent connect (`r4-pty-notes §3.4`).

Package (`M`): hub-back ordinary CRUD (`create_with_id`, live pid/status —
update the pinned stub-shape tests deliberately), rewrite
`pty_connect_token` to mirror `persistent_connect_token` (header
`x-opencode-ticket: 1` + origin guard → 403 *before* existence, then 404,
then `pty_tickets.mint`, TTL 300 s documented vs upstream 60 s), add
`pty_connect` mirroring `persistent_connect` (ticket consume pre-upgrade →
403 empty, cursor parse allowing `-1`, `pty_hub.get` → 404
`PtyNotFoundError`, `ws.on_upgrade(ws_handler(cmd, cwd))`). Explicitly
deferred, documented in code: shared-process attach, replay buffer, meta
frame, `4404`/`1012` — that unification is its own `L` (the persistent hub
now has replay-ring/`attach` machinery, `pty_ws.rs:1304+`, but routes don't
use it yet; ordinary PTY should converge there eventually, not grow a
second replay implementation).

### 3.8 Client-MCP (mcp ×2) — token `S`, attach `L/XL`

Design exists: `official-mcp-notes P3` (items 11–14) + upstream test matrix
(6 ignored tests, `tests/official_mcp.rs:738+`).

- **`experimental.mcp.client.token`** (`CMCP` mint): require
  `x-opencode-ticket: 1` header + allowed origin (else 403
  `ForbiddenError` — same guard shape as `persistent_connect_token`);
  validate `name` (`^[a-zA-Z0-9_-]+$`, missing → 400), resolve
  `location[directory]` (must exist → 404 `LocationNotFoundError`);
  mint **single-use** ticket bound to `(name, directory)` — a new small
  store (the PTY `TicketStore` binds pty_id strings only; generalize or
  write a sibling — sibling is less risky). Response per spec:
  `{location:{directory}, data:{ticket, expires_in}}`.
- **`experimental.mcp.client`** (WS attach): origin → 403; ticket present →
  consume (name+directory must match; mismatch/replay → closed/403);
  no ticket → normal credentials or 401; bad name over WS → close before
  open. Then JSON-RPC, one message per text frame: `initialize` →
  `notifications/initialized` → `tools/list` → `tools/call`, forwarding to
  the client-hosted server; tools registered under `<name>_<tool>` in the
  MCP list (local `mcp_list` reads a static store — add the attached server
  as connected for exactly the socket lifetime) and **removed on close**.
  `initialize` rejected → close `1011` "attach failed"; location reload →
  close `1012` (local reload is a stub 204 — socket close on reload needs
  a shutdown broadcast; defer or wire to whatever R7 location tracking
  lands). Session tool-loop integration (upstream test calls a client tool
  from a real run and injects `_meta["ai.opencode/sessionID"]`) requires
  `tools::execute` to become async/dispatching — that is the `XL` tail.
  Recommended R8 slice (`L`): token + WS handshake + full JSON-RPC
  forwarding + `mcp_list` visibility + close semantics, with tool-loop
  calls returning a tool error (documented) until the async-execute
  refactor. Test client: the harness has no WS client — raw-handshake
  helper needed (noted in official-mcp-notes); budget it in this item.

## 4. Round-8 sequencing

File-ownership heat: `src/main.rs` (session routes, AppState, middleware),
`src/session.rs` (engine), `src/storage.rs`, `src/routes_misc.rs`
(machine/project/pty/mcp), `src/pty_ws.rs`, `src/config.rs` (flag accessor),
`Cargo.toml` (only if tz/crypto dep approved). Batches are parallel-safe
across files; within a batch, one integrator owns `main.rs` hunks.

| Batch | Ops | Why this order |
|---|---|---|
| **B1 quick wins** | `message.get` (#1), `view` fix (#2), `project.update` (#3), instructions trio (#4–6), `environment` (#7) | independent, existing/new small stores; instructions+environment are the last `session.rs`/`storage.rs` schema adds of the round |
| **B2 RUNREG** | P0 (§3.3) → `wait` (#13), `skill` (#14), `background` slice (#15) | one `session.rs` owner, sequential; unblocks B5's follow-mode thinking too |
| **B3 machine** | `MSTORE` prerequisite → ticket (#8) → read/list (#9–10) | self-contained in `routes_misc.rs`; auth-exemption hunk in `main.rs` middleware — schedule after B1's integrator |
| **B4 pairing** | `pair` (#11), `connect` + `AUTHTIX` (#12), crypto-dep decision | touches `main.rs` middleware/AppState — do not parallel with B3's middleware hunk; decision gates B3 ticket-store longevity |
| **B5 read-side** | `stats` (#18), `contextRaw` (#19), `log` (#20) | read-only consumers of B1/B2 data (viewed/status events); `storage.rs` query adds after B1's table |
| **B6 generation/command** | `generate` (#16), `command` slice (#17) | both rewire prompt admission; after RUNREG (B2) so spawned runs are tracked |
| **B7 pty** | ordinary-PTY package (#21) | `pty_ws.rs`+`routes_misc.rs`; independent of B1–B6, parallel-safe any time |
| **B8 client-MCP** | token (#22) → WS (#23) | largest, last; token alone (B8a) is shapable early but has zero value until the socket exists |

End-state if B1–B7 land fully and B8 lands its `L` slice: 212/212
registered, with documented deviations concentrated in background
(step-boundary), command (no subagent/MCP commands), stats (compaction
usage, tz), contextRaw (estimate-shaped), log `version` field, machine
local-alias + store tickets, pairing (store tokens or new crypto dep),
pty (choice-A fresh-child), client-MCP (no tool-loop calls).

## 5. Verification per batch

1. `python3 scripts/route-coverage.py` — missing count drops by exactly the
   batch size; no regressions in the 189.
2. `cargo test` (full) + `cargo clippy` under the repo's pedantic lints.
3. Targeted: B1 `cargo test session` (instructions/env store unit tests in
   `session.rs`/`storage.rs` style); B2 a live-provider-free test that a
   prompt registers/unregisters (fake provider pattern in `providers/`);
   B3/B4 HTTP tests with password set **and** unset (ticket/token paths
   differ); B7 WS test needs a raw WS client helper — same helper B8 needs,
   build once in B7.
4. Spec-shape spot checks against `openapi.json` `additionalProperties:
   false` bodies (no stray `location` wrappers on bare-spec ops: pair,
   connect token, project update, machine file ops).

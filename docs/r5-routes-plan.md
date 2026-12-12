# R5 routes plan — the 79 missing operations, batched for Round 6

Owner: this file only (`docs/r5-routes-plan.md`). Inputs, all re-verified
2026-12-12: missing list in `docs/route-coverage.md` (79 ops, lines 52–134),
operation summaries/descriptions/response schemas extracted from
`docs/spec/openapi.json` with python (`operationId` → `summary`/`description`),
and the current engine surface in `src/session.rs`, `src/storage.rs`,
`src/providers/mod.rs`, `src/config.rs`, `src/pty_ws.rs`, `src/main.rs`,
`src/routes_misc.rs`.

Total check: **79 = 27 session + 24 experimental + 11 integration +
11 persistentPty + 6 misc (mcp 2 + server 2 + project 1 + pty 1)**. ✔

## Effort scale

Estimates are for one developer at this codebase's current fidelity
(a working handler over existing engine/store patterns, matching how the
already-registered neighbours behave — several neighbours in
`routes_misc.rs:5273–5289` are `accept_empty`/`accept_list` shape stubs).

| Tier | Meaning |
|---|---|
| S | ≤½ day: handler over an existing engine method/store |
| M | 1–2 days: small new in-memory store or derivation |
| L | 3–5 days: new subsystem or transport semantics |
| XL | >1 week / defer: external daemon, worker protocol, or OS-level PTY |

Where a faithful implementation is much bigger than a shape-level one, both
numbers are given and the gap is named. Merely registering `accept_empty`
handlers would flip coverage numbers without implementing anything; this
plan does **not** recommend that except where no-op *is* the semantics
(idle `background`, cancelling a finished job).

## Batch summary

| # | Batch | Ops | Effort (shape-faithful) | Hard prerequisites |
|---|---|---|---|---|
| 1 | Session param routes | 27 | ~13–19 d shape; revert/diff faithful is XL | running/idle tracking (new), inbox queue (new), file snapshots (absent) |
| 2 | Experimental | 24 | ~11–17 d excl. browser tunnel (XL) | new stores: push, artifacts, machines, spaces, jobs |
| 3 | Integration | 11 | ~8–12 d; OAuth exchange extra | integration registry + attempt store; credential store exists |
| 4 | Persistent PTY | 11 | ~8–13 d | ticket store (misc batch), replay buffer on `PtyHub` (absent) |
| 5 | Misc | 6 | ~4–8 d | ticket store (shared by pty.connect, client-mcp, persistentPty) |

## Dependency order (what must land before what)

1. **Ticket store** (`Mutex<HashMap<ticket,(target,expiry)>>`, pattern
   specified in `docs/r4-pty-notes.md` §Wiring) — blocks `pty.connect`,
   `persistentPty.connect`, `persistentPty.connectToken`,
   `mcp.client`, `mcp.client.token`, `machine.file.ticket`.
2. **Running/idle tracking in `Engine`** (`running: Mutex<HashSet<id>>` +
   `Notify`, set at `run_prompt` entry/exit, `src/session.rs:863`) — blocks
   `session.wait`, `session.view`, faithful `session.background`;
   also un-stubs `session.active` (`main.rs:589` returns `{"data":{}}`).
3. **Inbox queue in `Engine`** (`SessionState.inbox: Vec<Value>`) — refactor
   `session_prompt` (`main.rs:423`, currently spawns `run_prompt`
   immediately and returns a synthetic envelope) to enqueue → deliver.
   Blocks `inbox.*`, faithful `compact`, faithful `command`.
4. **Per-step file snapshots** — absent today (`tools::execute` edits files
   with no snapshot hook). Blocks faithful `revert.*` and `session.diff`.
5. **Push / artifacts / machines / spaces stores** — all self-contained in
   `routes_misc.rs` (static `Mutex<HashMap>` like `VIDEO_JOBS:3806`,
   blob store, `SHELL_RUNS`); blocks nothing else.
6. **Replay buffer + reader thread on `PtyHandle`** — absent today
   (`pty_ws.rs` hub children have null stdout; `ws_handler:427` spawns a
   fresh child per socket). Blocks faithful `persistentPty.connect/snapshot/read`.
7. **Integration registry + attempt store** — blocks all 11 integration ops;
   OAuth token exchange additionally needs each method's token endpoint.

---

## Batch 1 — Session param routes (27 ops)

Path prefix is `/api/session/{sessionID}` unless shown. Existing engine
surface this batch builds on (verified): `Engine::switch_agent` (`session.rs:620`),
`switch_model` (`:626`), `fork_session` (`:540`, full-copy only),
`patch_session`/`update_info` (`:636`/`:585`, `update_info` is private),
`add_synthetic` (`:752`), `run_prompt` (`:863`), `to_chat` (`:794`),
`list_messages_page_ordered` (`:400`), `messages`/`durable_messages` (`:368`/`:500` region),
`Db::list_events(since,limit)` (`storage.rs:1134`, **no session filter**),
`providers::generate_text(registry, "provider/model", prompt, system)`
(`providers/mod.rs:651`), `config::discover_skills` (`config.rs:2693`).
There is **no** inbox queue, revert state, per-session env, instruction
entries, running-set, or command discovery (`list_commands` is a hardcoded
`init` stub, `main.rs:212`).

### 1A — Wire over existing engine (4 ops, S–M, ~1 d)

| # | Op | Semantics (openapi.json) | Handler sketch / engine needed |
|---|---|---|---|
| 10 | POST `/agent` `session.switchAgent` | Change the agent the session uses from its next model call on. `{agent}` → 204 | `engine.switch_agent(id, Value)` **exists**; validate `agent` is string, `exists(id)` else 404 `SessionNotFoundError`. No new engine |
| 23 | POST `/model` `session.switchModel` | Change the model the session uses from its next model call on. `{model:{id,providerID}}` → 204 | `engine.switch_model(id, Value)` **exists**; same 404 mapping. No new engine |
| 22 | GET `/message/{messageID}` `session.message.get` | Retrieve one message of the session by ID → 200 `{data}` | `engine.messages(id)` + find by id, render via `types::message_wire`; unknown session *or* message → 404. No new engine |
| 17 | POST `/fork` `session.fork` | Create a child session with this session's history before a message; omit `before` to copy full history → 200 `{data: Session.Info}` | `fork_session(id)` exists but ignores `before`. **Extend**: `fork_session(id, before: Option<String>)` truncating at the index of `before`; needs a `MessageNotFound` error variant distinct from `SessionNotFound` (spec 404 is either). M |

### 1B — Read-only derivations over messages/events (8 ops, S–M, ~3–4 d)

| # | Op | Semantics | Handler sketch / engine needed |
|---|---|---|---|
| 14 | GET `/context` `session.context` | Retrieve the active context messages (all messages after the last compaction) → 200 `{data:[]}` | **New** `Engine::active_context(id)`: durable messages after last `type=="compaction"`. S |
| 1 | GET `/api/experimental/session/stats` `experimental.session.stats` | Aggregate local session activity, usage, and tool reliability for a time range (`from,to,project,timezone,tools` query) → 200 `{data: SessionStats.Info}` | **New** `Engine::session_stats(range,project,tools)`: iterate `db.list_sessions_including_archived()` + messages; sessions/subagents (parentID), prompts (user count), steps (assistant), token/cost sums from info, tool buckets from tool parts. M |
| 7 | GET `/api/experimental/session/{sessionID}/log` `experimental.session.log` | Read durable session event log after an exclusive aggregate sequence; `follow=true` continues with live events → 200 `text/event-stream` items `{id,event,data}` | **New** `Db::list_events_for_session(id, since, limit)` (today `list_events` is global-only — filter in Rust is possible but scans all sessions) + SSE chain over `bus.subscribe()` copied from `event_stream` (`main.rs:593`). Non-follow M; follow adds the live tail |
| 4 | GET `/api/experimental/session/{sessionID}/instructions/entries` `experimental.session.instructions.entry.list` | List API-managed instruction entries attached to the session → 200 `{data:[{key,value}]}` | **New store**: entries in `info["instructions"]` via `update_info`, or a `Mutex<HashMap<session,Vec>>`. Needs `Engine::{instruction_entries,put_instruction,remove_instruction}`. M (all three ops) |
| 5 | PUT `…/instructions/entries/{key}` `experimental.session.instructions.entry.put` | Attach or replace one durable instruction entry; announced at next step boundary → 204 (400/404/413 on oversize) | Same new engine methods; enforce `InstructionEntryValueTooLargeError` → 413. Announce = include entries in `system_prompt()` (`session.rs:1232`) at `run_prompt` time |
| 6 | DELETE `…/instructions/entries/{key}` `experimental.session.instructions.entry.remove` | Remove one instruction entry; announced at next step boundary → 204 | Same as above. S once store exists |
| 2 | GET `…/context/raw` `experimental.session.contextRaw` | Ordered raw context index: system prompt slices, tool definitions, active-epoch messages (`includePrompt` query) → 200 `{data: RawInfo}` | **New** derivation over `active_context` + `system_prompt()` + `tools::tool_defs()`: parts `[{slot,role,kind,id,chars}]`. M shape-faithful |
| 3 | GET `…/context/usage` `experimental.session.contextUsage` | Per-step provider-delta context occupancy + bucket breakdown for the active epoch (`topItems,includeText`) → 200 `{data: Info}` | **New** derivation: walk steps (assistant messages), bucket message chars/tokens by type/role/tool; `estimatedTotal ≈ chars/4` until per-step usage is trusted. M shape / L exact (`throughSeq`, compaction count need epoch bookkeeping from 1B-14) |

### 1C — Execution-adjacent (7 ops, M, ~4–6 d; needs running-set from dependency 2)

| # | Op | Semantics | Handler sketch / engine needed |
|---|---|---|---|
| 18 | POST `/generate` `session.generate` | Generate transient text from current session context without mutating history; tokens/cost count toward session totals → 200 `{data:{text,tokens,cost}}` (no `location` wrapper) | **New** `Engine::generate_from_context(id, prompt)`: `to_chat(active)` + user prompt → provider `stream_chat` for the session's model (or flatten context into `providers::generate_text(reg, "{pid}/{mid}", …)`); accumulate usage into `info.tokens/cost` via `update_info`; 503 when no provider. M |
| 12 | POST `/command` `session.command` | Run a named command in the session; most commands send a prompt → 204 (404 `CommandNotFoundError`, 500 `CommandExecutionError`) | **New** command resolution: hardcoded `init` + `config.raw["command"/"commands"]` templates (merge logic exists at `config.rs:1868`, discovery does not); expand `{name,text,files,agents,skills,delivery}` → enqueue like prompt (faithful needs 1D inbox; interim: spawn `run_prompt` exactly like `session_prompt`). M interim / L faithful |
| 8 | POST `/api/experimental/session/{sessionID}/skill` `experimental.session.skill` | Activate a skill by appending a skill message and resuming execution (`{id,resume}`) → 204 (404 skill, 409, 502 `SkillLoadError`) | **New** `Engine::activate_skill(id, skill_id, resume)`: `config::discover_skills(dir)` lookup (exists) → `push_message({type:"skill",…})` + `record_event` → spawn `run_prompt` unless `resume==false`. Reuses `add_synthetic` pattern. M |
| 9 | POST `/api/experimental/session/{sessionID}/wait` `experimental.session.wait` | Wait until the session's agent stops running in this process; returns at once when idle → 204 | **New** running-set + `Notify` (dependency 2): `engine.wait_until_idle(id)` awaits until id ∉ running; 404 unknown, 503 per spec when runner unavailable. M with the running-set |
| 16 | PUT `/environment` `session.environment` | Replace the process environment used by local shell commands for this session (`{variables:{k:v}}`) → 204 | **New** `SessionState.env: HashMap<String,String>` + `Engine::set_environment`; thread into `tools::execute`/`run_shell_capture` (`Command::new("bash")` at `tools.rs:246,339` currently inherits process env — add `.envs(...)`). M |
| 27 | POST `/view` `session.view` | Mark the idle transition observed by the viewer as viewed (`{idle:number}`) → 204 | **New** idle bookkeeping: store `info.viewedIdle = idle` via `update_info`; meaningful only with running-set (dependency 2) recording idle-transition seq/time. S on top of it |
| 11 | POST `/background` `session.background` | Move active foreground backgroundable tools into background observation; idle is a no-op → 204 | No async/backgroundable tool registry exists (tools run synchronously inside `run_prompt`). Shape-faithful today: `exists(id)` → 204 no-op (correct for idle, wrong mid-tool). S shape / L faithful (async tool handles) |

### 1D — Inbox queue subsystem (4 ops, L, ~3–5 d; dependency 3)

Spec model (`Session.Inbox.Info` = User | Synthetic | Compaction | Move):
pending items are listed here; delivery moves user/synthetic items into
`session.message.list`. Today `session_prompt` delivers immediately, so
this batch is a refactor of the prompt path, not just three handlers.

| # | Op | Semantics | Handler sketch / engine needed |
|---|---|---|---|
| 19 | GET `/inbox` `session.inbox.list` | List user, synthetic, compaction and move items not yet delivered, oldest first → 200 `{data:[]}` | **New** `Engine::inbox_list(id)` over `SessionState.inbox`. Empty until 1D refactor lands |
| 20 | DELETE `/inbox/{inboxID}` `session.inbox.cancel` | Cancel an inbox item not yet delivered; unavailable items are a no-op → 204 | **New** `Engine::inbox_cancel(id, inbox_id)`: remove if pending, else 204 |
| 21 | PATCH `/inbox/{inboxID}` `session.inbox.update` | Change a pending inbox item's delivery mode; steering wakes execution (`{delivery}`) → 204 (409 on conflict) | **New** `Engine::inbox_update(id, inbox_id, delivery)`: mutate queued item; if delivery becomes steer, spawn `run_prompt` |
| 13 | POST `/compact` `session.compact` | Queue a summary of the session's history; steers by default, runs before next model call → 200 `{data: Session.Inbox.Compaction}` (409 conflict) | **New** `Engine::enqueue_compaction(id, id_opt, delivery)`: push `{type:"compaction",payload}` onto inbox and wake runner; `run_prompt` must drain compaction before next model call and append a `compaction` message (type already in `VALID_MESSAGE_TYPES`). This is the item that also feeds 1B-14 |

### 1E — Revert + diff (4 ops, L shape / XL faithful, ~2–3 d shape)

Needs per-step file snapshots — **absent** (no snapshot hook in
`tools::execute`; `session.diff` upstream compares first/last recorded
snapshots of a turn). Shape tier: staged-boundary marker in `info` +
message truncation; file restoration deferred.

| # | Op | Semantics | Handler sketch / engine needed |
|---|---|---|---|
| 26 | POST `/revert/stage` `session.revert.stage` | Stage/move a reversible session boundary, optionally apply its file changes (`{messageID,files}`) → 200 `{data: Session.Revert}` (409/500) | **New** `Engine::stage_revert(id, messageID, files)`: validate message exists, set `info.revert={messageID,…}`; faithful version records/restores file snapshot — XL |
| 25 | POST `/revert/commit` `session.revert.commit` | Commit staged revert → 204 (409 when nothing staged) | **New** `Engine::commit_revert(id)`: drop messages after boundary (needs new `Db` delete-messages-after method), clear `info.revert`, apply snapshot if present |
| 24 | DELETE `/revert` `session.revert.clear` | Clear staged revert → 204 (409/500) | **New** `Engine::clear_revert(id)`: remove `info.revert` only |
| 15 | GET `/diff` `session.diff` | Structured per-file diffs of files a turn changed; turn = first prompt after idle → next idle; `from/to/context` query → 200 `{data: FileDiff[]}` | **New** turn segmentation over messages + snapshot comparison (`FileDiff{file,patch,additions,deletions,status}`). No snapshots exist, so faithful = XL; shape version can diff against `vcs_diff` helper or return `[]` for unknown turns. Defer faithful |

Batch 1 total: A 4 (S–M) + B 8 (S–M) + C 7 (M) + D 4 (L) + E 4 (L/XL) = **27**. ✔

---

## Batch 2 — Experimental (24 ops)

Neighbours today: `artifacts/machine/job` list/create and `push/settings`
are `accept_list`/`accept_empty` stubs (`routes_misc.rs:5281–5289`); there
are no stores behind them. All handlers below live in `routes_misc.rs`
unless noted; helpers that already exist: `fs_list/fs_read` (incl. ETag/
range, `:634`/`:837`), `mime_for_path`, `blob_*` store pattern, `located()`.

### 2A — Push (8 ops, M, ~2–3 d) — self-contained, best ops/day in this batch

New `PUSH` store: `devices: HashMap<deviceID,Value>`, `session_bells`,
`device_session_bells`, `settings` (replacing the `push/settings` stub).
No notification *sending* is in this spec surface, so a store is the whole
implementation for these ops.

| Op | Semantics |
|---|---|
| GET `/api/experimental/push` `experimental.push.get` | List registered phones with choices, bells, pauses, server-wide pause, shared session bells; never returns callback URLs/keys |
| PUT `/api/experimental/push/device/{deviceID}` `experimental.push.device.register` | Register/renew a phone's relay callback URL + public key (`Push.Register`); answer with server's public key; keeps pause/bells |
| DELETE `/api/experimental/push/device/{deviceID}` `experimental.push.device.remove` | Stop sending notifications to a phone → 204 |
| PATCH `/api/experimental/push/device/{deviceID}` `experimental.push.device.update` | Pause/resume one phone or change its default level (`Push.DevicePatch`) → 404 unknown |
| PUT `/api/experimental/push/device/{deviceID}/session/{sessionID}` `experimental.push.device.session.set` | Choose what one phone gets for one session (`Push.Bell{level,until}`) |
| DELETE `…/push/device/{deviceID}/session/{sessionID}` `experimental.push.device.session.remove` | Let one phone follow shared bell/default for one session again → 204 |
| PUT `/api/experimental/push/session/{sessionID}` `experimental.push.session.set` | Choose what every phone gets for one session (`Push.Bell`) |
| DELETE `/api/experimental/push/session/{sessionID}` `experimental.push.session.remove` | Let every phone follow its default for one session again → 204 |

### 2B — Artifacts (4 ops, M, ~2–3 d)

Dependency: a real artifact store must replace the `accept_*` stubs for
create/list/providers at the same time, or get/update operate on nothing.
Store files in memory as `{fileName: string}` per `Artifact.UpdateInput{files,title,entry,sessionID}`;
`view` serves from the store (no fs traversal). Gate: spec requires
`experimental.artifacts` in Location config — check `config::load(dir).raw`.

| Op | Semantics |
|---|---|
| GET `/api/experimental/artifacts/{artifactID}` `experimental.artifacts.get` | Read an artifact's metadata and file contents (404 `ArtifactNotFoundError`) |
| DELETE `/api/experimental/artifacts/{artifactID}` `experimental.artifacts.delete` | Remove an artifact and its stored files → 204 |
| PATCH `/api/experimental/artifacts/{artifactID}` `experimental.artifacts.update` | Replace an artifact's files at the same ID and URL (`{files}` required) |
| GET `/api/experimental/artifacts/{artifactID}/view/*` `experimental.artifacts.view` | Serve HTML/static files from the local provider at the entry path (wildcard sub-path; reuse `mime_for_path`) |

### 2C — Machines (5 ops, M–L, ~3–5 d shape)

Dependency: `MACHINES` store replacing the machine list/add/link stubs.
File list/read reuse `fs_list`/`fs_read` logic for workspace (local)
paths; remote-machine paths need the (absent) machine relay → 503 shape.
`file.ticket` reuses the shared ticket store (dependency 1), bound to one
path, 1 h TTL. `machine.update` asks a live worker to self-update — no
worker protocol exists → 503/409 shape, XL faithful.

| Op | Semantics |
|---|---|
| GET `/api/experimental/machine/file/list` `experimental.machine.file.list` | List files/dirs directly in a machine-or-workspace directory, dirs first; dangling symlinks omitted. `?path=` required |
| GET `/api/experimental/machine/file/read` `experimental.machine.file.read` | Stream one machine file with ETag/Last-Modified/single-range like `fs.read`; optional `?ticket=` |
| POST `/api/experimental/machine/file/ticket` `experimental.machine.file.ticket` | Create a credential-free read URL for one exact machine path (1 h ticket, survives range requests) |
| DELETE `/api/experimental/machine/{name}` `experimental.machine.remove` | Forget a machine by name, closing live link and revoking its key → 204 |
| POST `/api/experimental/machine/{name}/update` `experimental.machine.update` | Ask an online machine's worker to update itself (`Machine.UpdatePayload{version,mode:drain|force}`) and return its first answer |

### 2D — Spaces (5 ops, L, ~3–4 d) — self-contained

New `SPACES` store: `HashMap<space, BTreeMap<key,(value,revision)>>` +
per-space revision counter + epoch; publish changes on `EventBus` as
`experimental.space.updated/deleted` for subscribers. `subscribe` keys off
the `streamID` from the `/api/event` `server.connected` envelope
(`events::stream_id` exists). Cursors encode `(epoch,space,revision)`.

| Op | Semantics |
|---|---|
| POST `/api/experimental/space/reset` `experimental.space.reset` | Replace the epoch so every client cursor becomes unusable; next sync starts from snapshot → 204 |
| POST `/api/experimental/space/subscribe` `experimental.space.subscribe` | Send 1–100 spaces' changes to an open event stream (catch-up from cursor ≤500, then live) → 204 |
| POST `/api/experimental/space/sync` `experimental.space.sync` | One page per space (≤100 spaces, ≤500 keys total): snapshot page, or delta since cursor; purged delta → snapshot |
| POST `/api/experimental/space/unsubscribe` `experimental.space.unsubscribe` | Stop sending these spaces to a stream, incl. in-flight catch-up → 204 |
| POST `/api/experimental/space/write` `experimental.space.write` | Commit 1–1024 changes in one transaction (≤1 MiB values); string sets, null deletes; each effective change takes next revision |

### 2E — Job cancel (1 op, S shape / M faithful, ~1–2 d)

| Op | Semantics |
|---|---|
| POST `/api/experimental/job/{id}/cancel` `experimental.job.cancel` | Cancel a running background job, interrupting its work; already-finished is a no-op → 204 |

Dependency: there is no general job registry — only `VIDEO_JOBS`
(`routes_misc.rs:3806`) for generate-video, and automations run
synchronously. Shape tier: look up `VIDEO_JOBS`, mark/remove, 204.
Faithful needs the shared job registry its own subagent owns; coordinate,
don't invent a second one.

### 2F — Browser tunnel (1 op, XL — defer)

| Op | Semantics |
|---|---|
| GET `/api/experimental/browser/tunnel` `experimental.browser.tunnel` | Upgrade to a binary WebSocket carrying multiplexed TCP streams for one live desktop browser attachment; requires attachment-bound ticket via authenticated browser RPC, never session ID/cookie alone |

No desktop-attachment subsystem or binary-mux transport exists. Defer
beyond Round 6; not a stub candidate (a fake upgrade would be worse than 404).

Batch 2 total: push 8 + artifacts 4 + machines 5 + spaces 5 + job 1 +
tunnel 1 = **24**. ✔

---

## Batch 3 — Integration (11 ops)

Prerequisite shared by all: an **integration registry** (today
`GET /api/integration` is an `accept_list` stub, `routes_misc.rs:5288`)
plus an **attempt store**. Models from spec: `Integration.Info{id,name,metadata,methods[],connections[]}`,
methods are discriminated (`Integration.CommandMethod|OAuthMethod|KeyMethod|ExternalMethod|EnvMethod`),
attempts keyed by `attemptID`. The existing credential routes
(`credential_*`, `routes_misc.rs` §credential, 5/5 registered) are the
natural landing spot for `connect.key`/`connect.external` results.
All ops take optional `?location=` and render errors as
`IntegrationNotFoundError` / `IntegrationMethodNotFoundError` /
`IntegrationAttemptNotFoundError` (all in spec components).

### 3A — Registry read + discovery (2 ops, M, ~1–2 d)

| Op | Semantics |
|---|---|
| POST `/api/experimental/integration/wellknown` `experimental.integration.wellknown.add` | Discover and persist an experimental wellknown integration source (`{url}`) → 204 (404 on fetch/parse failure) |
| GET `/api/integration/{integrationID}` `integration.get` | Retrieve one integration and its authentication methods → 200 `{data: Integration.Info}` |

Sketch: wellknown fetches `{url}` (reqwest client exists, `main.rs:29`),
parses methods, inserts into registry. Shape tier without fetch: store the
source URL and seed methods from it later — but `integration.get` needs the
registry populated, so fetch belongs in this step.

### 3B — Key / external connect (2 ops, M, ~2 d; needs 3A)

| Op | Semantics |
|---|---|
| POST `/api/integration/{integrationID}/connect/key` `integration.connect.key` | Run a key auth method and store the resulting credential (`{key,answer?,label?}`) → 204 |
| POST `/api/integration/{integrationID}/connect/external` `integration.connect.external` | Run an external auth method, store a reference to its credential source (`{methodID,answer?,label?}`) → 204 |

Sketch: validate method exists and is key/external kind → write through
the credential store → append `Connection.Info` to the integration.

### 3C — Command attempts (3 ops, M–L, ~2–3 d; needs 3A)

Attempt lifecycle with a real child process: spawn like `shell_create`
(thread + capture, `routes_misc.rs:4578`) but keep the `Child` handle so
cancel can kill it.

| Op | Semantics |
|---|---|
| POST `/api/integration/{integrationID}/connect/command` `integration.command.connect` | Begin a command auth attempt (`{methodID,label?}`) → 200 attempt `{attemptID,status,output,…}` |
| GET `/api/integration/{integrationID}/connect/command/{attemptID}` `integration.command.status` | Poll current status and output of a command attempt |
| DELETE `/api/integration/{integrationID}/connect/command/{attemptID}` `integration.command.cancel` | Cancel a command attempt and terminate its process → 204 |

### 3D — OAuth attempts (4 ops, L, ~3–4 d; needs 3A; token exchange is the XL part)

| Op | Semantics |
|---|---|
| POST `/api/integration/{integrationID}/connect/oauth` `integration.oauth.connect` | Begin an OAuth attempt, return authorization details (`{methodID,answer?}`) → 200 attempt |
| GET `/api/integration/{integrationID}/connect/oauth/{attemptID}` `integration.oauth.status` | Poll current status of an OAuth attempt |
| DELETE `/api/integration/{integrationID}/connect/oauth/{attemptID}` `integration.oauth.cancel` | Cancel an OAuth attempt and release its resources → 204 |
| POST `/api/integration/{integrationID}/connect/oauth/{attemptID}/complete` `integration.oauth.complete` | Complete a code-based OAuth attempt and store the credential (`{code?}` — for automatic attempts, `code` is the pasted redirect URL) → 200 |

Sketch: attempt store holds pending state; `complete` exchanges the code
at the method's token endpoint (outbound HTTP, per-method) and stores via
the credential path from 3B. Shape tier (attempt state machine, no real
exchange) is L; real exchange per provider is XL and should ride on 3B.

Batch 3 total: 2 + 2 + 3 + 4 = **11**. ✔

---

## Batch 4 — Persistent PTY (11 ops)

Owner context: `src/pty_ws.rs` provides `PtyHub` (control plane:
`create/get/kill/resize/list`, `:274`ff) and `ws_handler` (data plane,
fresh child per socket, `:427`) — explicitly **not** a real PTY: hub
children have null stdout, no replay buffer, no cursor frame, no
persistence across disconnects (module header + `docs/r4-pty-notes.md`).
`/api/info` already advertises `"persistentPty": true` (`main.rs:64`) —
Round 6 should either land the data plane or revisit that claim.
Prerequisites: ticket store (dependency 1, shared with misc `pty.connect`)
and, for connect/snapshot/read, a **reader thread + replay ring buffer on
`PtyHandle`** (dependency 6). Several ops have no summary/description in
the spec (marked †); semantics inferred from `operationId` + response schema.

### 4A — Control plane over `PtyHub` (5 ops, M, ~2–3 d; needs `PtyHandle` field extensions)

`PersistentPty.Info{id,title,command,args,cwd,status,pid,exitCode,sessionID,userTitle,foregroundProcess}` —
`PtyHandle` needs `title/sessionID/userTitle` fields added in `pty_ws.rs`;
`pty_shape` (`routes_misc.rs:4484`) is the existing shape helper to extend.

| Op | Semantics |
|---|---|
| POST `/api/experimental/session/{sessionID}/terminal` `experimental.persistentPty.create` † | Create a persistent terminal for a session (`PersistentPty.CreateInput{command?,args,title,env,cwd?,size?}`; args/title/env required) → 200 `{data: Info}` (503 server-local selection note in read op) |
| GET `/api/experimental/session/{sessionID}/terminal` `experimental.persistentPty.list` † | List a session's persistent terminals → 200 `{data: Info[]}` |
| GET `/api/experimental/persistent-pty/{ptyID}` `experimental.persistentPty.get` † | Read one persistent terminal's info → 200 `{data: Info}` (404 `PtyNotFoundError`) |
| PUT `/api/experimental/persistent-pty/{ptyID}` `experimental.persistentPty.update` | Resize when `size` present, rename when `title` present; null title clears user title; rename fails 501 while terminal service predates renaming (`{attachmentID?,size?,title?}`) |
| DELETE `/api/experimental/persistent-pty/{ptyID}` `experimental.persistentPty.remove` † | Remove/kill a persistent terminal → 204 |

### 4B — Data plane (4 ops, L, ~4–6 d; needs replay buffer + ticket store)

| Op | Semantics |
|---|---|
| GET `/api/experimental/persistent-pty/{ptyID}/connect` `experimental.persistentPty.connect` | Stream persistent PTY output through the server (WS upgrade; `attachment_id,cursor,role,takeover,input_protocol,ticket` query, ticket/header auth → 403) |
| POST `/api/experimental/persistent-pty/{ptyID}/connect-token` `experimental.persistentPty.connectToken` † | Mint a single-use connect ticket (`PtyTicket.ConnectToken`) bound to this PTY |
| GET `/api/experimental/persistent-pty/{ptyID}/snapshot` `experimental.persistentPty.snapshot` † | Snapshot: `{info,text,checkpoint(base64),cursor{x,y}}` — requires retained screen text |
| GET `/api/experimental/session/{sessionID}/terminal/read` `experimental.persistentPty.read` | Read last physical rows of the session's most recently controlled terminal without taking control (`?lines=`); null when no current terminal; selection is server-local, resets on restart |

Sketch: extend `ws_handler` with a handle-owning variant — reader threads
on the handle append output chunks to a bounded replay buffer; connect
replays from `cursor` then streams live; snapshot/read render the buffer's
tail (blank rows preserved, dims/cursor relative to live screen). This is
the same unification `docs/r4-pty-notes.md` "Wiring choice A" defers for
plain `pty.connect`; do it once here and reuse for batch 5.

### 4C — Daemon lifecycle (2 ops, M shape / L faithful, ~2–4 d)

| Op | Semantics |
|---|---|
| POST `/api/experimental/persistent-pty/handoff` `experimental.persistentPty.handoff` † | Hand off to the persistent-pty daemon → 200 `{handoff: PersistentPty.Handoff{directory,instanceID,ticket,expiresAt} \| null}` |
| POST `/api/experimental/persistent-pty/shutdown` `experimental.persistentPty.shutdown` † | Shut down the persistent PTY service → 204 |

There is no daemon process to hand off to; shape tier mints a ticket +
instanceID and returns it, shutdown kills all hub entries. Faithful
handoff (real daemon takeover) is XL and should not gate 4A/4B.

Batch 4 total: 5 + 4 + 2 = **11**. ✔

---

## Batch 5 — Misc (6 ops)

### 5A — Project update (1 op, S, ~½ d)

| Op | Semantics |
|---|---|
| PATCH `/api/project/{projectID}` `project.update` | Update project canonical directory, display metadata, workspace commands (`{canonical?,name?,icon?,commands?}`) → 200 `Project` (bare, no `located` wrapper; 404 `ProjectNotFoundError`) |

Sketch: `project_list` (`routes_misc.rs:4707`) currently hardcodes the
single `global` project — introduce a small static `PROJECTS` store seeded
with it; PATCH merges fields and returns the record. No engine change.

### 5B — PTY connect (1 op, M, ~1–2 d; needs ticket store)

| Op | Semantics |
|---|---|
| GET `/api/pty/{ptyID}/connect` `pty.connect` | Establish a WebSocket streaming PTY output and accepting terminal input (`cursor,ticket` query; 403 bad ticket, 404 unknown PTY) |

Sketch (per `docs/r4-pty-notes.md` wiring spec): consume ticket **before**
upgrade (403, and a consumed ticket replays to 403; valid ticket +
deleted PTY → 404), then `pty_hub.get(id)` →
`ws.on_upgrade(|s| pty_ws::ws_handler(s, handle.cmd, handle.cwd))`.
Choice-A incoherence (socket child ≠ hub child) is acceptable only until
batch 4B's handle-owning transport lands; then both routes share it.
Also upgrade `pty_connect_token` (`routes_misc.rs:4520`, currently mints a
ticket that is never stored) to insert into the ticket store — its
response shape `{"ticket","expires_in":300}` is test-pinned, keep it.

### 5C — Server pairing (2 ops, M, ~1–2 d)

| Op | Semantics |
|---|---|
| POST `/api/pair` `server.pair` | Create a short-lived, single-use pairing code for a `/auth/connect/:code` link → 200 `{code,expires_in}` |
| GET `/auth/connect/{code}` `server.connect` | Redeem a pairing code: browsers get a session cookie + redirect to the web app; JSON-accepting requests get a session token (`{token}`) to use as the password |

Sketch: `PAIR_CODES` store `code → (expiry, used)`; pair requires auth —
reuse the password sources already coded for heap-dump
(`OPENCODE_RUST_PASSWORD`/`OPENCODE_SERVER_PASSWORD`/`OPENCODE_PASSWORD`,
`routes_misc.rs:3496`) rather than inventing new auth. Redeem is
single-use; JSON branch returns the configured password as the token,
browser branch sets cookie + redirects (route is outside `/api/`, so the
CORS/site middleware's `/api` gate at `main.rs:690` doesn't apply — check
the fallback handler doesn't swallow it).

### 5D — Client MCP (2 ops, M skeleton / L faithful, ~2–4 d; needs ticket store)

| Op | Semantics |
|---|---|
| POST `/api/experimental/client-mcp/token` `experimental.mcp.client.token` | Create a short-lived single-use ticket for opening a client-MCP WebSocket from a browser (`?name=` required, optional `x-opencode-ticket` header) → 200 `{location, data: PtyTicket.ConnectToken}` |
| GET `/api/experimental/client-mcp` `experimental.mcp.client` | Upgrade to a WebSocket over which the client hosts an MCP server named by `?name=`; its tools stay available while the socket is open, one JSON-RPC message per text frame |

Sketch: token op is the shared ticket store bound to `(location,name)`.
The WS op's faithful form needs client-hosted tools registered into the
tool loop (`tools::tool_defs`/`execute` are static today) for sessions in
that location — that integration is the L part. Skeleton tier: upgrade,
validate ticket, hold the socket in a registry and forward JSON-RPC;
registering its tools into `run_prompt` is the follow-up. Do not block
batch 5B/4B on this.

Batch 5 total: project 1 + pty 1 + server 2 + mcp 2 = **6**. ✔

---

## Recommended Round 6 priority order

Ordered by (ops unblocked × existing-surface reuse) ÷ effort, dependencies
first. Numbers are cumulative ops registered.

1. **Ticket store + `pty_connect_token` storage** (foundation, ~½ d,
   0 ops alone) — unblocks 5B, 4B token, 5D token, 2C file ticket.
2. **Batch 1A + 1B** (12 ops, ~4–5 d) — pure wiring over existing engine;
   `fork` before-truncation and `active_context` are the only engine
   changes. Highest test-surface payoff (official session tests).
   Include the **running-set** here (dependency 2) even though its ops
   are in 1C, so `wait`/`view` don't need a second pass.
3. **Batch 5A + 5C** (3 ops, ~2 d) — project update and pairing are
   self-contained S/M with no prerequisites; do them while 1B reviews run.
4. **Batch 1C** (7 ops, ~4–6 d) — `generate`, `skill`, `environment`,
   `wait`, `view` are M each on top of step 2's running-set; `command`
   interim (spawn `run_prompt`) and `background` no-op-shape are honest
   at current fidelity, flagged in code. Faithful `command` waits for 6.
5. **`pty.connect` (5B)** (1 op, ~1–2 d) — lands the choice-A transport;
   rewire to 4B's handle transport when it exists.
6. **Batch 1D inbox + compact** (4 ops, ~3–5 d) — the prompt-path refactor;
   do it *before* declaring `command` faithful. Nothing else in Round 6
   depends on it, so it can slip a round without blocking others.
7. **Batch 2A push** (8 ops, ~2–3 d) — self-contained store; best
   ops-per-day ratio in the whole plan. Slots in anywhere.
8. **Batch 2B artifacts + 2C machine files (local shapes)** (7 ops,
   ~4–6 d) — both are store + reuse of `fs_*` helpers; machine
   `update`/remote relay stays 503-shaped.
9. **Batch 3A + 3B** (4 ops, ~3–4 d) — registry + key/external; the
   credential-store write-through is the only real integration.
10. **Batch 4A control plane** (5 ops, ~2–3 d) — `PtyHub` exists; only
    `PtyHandle` field extensions are new. Deliberately before 4B so
    connect/snapshot have real records to attach to.
11. **Batch 4B data plane** (4 ops, ~4–6 d) — replay buffer on the handle;
    simultaneously upgrades 5B's `pty.connect` to the unified transport.
12. **Batch 2D spaces** (5 ops, ~3–4 d) — self-contained; parallelizable
    with anything, no dependencies either way.
13. **Batch 3C command attempts** (3 ops, ~2–3 d) — after 3A/3B; real
    child-process attempts reuse `shell_create`'s spawn pattern.
14. **Batch 1E shape tier** (4 ops, ~2–3 d) — staged-revert marker +
    message truncation + `[]` diff only if snapshot work is explicitly
    deferred; label the fidelity gap in the handler comment. Do not
    present as faithful revert.

**Defer beyond Round 6** (register nothing, or 503-shape only):
browser tunnel (2F, XL), machine worker update faithful (2C), OAuth
token exchange faithful (3D complete), persistent-pty handoff faithful
(4C), faithful revert/diff snapshots (1E), client-MCP tool hosting into
the prompt loop (5D faithful), general job registry for `job.cancel`
faithful (2E — needs its owning subagent's design), space subscribe
catch-up edge semantics if 2D runs short.

**Round 6 achievable subset if only ~half the round is available:**
steps 1–5 + 7 = 1A/1B 12 + 1C 7 + 5A/5C 3 + 5B 1 + 2A 8 = **31 ops**
(coverage 133 → 164/212 ≈ 77%), with 1D, 2B–2E, 3, 4 as the following
round. Everything in steps 1–5 is independent of the inbox refactor and
the PTY replay buffer, which are the two items most likely to slip.

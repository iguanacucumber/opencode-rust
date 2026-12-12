# R5 session notes — engine methods + main-route wiring spec

Round 5, subagent 2/24. Scope owned: `src/session.rs` only (+ this note).
No routes were wired in `src/main.rs` / `src/routes_misc.rs` by this round;
§3 is the exact wiring spec for the main agent.

Sources: `docs/route-coverage.md` (missing `session` ops, 27) and
`docs/spec/openapi.json` (parameters / request / response schemas, extracted
with python3).

## 1. Engine methods added (`src/session.rs`, existing methods untouched)

| Method | Signature | Behavior |
|---|---|---|
| `context_usage` | `pub fn context_usage(&self, id: &str) -> Value` | Exact spec `SessionContextUsage.Info` required fields (`sessionID, throughSeq, compacted, compactionCount, estimatedTotal, window, cache, media, prompt, buckets, steps`), no extras (schema is `additionalProperties: false`). Estimate only: per-message tokens = `ceil(chars/4)` (text parts + compaction `summary` + serialized tool `input`s), over the active epoch (durable messages from the last completed compaction onward). `prompt.source = "estimated"`; `prompt.system` = session dir's AGENTS.md chain entry when non-empty; `prompt.tools` = built-in tool defs; neither carries verbatim `text`. `steps` = epoch assistant messages with stored provider `tokens` verbatim (0 when absent); `window.limit` = registered model's `limit.context`, else `0` (unknown). Unknown session → same shape, zeroed message fields (handler must 404 via `exists()`, §3). |
| `context_messages` | `pub fn context_messages(&self, id: &str) -> Vec<Value>` | Active context: durable messages from the last completed compaction (inclusive) onward, else all. Backs `session.context`. |
| `diff_turns` | `pub fn diff_turns(&self, id: &str) -> Vec<Value>` | Spec `FileDiff.Info` entries (`file, patch, additions, deletions, status`) reconstructed **only** from recorded `write`/`edit` tool inputs in assistant messages — no snapshots exist in this engine. `patch` has `---/+++` headers and `+/-` lines but no `@@` hunks; `write` stats count `content` lines (deletions = prior recorded `write` line count for that file); `edit` counts `oldString`/`newString` lines. `status`: `added` only if file was never edited/re-written, else `modified`; never `deleted`. `[]` when nothing was recorded. |
| `compact` | `pub fn compact(&self, id: &str) -> Result<Value, SessionError>` | Appends + stores (DB and memory, via `push_message`) a `completed`/`manual` compaction message whose `summary` is the first user message's text truncated to 500 chars (deterministic local summary — **no provider call**). Returns the stored message (`Session.Message.Compaction.Completed` fields + internal `sessionID`/`role`). `Err(SessionError::NotFound)` for unknown sessions. Emits `session.compaction` bus/DB events. |

Pre-existing, reused by §3: `fork_session(id) -> anyhow::Result<Value>`
(full-history copy; title gains ` (fork)`), `switch_agent(id, Value)`,
`switch_model(id, Value)`, `messages(id)`, `get(id)`, `exists(id)`.

### Deliberately NOT added: `generate_from_context`

No fake `{text: ""}` placeholder was added. Spec `POST /api/session/{id}/generate`
(`session.generate`) takes `{prompt*}` (required — not a model), must generate
"without mutating session history", and returns
`SessionGenerateResponse {data: {text, tokens, cost}}`. The only generation
path here, `run_prompt`, mutates history by construction (pushes user +
assistant messages and executes tools), so it cannot back this route honestly.
Wiring it needs a transient provider call over `to_chat()` output with usage
accounting decoupled from `run_prompt` — deferred, see §3 row `generate`.

### Tests added (in `src/session.rs` `mod tests`; not run — no cargo this round)

- `context_usage_estimates_active_epoch_and_matches_spec_shape` — exact Info
  field set, chars/4 bucket/step math, stored-token passthrough, `limit: 0`.
- `context_usage_starts_new_epoch_at_compaction` — fixture epoch at
  `msg_compaction`, bucket split compaction/baseline/chat, `context_messages`
  slicing, unknown-session zero shape.
- `compact_stores_truncated_first_user_text` — 600→500 char truncation, stored
  in memory + DB + type-filter page, context boundary, `NotFound`.
- `diff_turns_reconstructs_from_recorded_tool_inputs` — write+edit aggregation,
  exact `FileDiff.Info` field set, empty cases.

## 2. Conventions the wiring must follow (from existing `src/main.rs`)

- Success envelope: `Json(json!({"data": …}))`; stored messages pass through
  `crate::types::message_wire` (see `session_synthetic`, `src/main.rs:397`).
- 404 session: `(StatusCode::NOT_FOUND, Json(crate::types::not_found("SessionNotFoundError", "sessionID", &id)))`
  (see `session_move`, `src/main.rs:337`); 400: `crate::types::invalid_request(&msg)`.
- Handler naming: `session_<snake>`; registration in the router builder next
  to the existing session routes (`src/main.rs:793–806`), patterns verbatim
  with `{sessionID}`.
- Axum static-vs-param: `/api/experimental/session/stats` (static) and
  `/api/experimental/session/{sessionID}/…` coexist (precedent:
  `/api/session/active` vs `/api/session/{sessionID}`).

## 3. Route wiring spec — all 27 missing `session` ops

Dispositions: **READY** = engine method exists, wire as shown.
**EXISTING** = pre-existing engine method, wire as shown.
**DEFER** = no honest backend this round; do not register a stub/fabricated
response. (Registering only READY/EXISTING rows raises coverage by 7.)

| # | Method & path | operationId | Handler (register in `src/main.rs`) | Engine / disposition |
|---|---|---|---|---|
| 1 | POST `/api/session/{sessionID}/compact` | `session.compact` | `session_compact` → `.route("/api/session/{sessionID}/compact", post(session_compact))` | **READY** `compact()`. Req body `{id?, delivery?}` (`delivery` ∈ `steer`\|`queue`, default `steer`; invalid → 400). `Ok(msg)` → `{"data": {"id": msg.id, "sessionID": id, "time": msg.time, "type": "compaction", "payload": message_wire(&msg), "delivery": delivery}}` (spec `Session.Inbox.Compaction`; `payload` is any-non-null). `id` in body is **not** honored by `Engine::compact` — ignore it (extend the signature if upstream parity is required). Err `NotFound` → 404. |
| 2 | GET `/api/session/{sessionID}/context` | `session.context` | `session_context` → `get(session_context)` | **READY** `context_messages()`. 404 if `!exists(id)`. `data` = messages mapped through `message_wire`. |
| 3 | GET `/api/session/{sessionID}/diff` | `session.diff` | `session_diff` → `get(session_diff)` | **READY** `diff_turns()`. 404 if `!exists(id)` (engine returns `[]` for unknown too). `data` is already wire-shaped — do **not** `message_wire`. Query `from`/`to`/`context` accepted and ignored (no snapshot ranges exist; invalid-`from` 404 `MessageNotFound` not honored). |
| 4 | GET `/api/experimental/session/{sessionID}/context/usage` | `experimental.session.contextUsage` | `session_context_usage` → `get(session_context_usage)` on `/api/experimental/session/{sessionID}/context/usage` | **READY** `context_usage()`. 404 if `!exists(id)`. `data` = returned `Value` verbatim. Query `topItems`/`includeText` ignored (all bucket items included; never any verbatim text). |
| 5 | POST `/api/session/{sessionID}/fork` | `session.fork` | `session_fork` → `post(session_fork)` | **EXISTING** `fork_session()`. Req body `{before}` (optional/nullable). `Ok(info)` → `{"data": info}` (spec `Session.Info`); anyhow Err → 404 `SessionNotFoundError` (pattern of `session_synthetic`). **Limitation:** `before` boundary is ignored — full history always copied. |
| 6 | POST `/api/session/{sessionID}/agent` | `session.switchAgent` | `session_switch_agent` → `post(session_switch_agent)` | **EXISTING** `switch_agent(id, body["agent"])`. Req `{agent*}`; missing → 400. `Ok` → 204 No Content (spec has no 200); Err → 404. |
| 7 | POST `/api/session/{sessionID}/model` | `session.switchModel` | `session_switch_model` → `post(session_switch_model)` | **EXISTING** `switch_model(id, body["model"])`. Req `{model*}`; missing → 400. `Ok` → 204; Err → 404. |
| 8 | POST `/api/session/{sessionID}/generate` | `session.generate` | — | **DEFER** (see §1). Needs transient, non-mutating provider generation from `to_chat(id)` + `body.prompt`; response `SessionGenerateResponse {data:{text,tokens,cost}}`, 503 `ServiceUnavailableError` when no provider/model resolves. Do not wire to `run_prompt` or a placeholder. |
| 9 | GET `/api/experimental/session/{sessionID}/context/raw` | `experimental.session.contextRaw` | — | **DEFER-helper**. Response `SessionContextUsage.RawInfo` (`sessionID, throughSeq, source, model?, measuredPrompt, parts[]`; part needs `index, slot, wire, role, category, title, chars, tokens, offsetTokens`). Buildable from `context_usage()` + `context_messages()`, but the chars/tokens estimators (`message_char_estimate`/`estimate_tokens`) are private to `session.rs` — main agent should either promote a `pub(crate)` helper in a follow-up or compute parts via a new engine method. Do not duplicate the estimator silently in `main.rs`. Query `includePrompt` would add `text` on system/tools parts only. |
| 10 | GET `/api/experimental/session/stats` | `experimental.session.stats` | — | **DEFER-tests** (handler-computable, not this round). `data` = `{range{from,to}, sessions, subagents, prompts, …}` computed from `list()` + `messages()` over query `from/to/project/timezone/tools`; needs field-by-field spec check + tests before wiring. |
| 11 | GET `/api/session/{sessionID}/message/{messageID}` | `session.message.get` | `session_message_get` (when wired with tests) | **DEFER-tests**. Trivially backed by `messages(id)` find-by-id → `message_wire`, 404 `SessionNotFoundError` if `!exists(id)`, else `MessageNotFoundError` if id absent. One-liner engine-wise; left out here only because this round's tests cover the four new methods. |
| 12 | GET `/api/experimental/session/{sessionID}/log` | `experimental.session.log` | — | **DEFER**. SSE (`text/event-stream` of `SessionLogItemEncoded`), query `after`/`follow`. Events are recorded (`Db::insert_event` via `record_event`) but there is no read-back cursor/SSE handler for session logs yet. |
| 13 | GET `/api/experimental/session/{sessionID}/instructions/entries` | `experimental.session.instructions.entry.list` | — | **DEFER**. No instruction-entry storage on `SessionState`/info (would need a home, e.g. `info["instructions"]`, plus persistence). `data` = array of `{key, value}`. |
| 14 | PUT `/api/experimental/session/{sessionID}/instructions/entries/{key}` | `experimental.session.instructions.entry.put` | — | **DEFER** with #13. Req `{value*}` → 204. |
| 15 | DELETE `/api/experimental/session/{sessionID}/instructions/entries/{key}` | `experimental.session.instructions.entry.remove` | — | **DEFER** with #13. → 204. |
| 16 | POST `/api/experimental/session/{sessionID}/skill` | `experimental.session.skill` | — | **DEFER**. Req `{id*, resume?}` → 204; needs skill-drive execution path (no engine support). |
| 17 | POST `/api/experimental/session/{sessionID}/wait` | `experimental.session.wait` | — | **DEFER**. Needs an idle/waiter registry (`run_prompt` is fire-and-forget via `tokio::spawn` in `session_prompt`); none exists. |
| 18 | POST `/api/session/{sessionID}/background` | `session.background` | — | **DEFER**. No background-task registry in `Engine`. |
| 19 | POST `/api/session/{sessionID}/command` | `session.command` | — | **DEFER**. Req `{name*, text*, files?, agents?, skills?, delivery?}`; slash-command expansion/execution does not exist in the engine. |
| 20 | PUT `/api/session/{sessionID}/environment` | `session.environment` | — | **DEFER**. Req `{variables*}` → 204; no per-session environment store (tool execution uses process env/CWD). |
| 21 | GET `/api/session/{sessionID}/inbox` | `session.inbox.list` | — | **DEFER**. Prompt delivery is immediate (`session_prompt` spawns `run_prompt`); there is no inbox queue model (`Session.Inbox.*` variants) to list. |
| 22 | DELETE `/api/session/{sessionID}/inbox/{inboxID}` | `session.inbox.cancel` | — | **DEFER** with #21. → 204. |
| 23 | PATCH `/api/session/{sessionID}/inbox/{inboxID}` | `session.inbox.update` | — | **DEFER** with #21. Req `{delivery*}` → 204. |
| 24 | DELETE `/api/session/{sessionID}/revert` | `session.revert.clear` | — | **DEFER**. No revert/snapshot state — `diff_turns` is reconstructed from tool inputs only (§1), there is nothing staged to clear. |
| 25 | POST `/api/session/{sessionID}/revert/commit` | `session.revert.commit` | — | **DEFER** with #24. |
| 26 | POST `/api/session/{sessionID}/revert/stage` | `session.revert.stage` | — | **DEFER** with #24. Req `{messageID*, files?}`, `data` = `{messageID*, partID?, snapshot?, files?}` — no snapshot ids exist to return. |
| 27 | POST `/api/session/{sessionID}/view` | `session.view` | — | **DEFER**. Req `{idle*}` → 204; view/idle markers exist only as imported message types, nothing produces or consumes a "viewed up to idle" cursor. |

### Registration block (insert after `src/main.rs:806`, inside the same builder)

```rust
.route("/api/session/{sessionID}/compact", post(session_compact))
.route("/api/session/{sessionID}/context", get(session_context))
.route("/api/session/{sessionID}/diff", get(session_diff))
.route("/api/experimental/session/{sessionID}/context/usage", get(session_context_usage))
.route("/api/session/{sessionID}/fork", post(session_fork))
.route("/api/session/{sessionID}/agent", post(session_switch_agent))
.route("/api/session/{sessionID}/model", post(session_switch_model))
```

Note: rows 5–7 use pre-existing engine methods, so a main agent wiring all
READY/EXISTING rows registers 7 routes and should re-run
`python3 scripts/route-coverage.py` (session: 19/46 → 26/46).

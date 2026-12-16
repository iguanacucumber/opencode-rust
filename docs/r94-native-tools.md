# R94 — Native client tools (`question`, `skill`, `todowrite`, `subagent`)

Date: 2026-12-16. Base commit `4bf6f42`.

## Changes

- **Tool catalog** (`src/tools.rs`): added native definitions matching
  upstream v2.5.1 `tool/plugin/{question,skill,todo,subagent}.ts`:
  `question` (non-empty `questions`, per-question header/options/multiple),
  `skill` (`id`), `todowrite` (`todos` content/status enum) and `subagent`
  (`agent`, `description`, `prompt`, optional `model`/`sessionID`).
  `todowrite` is gated by the opt-in `todo` feature flag in
  `visible_tool_defs` (absent by default, matching upstream Flag gate).
- **Managed/session permissions** (`src/tools.rs`): permission requests
  derive upstream leaf assertions — `question` action `question` resource
  `*` (no save), `skill` action `skill` resources/save `[id]`, `todowrite`
  action `todowrite` resource/save `*`, `subagent` action `subagent`
  resources/save `[agent]`.
- **Question tool + form events** (`src/routes_misc/forms.rs`,
  `src/session.rs`): creates a session form (`title: "Questions"`,
  `metadata.kind: "question"` with `tool.{messageID,id}`, fields `q0...`
  with `string`/`multiselect`, `custom: true`, options), emits exact
  `form.created`/`form.replied`/`form.cancelled` ephemeral bus events from
  both HTTP form routes and internal question handling, polls the shared
  form store while checking session cancellation, and projects answers as
  `User has answered your questions: ...` with `metadata.answers`. A
  cancelled form with message becomes model-facing `tool.execution`; a
  bare dismissal aborts the tool part/step; session interruption cancels
  the pending form.
- **Skill tool** (`src/tools.rs`, `src/session.rs`): resolves local skills
  and MCP prompt skills via `mcp_runtime::resolve_skill_blocking`, samples
  up to 10 sorted resource files (excluding `SKILL.md`), renders upstream
  `Skill.toModelOutput` (`<skill_content name="...">`, base directory,
  `<skill_files>`), prefixes MCP bodies with the server-origin note, and
  returns metadata `{name, directory}`. Unknown/load failures return
  `Unable to load skill {id}` as `tool.execution`.
- **Todo tool** (`src/session.rs`): validates the todo list, emits
  upstream `summarize` text (`Todos updated: ...`, empty `Todos cleared`)
  and `metadata.todos`.
- **Subagent tool + background-result delivery** (`src/session.rs`,
  `src/job.rs`, `src/main.rs`): resolves agents/modes, enforces
  `experimental.subagent_depth` (default 1), validates explicit model refs
  (catalog presence, chat-only model type, variant availability), creates
  or continues a child session (switching agent/model when requested),
  enqueues the child prompt, starts/continues the child `subagent` job and
  returns the upstream background-running text with metadata
  `{sessionID, status: "running"}`. Child jobs drain steered follow-up
  inbox items; on idle/failure/cancel the engine writes the
  `<background-result kind="subagent" state="..." description="...">`
  synthetic message + synthetic inbox item to the parent (metadata
  `{source:"subagent", childID, agent, state}`) and wakes the parent via a
  synthetic-only prompt loop (no extra user bubble) unless a revert is
  staged. The server bootstrap now attaches the shared `JobStore` and a
  weak `Arc<Engine>` self handle for background child launches.

## Tests

- New `tests/native_tools.rs` (real server binary + local mock SSE
  provider, serial port): question form create/reply/metadata/content and
  cancellation-with-message error replay; skill content/file sampling and
  metadata; todowrite flag-on metadata/summary and flag-off catalog
  absence; subagent spawn (child session fields, background result notice,
  parent wake, job completion, consumed synthetic inbox) and continuation
  reusing the same child with a second notice.

## Remaining

- `patch` native tool and its lark grammar/multi-file hunk application
  remain unimplemented.
- Skill permission versioning for MCP-origin skills (`id@version`
  resources/save) is currently plain `[id]`.
- Subagent description does not yet append the dynamic "Available
  subagents" list from the session context hook.

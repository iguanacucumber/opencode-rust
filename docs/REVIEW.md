# Code review — main / session / types / providers

- **Subject:** `src/main.rs`, `src/session.rs`, `src/types.rs`,
  `src/providers/mod.rs`, `src/providers/go.rs`,
  `src/providers/openrouter.rs` (read 2026-12-12 ~16:15 UTC;
  files were being edited by parallel agents during the review —
  line numbers are that snapshot, approx. `session.rs` grew
  214 → 515 lines mid-review).
- **Kind:** application (binary crate, edition 2024, MSRV 1.85 per
  `Cargo.toml`), not a library. Simplicity bar applies.
- **Lint config found:** `Cargo.toml` `[lints.clippy] all` +
  `pedantic = warn`; `#![forbid(unsafe_code)]` (`src/main.rs:1`);
  release `panic = "abort"` (`Cargo.toml:37`).
- **Machine checks:** `cargo fmt/clippy/test` **not run** — this
  review was scoped no-cargo (prebuilt binary only, see
  `docs/PERF.md`). Anything clippy already reports is therefore
  still open here, not cleared.
- Counts (in-scope files): 15× `lock().unwrap()`, 54× `.clone()`,
  48× `unwrap_or*`, 19 provider `#[test]`s (go 7, openrouter 12),
  0 tests in main/session/types/providers-mod.

Severity: **blocking** = wrong behaviour / reachable panic on
outside input; **should-fix** = real defect; **note** = may decline.

## Blocking

- `src/session.rs:411` — blocking: malformed streamed tool-call
  arguments silently become `{}` (`unwrap_or(empty object)`) and the
  tool still executes at `src/session.rs:439` with wrong/default
  inputs. Return/persist a provider error instead of executing.
- `src/providers/mod.rs:63-71` — blocking: unparseable SSE lines and
  payloads without `choices` (incl. upstream `{"error":…}` bodies)
  are silently `continue`d; a failed upstream stream becomes an
  empty-but-successful assistant message. Surface as stream error
  (log line content/length) instead.
- `src/main.rs:187,228,258` + `src/session.rs:68,80,85,95,99,108,119,158,175,236,311,341`
  — blocking: 15× `lock().unwrap()` on `sessions`/`cancelled`. A
  panic while holding the guard (e.g. `Value` indexing at
  `src/main.rs:190-196` on a DB-loaded non-object `info` inserted at
  `src/session.rs:119`) poisons the mutex in dev and, with release
  `panic = "abort"`, aborts the whole server anywhere a handler
  panics. Use a lock helper that logs + 500s (or recovers poison
  after checking invariants); validate `info.is_object()` first.
- `src/session.rs:83-91` — blocking: `list()` only falls back to DB
  when memory is empty, contradicting its comment; once any session
  exists in memory, DB-only sessions vanish from the list, and
  `get()` (`src/session.rs:79-81`, memory-only) 404s sessions that
  `list()` showed after a restart. Merge memory + DB by id.

## Should-fix

### Errors swallowed / context lost

- `src/session.rs:67,94,156,235`, `src/main.rs:200` — should-fix:
  DB errors discarded with `.ok()` (create returns an unpersisted
  session, fork persists info but may drop messages mid-loop,
  `push_message` diverges memory vs DB, delete ignores DB result).
  Propagate or at minimum `tracing::warn!` with session id.
- `src/session.rs:87,102,114,118` — should-fix:
  `unwrap_or_default()` makes DB failure indistinguishable from
  empty/not-found; in `load_or_get` a DB read error reports
  "session not found" (`src/session.rs:117`).
- `src/session.rs:312,321-322` — should-fix: `context("session not
  found"/"model not found"/"provider not found")` names no id —
  include `session_id`/`pid`/`mid` (contrast the good step+session
  context at `src/session.rs:351,395`).
- `src/main.rs:239` — should-fix: spawned-task failure published as
  `e.to_string()`, dropping the anyhow chain; use `{e:#}` as
  `push_provider_error` already does (`src/session.rs:221`).
- `src/main.rs:28-33` — should-fix: `http_client()` build failure
  silently becomes `unwrap_or_default()` (loses UA + 600 s timeout);
  `src/main.rs:44-47` — `located()` serializes to `Value::Null` on
  error with HTTP 200. Propagate at startup / 500.
- `src/providers/openrouter.rs:188-192` — should-fix: unbounded
  upstream error body read whole and put in the error (Go truncates
  to 512 chars at `src/providers/go.rs:279`); cap it like Go.
- `src/main.rs:293-302` + `src/main.rs:52` — should-fix: invalid
  `OPENCODE_RUST_PORT` silently falls back to 4096, while `/api/info`
  re-reads the raw env string, so reported URL can disagree with
  the bound port. Parse once at startup, fail loudly, share value.
- `src/providers/go.rs:120-130` — note-grade but real:
  `apply_headers` silently drops invalid header names/values (good
  panic avoidance, no log) — a typo'd model header vanishes.

### Blocking work in async / locking shape

- No guard held across `.await` found (keep): patch drops guard at
  `src/main.rs:199` before DB; run loop's locks are statement-scope
  (`src/session.rs:311,341`) released before `stream_chat` awaits.
- `src/session.rs:439` — should-fix: `tools::execute` (sync, likely
  fs/shell) runs inline in async `run_prompt`; same for rusqlite
  calls on the request path (`src/session.rs:67,85-87,94,154-156,235`,
  `src/main.rs:200`) — no `spawn_blocking`, DB/tool latency stalls
  executor threads.
- `src/main.rs:63-67,76-78,108-110`, `src/session.rs:40,488-508` —
  should-fix: sync file reads per request/prompt — hostname per
  `/api/info`, `config::load` per default-model/config request,
  AGENTS.md chain walk per prompt (`system_prompt`, silently
  skipping unreadable files at `src/session.rs:500`). Cache at
  startup / reload explicitly.
- `src/session.rs:23-24` + `src/main.rs:187,228,258` — should-fix:
  `Engine.sessions/cancelled` are `pub` and mutated directly from
  handlers, bypassing `Engine` (patch is memory-only → 404 for
  DB-only sessions, never touches `time.updated`, unlike
  `update_info` at `src/session.rs:172`). Add `Engine` methods.
- `src/main.rs:237-241` — should-fix: prompt runs in an untracked
  `tokio::spawn` (no handle/shutdown; a panic in dev kills the task
  with no `session.execution.failed`, in release aborts process);
  concurrent prompts on one session race `push_message/to_chat`
  with no per-session queue; interrupt inserted at
  `src/main.rs:258` can be erased by the spawn's
  `remove` at `src/session.rs:311` before it starts. Response id
  (`src/main.rs:243`) is also a different `gen_id` than the
  persisted user message (`src/session.rs:326`) — correlation?
- `src/session.rs:169-191` — should-fix: `update_info` loads all
  messages via `load_or_get` just to mutate info, and re-inserts
  the stale snapshot if the session was deleted meanwhile
  (resurrection race at `src/session.rs:178-186`).

### Clone-heavy / allocation hot paths (perf skill: measure first)

- `src/session.rs:99-100,241-243,342` — should-fix: every tool-loop
  step deep-clones the whole message history (`messages()` →
  `to_chat()`) and rebuilds every `ChatMessage` — O(history ×
  steps). Borrow/clone-on-write the stored `Vec<Value>` or keep
  typed history.
- `src/providers/go.rs:73`, `src/providers/openrouter.rs:65` —
  should-fix: `to_value(messages)` deep-clones history into a
  `Value` body, then `.json(&body)` serializes the clone — per
  step. Serialize a borrowing request struct instead.
- `src/providers/mod.rs:78` — should-fix: `delta.cloned()` deep-
  clones every SSE chunk's delta; borrow `ch.get("delta")`.
- `src/main.rs:44-47,82,89,94,99` — should-fix: `located()` takes
  `T` by value, forcing `models.clone()`/`infos.clone()`/per-item
  clones, then `to_value` clones again before responding. Take
  `&T` (the `/api/model` bench endpoint pays this).
- `src/session.rs:67-75,80,107-126,177-189,432` — should-fix:
  repeated deep `Value` clones (create stores + broadcasts copies,
  `load_or_get` returns two clones then clones again into the map,
  `update_info` clones info 3× inline, `assistant.clone()` per
  step); `src/session.rs:365-366` builds a `json!` `Value` per
  text delta (per token).
- `src/providers/mod.rs:163-167` — note: `Registry::model()` returns
  an owned deep-cloned `ModelInfo` per prompt
  (`src/session.rs:321`); return `&ModelInfo`. (`get()` cloning the
  `Arc` at `src/providers/mod.rs:161` is the cheap-handle exception —
  keep.)
- `src/providers/mod.rs:128,134,130` — should-fix:
  `String::from_utf8_lossy` per chunk corrupts multi-byte chars
  split across chunk boundaries, `drain(..cut).collect()` allocates
  per batch, `rfind('\n')` rescans the buffer; buffer is unbounded
  if upstream never sends `\n`. Buffer bytes, split on `\n`, decode
  complete lines only, cap line length.
- `src/session.rs:335,346,410-411` + `src/providers/go.rs:79-92`,
  `src/providers/openrouter.rs:83-96` — note: tool definitions are
  rebuilt and re-serialized into `Value`s on every step; build once
  per prompt/request.

### Correctness details in session/provider flows

- `src/session.rs:272,400-419` — should-fix: assistant history
  reconstruction reads only `/content/0/text`, but stored content
  puts the reasoning part first — on the next step the provider
  receives the reasoning text as the assistant's text (or loses
  text). Reuse `content_text()` like the system/synthetic arms
  (`src/session.rs:297,301`).
- `src/session.rs:388-398` — note: on mid-stream error, partial
  `text_out`/`reasoning_out`/tool calls are discarded; only the
  error message is persisted.
- `src/session.rs:374` + `src/providers/mod.rs:73-83` — note:
  `Done`/finish_reason is emitted *before* the same choice's delta
  and ignored downstream, so length/content-filter look like a
  normal stop.
- `src/session.rs:446-447` — note: every tool execution publishes
  `session.tool.success`; `tools::execute` returns `String` (no
  `Result` in the call signature at `src/session.rs:439`), so a
  failed tool is indistinguishable and mislabelled.
- `src/session.rs:89` — note: descending sort via key negation
  `-(created)` overflow-panics (dev) / wraps (release) on
  `i64::MIN` from stored JSON; use `Reverse` key.
- `src/session.rs:53-56,195-203,249,303` — should-fix: silent
  defaults mask corrupt input — half-specified model falls back to
  default, unknown roles drop silently, missing role becomes
  `"user"`, `switch_agent/model` store any `Value` verbatim.
  Validate at the boundary, keep wire flexibility inside.
- `src/providers/go.rs:61-95` vs `src/providers/openrouter.rs:57-100`
  — should-fix: two `build_body` implementations already drift:
  OpenRouter's internal-key list (`src/providers/openrouter.rs:12`)
  lacks `"headers"` (Go has it, `src/providers/go.rs:22`) so a
  settings `headers` leaks into the request body; key matching is
  case-sensitive only on OpenRouter; HTTP `model.headers` are
  applied (with auth/session spoof protection) by Go
  (`src/providers/go.rs:99-115`) but ignored entirely by OpenRouter
  (`src/providers/openrouter.rs:175-185`, whose fixed headers also
  duplicate `src/providers/mod.rs:23-26`). Factor one
  OpenAI-compatible helper with per-provider hooks.

## Notes (idiom / naming / types)

- `src/session.rs:39,53,314`, `src/main.rs:55,86` — note:
  `pid` means providerID in session code but process id in
  `/api/info`; `default_model()` returns an unnamed
  `(String, String)` tuple whose order every caller must guess —
  return a small `ModelRef { provider_id, model_id }`.
- `src/session.rs:197,364-384`, `src/session.rs:410` — note:
  tool-call accumulator is `(String, String, String)` accessed as
  `e.0/e.1/e.2`; `aval`/`cm`/`s`/`b` abbreviations throughout
  (`src/main.rs:158`). Named struct + spelled-out locals.
- `src/main.rs:151-155` — note: `CreateSession` is defined but
  unused; `create_session` hand-parses `Value` instead
  (`src/main.rs:157-163`). Use it or delete it.
- `src/types.rs:123-134` + `src/main.rs:44-49` — note:
  `Location`/`Located<T>` types exist but `located()` hand-rolls
  the same envelope with `json!` — two shapes to keep in sync.
- `src/main.rs:206` — note: `prompt_text` is `async` with no
  `.await`; `src/main.rs:128-137` builds the whole agent list then
  clones it to find one (`get_agent`) — factor a static slice.
- `src/types.rs:10-20,68-98,51` — note: stringly-typed core:
  `role: String`, `content/tool_calls: Value`, `ModelInfo` carries
  both `id` and `model_id` (registry matches either,
  `src/providers/mod.rs:166` — which is canonical?), loose
  `settings/capabilities/variants`, `Usage(Value)` read back via
  string keys at `src/session.rs:428-429`. Acceptable wire
  flexibility for a binary; tightening `role`/usage is the cheap win.
- `src/types.rs:57-66` — note (keep): hand-rolled
  `Pin<Box<dyn Future…>>` is justified — `Arc<dyn Provider>`
  (`src/providers/mod.rs:9`) needs an object-safe trait; `async fn`
  in trait would not be dyn-compatible.
- `src/types.rs:139-161` — should-fix: `now_ms` uses truncating
  `as i64`; `gen_id` opens `/dev/urandom` per id, ignores
  `read_exact` failure (`src/types.rs:151` — zero buffer →
  predictable ids), and folds entropy into a 64-bit `mix` so 22
  chars carry ≤64 bits correlated entropy. Acceptable if ids are
  opaque; say so, and don't silently zero-fill on read failure.
- `src/providers/openrouter.rs:171`, `src/providers/go.rs:271`,
  `src/providers/openrouter.rs:174` — note: per-request `format!`
  for the URL and a cloned API key for `bearer_auth`; precompute
  the trimmed base URL at construction.
- `src/session.rs:5`, `src/providers/openrouter.rs:1` — note:
  `use crate::types::*` glob imports vs explicit imports in
  `src/providers/go.rs:1` — pick one.
- `src/main.rs:276` — note: SSE `Lagged` receiver silently sends
  `"{}"`; the client cannot tell it missed events and resync.
- Tests — note: provider body/header builders are well tested
  (19 tests); `parse_sse_text` (`src/providers/mod.rs:54`) and the
  whole session loop have no in-scope tests.

## Keep

- `#![forbid(unsafe_code)]`, no `unsafe` in scope.
- No lock guard held across `.await` (verified above).
- Go header spoof protection + invalid-header tolerance
  (`src/providers/go.rs:104-130`) and 512-char error truncation.
- `push_provider_error` path with `{err:#}` chaining
  (`src/session.rs:220-232,351,395`).
- Bench-relevant: `/api/model` + `/api/info` measured at
  0.467 ms / 0.307 ms avg over 50 sequential curls, idle RSS
  13,748 KiB — debug build, see `docs/PERF.md`.

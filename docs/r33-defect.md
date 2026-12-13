# Round 33-4 — defect layer remainder: assessment + bounded middleware fix

Scope owned here: `src/main.rs` middleware region only (defect fallback +
one `unwrap` inside CORS preflight) + this file. Everything else is
assessed, not edited. Line numbers are the working tree at time of
writing (post-fix line numbers for `src/main.rs`).

**Bottom line:** no panic site reachable from untrusted input alone was
found in `main`/`routes_misc` hot paths — every prod `unwrap`/`expect`/
index sampled is invariant-guarded (§1). No handler logs request
bodies/secrets (§2). `record_event` ordering is already
primary-write-first at every HTTP-synchronous site; the remaining
divergence is the event row itself failing log-only, which is
architectural to change (§3). One bounded fix landed: an outermost
defect middleware in `src/main.rs` that (a) rewrites empty 500s to the
generic upstream `UnknownError` shape in all profiles, and (b) catches
handler panics via `catch_unwind` in dev/test builds (inert under
release `panic = "abort"`), logging only `ref` + redacted route.
Upstream `defect-response.test.ts` stays `NOT-RUN` (§4).

## 0. Context vs `docs/r27-defect.md` §5

r27 §5 listed five recipes. Status today:

| r27 §5 item | Status |
|---|---|
| 1. Storage-failure code→message mapping | **Partially landed.** Only SQLITE_FULL is mapped, by message-text match (`types::db_error_message`, `src/types.rs:220-233`): `"database or disk is full"` → `"Storage is full"`. Codes 5/6/8/10/11/26/14 still pass rusqlite text through unchanged. |
| 2. Propagate swallow sites | **Partially landed (FULL only).** HTTP-synchronous sites now propagate SQLITE_FULL before any RAM insert/event: session create (`session.rs:772-779`), checked inbox enqueue (`session.rs:2085-2092`), prompt handler (`main.rs` enqueue checked), synthetic/compaction message push (`push_message_checked`). Non-FULL DB errors and all async-loop writes remain log-only (§3). |
| 3. `err_` ref = 8 lowercase hex | **Landed.** `types::error_ref()` (`src/types.rs:205-218`); auto-ref in `err_body` (`:193-195`) and `routes_misc::err_body` (`routes_misc.rs:27-31`). |
| 4. Global defect layer + redacted route log | **Landed this round, bounded** (§5 below). Panic catching is dev/test-only under `panic = "abort"`. |
| 5. Black-box analogue test | **Partially.** `official_security::defect_500_unknown_error_shape` + `unknown_api_route_404` active; new in-crate middleware tests this round. Upstream file still cannot run (needs in-process `Database.Service` + connection-affine injection, r27 §2). |

## 1. Panic inventory (unwrap/expect/indexing, handler paths)

Method: grep for `.unwrap()/.expect(/panic!/unreachable!` and
indexing/slicing in prod code of `src/main.rs`, `src/routes_misc.rs`,
`src/session.rs` (test modules excluded), then read each site's guard.
Ranked by reachability from untrusted input.

### 1.1 Reachable from untrusted input alone: none found

Every prod `unwrap` in `routes_misc` is guarded by an explicit check
reachable in the same function:

| Site | Guard |
|---|---|
| `routes_misc.rs:1378` `range.unwrap()` | `range.is_some()` tested one line above (`:1377`) |
| `routes_misc.rs:3690` `unreachable!()` in automation action match | `atype` validated against `"prompt"\|"code"\|"shell"` at `:3453-3454`, returns 400 otherwise |
| `routes_misc.rs:9195` `repo.unwrap()` | `repo.is_none()` branch returns above (`:9177-9194`) |
| `routes_misc.rs:9400` `parsed.as_object().unwrap()` | match arm guarantees `Value::Object` or `{}` (`:9395-9399`) |
| `routes_misc.rs:12533`, `:12651` same pattern | same object-guarantee match (`:12530`, `:12647`) |
| `routes_misc.rs:12834` HMAC `expect` | infallible: HMAC accepts any key length (commented, correct for `Sha256`) |
| `routes_misc.rs:13102` `level.unwrap()` | `matches!(level, Some("all"\|"attention"\|"none"))` returns 400 otherwise (`:13099-13101`) |
| `routes_misc.rs:13213-13218` field unwraps | all five fields presence-checked at `:13196-13199`, returns 400 otherwise |
| `routes_misc.rs:13811` `vars.as_object().unwrap()` | filtered `.is_object()` at `:13804-13807`, returns 400 otherwise |

`main.rs` prod unwraps (8): seven are `sessions/cancelled.lock().unwrap()`
(prompt `:959,:981`, inbox list `:863`, import insert `:1236`, fork
`:1329`, view `:1490`, messages dir `:1541`, interrupt `:1567`) — panic
only on poisoned mutex, i.e. after a prior panic, not on input.
The eighth was the CORS preflight `origin.clone().unwrap()`
(formerly `:2258`), guarded by `origin.is_some()` inside
`is_preflight` — fragile style, now removed (§5).

Indexing/slicing sampled in hot paths, all guarded: percent-decoders
bounds-checked before slicing (`main.rs:178-179,267-273,1931-1938,2122-2123`;
`routes_misc` JSONC scanners check `i < b.len()` before `b[i]`);
`&hash[..16]` on fixed 64-char sha256 hex (`main.rs:243`);
`request_pathname` slices only at ASCII-delimiter `find` results
(`main.rs:1890-1902`, ASCII boundaries are char boundaries);
`parse_http_date` length-checks `parts.len()` before indexing
(`routes_misc.rs:317-323`); `parse_byte_range` clamps
`end.min(size-1)` / returns `Unsatisfiable` before any slicing
(`routes_misc.rs:1260-1266`, used at `:5752`); daemon/screen
projections slice only under `len > want` (`routes_misc.rs:6386,7395`).

Limitation: `routes_misc.rs` is ~14.9k prod lines; the indexing long
tail (git/vcs parsers, JSONC editors, cron fields at `:2740-2744`
assuming 5 fields from a validated split, etc.) was grep-sampled at
the sites above, not exhaustively audited line-by-line. No unguarded
site was found in the sample.

### 1.2 Conditional / latent (not input-reachable today)

| Site | Class |
|---|---|
| `session.rs` ~40 `lock().unwrap()` + `main.rs` 7 (above) | Mutex-poison cascade: a first panic (anywhere) poisons the lock; every later `.lock().unwrap()` panics again. In release this is moot (first panic aborts, `Cargo.toml:50`). In dev it turns one panic into a permanent 500-per-request until restart — now caught per-request by §5's layer in dev, but the poison persists. `routes_misc` already does this right: 28 `unwrap_or_else(\|e\| e.into_inner())`, zero `lock().unwrap()`. Fix = sweep in `session.rs`/`main.rs` handlers = outside this round's owned region. |
| `session.rs:693` `.expect(...)` in `create_session` wrapper | Latent: the wrapper can return `Storage` on SQLITE_FULL despite the expect message. Only caller is a unit test (`session.rs:5626`); HTTP uses `create_session_with`. Delete or make fallible before any prod caller adopts it. |
| `session.rs:1272,:1280` bucket `unwrap()`s; `:1451` `accs.get_mut().unwrap()` | Invariant-guarded (bucket/items just constructed at `:1265-1267`; acc inserted at `:1441-1448` before `seen`). Safe unless the surrounding construction changes. |
| `session.rs:2049,:2145,:2199` `unreachable!` in unchecked-enqueue wrappers | Guarded by construction (the `checked` variants' contract). Same latent class as above. |
| Detached `tokio::spawn(run_prompt)` (`main.rs:1066-1072`) | A panic inside the async prompt loop is a detached task panic: no request future to catch, `JoinError` dropped. The §5 layer cannot see it (any profile). In release it aborts the process like any panic. |
| `session_shell` `spawn_blocking` (`main.rs:783-818`) | Already handled: `JoinError` → 500 `UnknownError` with the JoinError's display text (generic, no payload). The one spawned path that does it right. |

### 1.3 Bare empty 500s (the upstream defect shape)

Pre-fix, the empty-500 sites were builder-failure fallbacks:
`main.rs` (`list_models` ~`:328`, `skill_file_route` ~`:540`, CORS
preflight ~`:2281` — all `.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())`)
and `routes_misc::bytes_response` (`:46`, builder `Err` →
`(500, Vec::new())`). All other 500s in tree already carry
`UnknownError` JSON (`db_error_body` in `main`, `err_body(...,
error_ref())` in `routes_misc` e.g. `:2542,:4384,:5972,:9550`).
§5's layer now rewrites exactly the empty class at the boundary.

## 2. Redacted logging audit

Grep of all `tracing::`/`eprintln!` in prod `main`/`routes_misc`/`session`:

- **`routes_misc.rs`: zero logging calls.** No leak surface.
- **`main.rs`:** two blob-store error lines log only
  `{hash} (mime {mime}) session {info_id} message {mid}: {e}`
  (`:1111,:1183`); startup `info` logs host/port/db path; CLI
  `eprintln!`s at argument-parse failures carry no values. No body,
  header, or query logging anywhere.
- **`session.rs`:** 26 `tracing::error!/warn!` sites, all of the form
  `failed to persist <thing> {ids/hash/mime/ty/delivery}: {e}`
  (rusqlite error text). The decode-failure logger
  (`session.rs:150-157`) logs only `ref` + `sessionID` + `messageID`
  — explicitly no payload, matching upstream `handlers/session-error.ts`.
- Prompt path: the HTTP prompt handler logs nothing on error; async
  `run_prompt` failures go to a bus event (main.rs spawn site), and
  provider errors become the assistant message's content
  (`push_provider_error`, `session.rs:2550-2564`) — session data for
  the owner, not a log line.

Residual notes (not leaks of secrets, not fixed here):

1. `{e}` rusqlite strings can contain table names / file paths from
   the DB layer. No payload or credential fields were found in any
   logged error construction.
2. `mime` in blob error lines is requester-supplied text logged
   verbatim (also the `session_externalize` sites). A mime containing
   newlines/control chars could forge log lines; it cannot leak a
   secret. Redacting to a charset/length cap is a `session.rs` change,
   outside owned region.
3. Some 400 responses echo the offending request value to the
   requester (`invalid limit: {v:?}`, `main.rs:1512`; unknown-field
   names). That is response-to-caller, not logging; upstream does the
   same class of echo. Left alone.
4. Before this round there was **no request-route logging at all**, so
   upstream leg 3 (redacted route annotation) had no counterpart to
   leak through — and none to satisfy. §5 adds the annotation in
   redacted form only, on defect paths.

## 3. `record_event` ordering

`record_event` (`session.rs:2566-2579`) is itself the DB write
(`insert_event`), deliberately log-and-continue: its doc comment
records the r28-2 disposition — every caller has already emitted the
bus event in-RAM and several have already committed their primary
write, so propagating an event-row failure would 500 a request whose
mutation succeeded. The question is whether the *primary* write
precedes the bus publish at each site. It does at every
HTTP-synchronous site:

| Group | Sites | Primary write before bus+`record_event`? |
|---|---|---|
| Create | `session.rs:772-789` | Yes — `upsert_session`; FULL returns `Err` before RAM insert/event. Non-FULL errors log-only (then RAM+bus+record proceed). |
| Fork | `:1168-1180` | Yes — `upsert_session`/`insert_message` with `?`. |
| Update info | `:1798-1815` | Yes — `upsert_session` with `?` before RAM swap. |
| Synthetic / compaction msg | `:1992-1994`, `:1770-1772` | Yes — `push_message_checked` (`?`/mapped) before bus. |
| Inbox enqueue (checked, HTTP prompt) | `:2085-2102` | Yes — DB insert first; FULL ⇒ `Err`, no RAM item, no event. |
| Inbox enqueue (unchecked) | `:2094-2102` | No — RAM push first, DB insert log-only, then bus+record. Prod callers: compaction barrier (`:1781`), synthetic follow-up (`main.rs` enqueue). Internal-only divergence. |
| Inbox cancel / patch (checked) | `:2172-2185`, `:2225-2235` | RAM mutated first, DB second; on FULL the checked variant returns `Err` **after** RAM mutation but **before** bus+record — event ordering correct, RAM/DB divergence is the pre-existing FULL behavior, not an event-ordering issue. |
| Revert stage/clear/commit | `:4403-4406`, `:4418-4422`, `:4457-4464` | Yes — `set_revert_state`/`truncate_messages_after` with `?` before bus. |
| Async prompt loop | `inbox.delivered` `:2904-2907`; `execution.failed` `:2560-2562,:3110-3112`; tool success/failure `:3411-3434` | No HTTP response exists to fail. `push_message` is unchecked log-only; bus+record follow. On FULL the RAM copy survives annotated (documented at `:2581ff`). |
| Stream deltas | `:2993-3005` | Bus+record per delta during streaming; the assistant message itself is persisted once at completion (`:3411`). By design (upstream streams likewise); the event rows are the only per-delta persistence and are log-only. |
| `permission.asked` | `:3237-3239` | Register-waiter before publish (commented race guard); no primary DB write exists for this event. |

**Can ordering be swapped safely?** Swapping the adjacent
`bus.session_event(...)` / `record_event(...)` pair is syntactically
trivial at all 20 sites, but semantically empty: it would only reorder
SSE delivery vs the event-row insert, not vs the primary write (which
already precedes both). Making the event row *fail the request* on
error — the actual upstream-parity change — means `record_event`
returns `Result` and propagates through create/update/enqueue/revert
plus the async loop: 19 call sites in `session.rs` (outside owned
region), a product decision (500-after-commit vs silent event loss),
and the r27 §5.2 / r28-2 disposition deliberately chose log-only.
Assessed, not done.

## 4. What "defect layer" can mean under `panic = "abort"`

Upstream's middleware converts Effect defects (typed failures) into
500s — Rust's analogue is mostly already done: handlers return mapped
errors systematically (`SessionError`/`ImportError` → `db_error_body`,
`invalid_request`, `not_found` shapes). The unhandled remainder is
panics, and release `panic = "abort"` (`Cargo.toml:50`) makes
`catch_unwind` — and any `CatchPanicLayer` — inert in the shipped
binary: the process dies on first panic regardless. Options:

1. **Panic elimination** (guarded unwraps): §1 finds no
   input-reachable sites to eliminate; the poison-lock class (§1.2)
   is the real remaining surface, in files outside this round's scope.
2. **`panic = "unwind"` flip**: one line in `Cargo.toml` (not owned),
   but it changes release size/perf characteristics the profile was
   chosen for (fat LTO, `codegen-units=1`, strip — see
   `docs/r10-release.md`), and would silently change crash semantics
   everywhere. Architectural decision, not a bounded fix.
3. **Boundary conversion of the non-panic remainder**: empty 500s →
   generic `UnknownError` (works in release), plus `catch_unwind` for
   dev/test parity and defense-in-depth. **This is what landed.**

## 5. Fix landed (`src/main.rs`, middleware region only)

Outermost layer `defect_response_middleware`, registered after
`cors_and_site_middleware` (`main.rs` router build, one line) so it
wraps auth/CORS and every handler:

- **Caught panics** → 500 exactly
  `{_tag:"UnknownError", message:"Server failed to handle the request. Check server logs for details.", ref:"err_<8hex>"}`,
  logged as `request failed` with `ref` + redacted route. Panic
  payload is dropped unlogged (may embed request data). Effective in
  dev/test (unwind); inert in release (§4) — stated in code comments.
- **Empty 500s** (`content-length: 0`, or no advertised length —
  axum stamps none at middleware stage) are buffered (≤1 MiB) and
  rewritten to the same defect shape when empty; non-empty bodies
  (mapped `db_error_body` 500s) are reconstructed byte-identical.
  500s advertising a non-zero length and all non-500s (streams,
  upgrades) pass through unconsumed. Works in release.
- **Redacted route**: `ticket, auth_token, authorization, token,
  access_token, refresh_token, password, passwd, secret, api_key,
  signature` query values → `REDACTED` (case-insensitive key match),
  other pairs verbatim, 512-char cap on a char boundary. Concrete
  path (session ids) kept — ids are already log annotations tree-wide;
  the upstream leak class is credential query values.
- CORS preflight `origin.clone().unwrap()` → let-chain guard
  (`is_preflight && let Some(o) = ...`); behavior identical on the
  reachable path.

Tests (new `defect_middleware_tests` in `src/main.rs`, adjacent to the
middleware): redaction table (incl. case-insensitive `TOKEN`, bare
flags, no-query), caught-panic → generic body + ref shape + secret
payload absent from body/ref, empty-500 rewrite for both bare forms,
mapped-500 preservation, non-500 untouched. Results (cargo via
`flock /tmp/opencode/cargo-bench.lock`, `CARGO_BUILD_JOBS=2 nice`):

- `cargo test --bin opencode-rust defect_middleware_tests` — 3 passed.
- `cargo test --bin opencode-rust -- cross_site` — 2 passed
  (middleware-adjacent existing tests unaffected).
- `cargo test --test official_security -- defect unknown_api` — 2 passed
  (`defect_500_unknown_error_shape`, `unknown_api_route_404`).
- `rustfmt --edition 2024 --check src/main.rs` — clean.

First run of the new test failed one case (bare `(500, Vec::new())`
carries no content-length/content-type at middleware stage, so the
initial narrower trigger missed it); trigger widened to unknown-length
as described above, then green. Recorded here because it is exactly
the kind of assumption the boundary layer exists to remove.

## 6. Remaining architectural items (not done, with owners)

| Item | Where | Why not here |
|---|---|---|
| `panic = "unwind"` release flip (makes panic-catching real in prod) | `Cargo.toml:50` | Profile/size decision + crash-semantics change; needs its own measured round. |
| Mutex-poison tolerance sweep (`lock().unwrap()` → `into_inner()`) | `session.rs` (~40 sites), `main.rs` handlers (7) | Outside owned region; mechanical but sweeping. `routes_misc` is the pattern to copy. |
| `create_session` expect wrapper (`session.rs:693`) | `session.rs` | Latent only; delete/fallible-ize with its (future) prod caller. |
| Event-row failure propagation (upstream parity for `record_event`) | `session.rs` 19 call sites | Product decision r28-2 already took the other way; §3. |
| Storage codes beyond FULL → upstream messages (8/5/6/10/11/26/14) | `types::db_error_message` + callers | Needs rusqlite primary-code plumbing (`sqlite_error_code`), not text matching; `types.rs`/`storage.rs` outside owned region. |
| Async-loop detached-panic hardening (`run_prompt` spawn) | `main.rs:1066`, `session.rs` prompt loop | Panics there have no request to convert; needs loop-level `catch_unwind`/supervision design. |
| `mime` log-line hygiene (charset/length cap) | `session.rs`, `main.rs:1111,1183` | §2 note 2; `session.rs` outside owned region. |
| Upstream `defect-response.test.ts` file itself | stays `NOT-RUN` | r27 §2: in-process `Database.Service` + connection-affine injection cannot reach Rust's connection; §5 items 1–4 landing would still not make the file runnable. Analogue coverage is the honest evidence. |

# Round 4 subagent 5/12 — message failure diagnosis + `Engine::move_session`

Scope owned: `src/session.rs` only (+ this doc). Shim (both run first,
pre-change binary `target/debug/opencode-rust`, built 20:42 from current
sources): port **14605**, DB `/tmp/opencode/r4-5.db`, `nice -n 10`, from
`/tmp/opencode/upstream/packages/server`:

```bash
RUST_TEST_URL=http://127.0.0.1:14605 nice -n 10 bun run ../core/script/test.ts test/message.test.ts
RUST_TEST_URL=http://127.0.0.1:14605 nice -n 10 bun run ../core/script/test.ts test/session-move-interactions.test.ts
```

Logs: `/tmp/opencode/r4-5-message-baseline.log`,
`/tmp/opencode/r4-5-move-baseline.log`,
`/tmp/opencode/r4-5-msg-test2-only.log`,
`/tmp/opencode/r4-5-msg-test1-after-test2.log`; probe
`/tmp/opencode/r4-5-probe.py`. Server killed after runs (port free).

## Shim baselines (pre-change)

- `message.test.ts` — **1 pass / 1 fail**. Passing: "filters message types
  before paginating in either direction…" (all pagination assertions).
  Failing: "rejects unknown message type filters…" — dies in `setup`
  (`message.test.ts:51`) with `409 ConflictError: Session messages already
  exist: ses_…` from the import call, before any list request.
- `session-move-interactions.test.ts` — **0 pass / 1 fail**, `TimeoutError`
  after 5s at `waitForAskPermission` (:21), same shim config blocker as
  r3-move-notes (fixture `config.content` shell-ask rule discarded by the
  shim; classification B). Direct probe confirms the route gap:
  `POST /api/session/ses_nope/move {"directory":"/tmp"}` → **405**.

## (a) Message remaining failure: NOT `list_messages_page_ordered` semantics

The brief assumed the remaining failure was pagination semantics. It is
not — verified three ways against the current binary (which includes the
r3 `session.rs` implementation):

1. **Isolated runs on a fresh DB**: test 2 alone → **1 pass** (8 expects).
   Test 1 alone *after* test 2 → fails in setup with the same import
   `ConflictError`. Whichever test runs second in the shared shim DB
   fails; each passes alone.
2. **Root cause is upstream-correct import behavior under shim sharing.**
   Both tests import the identical `msg_*` fixture ids; upstream gives
   each `setup` a fresh `:memory:` DB, the shim shares one server DB.
   Rust `storage.rs` rejects message ids owned by another session —
   exactly upstream `SessionTransfer.MessageConflictError`
   (`packages/core/src/session/transfer.ts:86-94`), which upstream's own
   `session-import.test.ts:115` ("rejects an exported session imported
   under a new ID whose messages already exist") expects. Loosening this
   in `session.rs` (it isn't even `session.rs` code) would break that.
   Classification **B (shim isolation)**; the fix belongs to the harness
   (fresh DB/server per test), not the engine.
3. **Live HTTP probes of uncovered edges all match upstream**
   (`store.ts:117-150` `messageRows`): cursor anchored at a
   type-filtered-out message (synthetic seq 3 → asc `user` = `[msg_x,
   msg_a]`, desc = `[msg_b, msg_z]`), `previous` at the first row →
   empty + null cursors (both orders), limit=1 desc walk, unknown anchor
   → empty, `type ∈ {unknown,tool,User,""}` → 400 `InvalidRequestError`,
   cursor+order → 400 `InvalidCursorError`. No algorithm change made;
   two unit tests added pinning the filtered-anchor and boundary-
   `previous` cases (previously uncovered, values live-probed).

Expected after any engine change: still 1/2 full-file (second setup
conflicts) until shim isolation is fixed; both tests pass individually.

## (b) `Engine::move_session` (done, `src/session.rs`)

```rust
pub fn move_session(&self, id: &str, directory: String) -> Result<Value, SessionError>
# enum SessionError { NotFound(String), DirMissing(String), NotDir(String) }
```

Semantics (upstream `SessionMove.move` + handler `session.move`,
`packages/server/src/handlers/session.ts:300-322`):

- **Order**: session lookup first (`NotFound`), then destination
  resolution/stat (`DirMissing` on any stat error, `NotDir` on
  non-directory) — `Display` renders `Directory does not exist: {abs}` /
  `Not a directory: {abs}`, the exact handler messages.
- **Resolution** (`resolve_move_destination`, private): trim, leading
  `~`/`~/` → `$HOME` (only those forms, `~other` stays relative),
  relative → joined onto the session's `location.directory` (fallback:
  legacy `directory`, then engine directory), lexically normalized to
  absolute (`.`/`..` collapsed, root-clamped; no symlink resolution) —
  Node `path.resolve` / `FileAccess.resolvePath` parity.
- **Apply**: `location = {"directory": dest}` and `directory = dest`,
  persisted via existing `update_info` (DB upsert + memory +
  `session.updated` event/recording). New private `ensure_loaded` first
  seeds memory from `find_info` so DB-only (incl. archived, which
  `load_or_get`'s `list_sessions` hides) sessions persist correctly.
- **Children**: after self is moved, `list_filtered(ChildrenOf(id))`
  filtered to `location.directory == old_dir` recurse with the same
  resolved destination; failures `tracing::warn!`-logged and skipped
  (upstream `logWarning("session move did not reach child")`). A
  `visited` set guards parent cycles in corrupt data.
- **Returns** the moved session `info` (wire-shaped as stored).

Deliberate deviations (documented, Rust has no equivalents):
`projectID`/`subpath` preserved unchanged (no per-dir project resolver);
no `DestinationUnavailableError` (no location-service init to fail);
immediate apply only (no inbox/active-execution handoff, no delivery
semantics); `session.updated` event instead of upstream `SessionEvent.Moved`.

Unit tests added (not run — no-cargo rule; `rustfmt --edition 2024
--check src/session.rs` clean): `move_destination_resolution_matches_upstream`
(`~`, `~/`, relative, `./a/../b`, `/abs/../x`, `""`, `~other`),
`move_session_updates_location_and_persists` (memory + DB row),
`move_session_rejects_missing_and_file_destinations` (exact
`DirMissing`/`NotDir` payloads, location unchanged),
`move_session_missing_session_wins_over_bad_destination`,
`move_session_recurses_same_dir_children_only` (child + grandchild move,
other-dir child stays). Plus the two message tests from (a).

## Wiring spec for the main.rs owner (route still absent — 405 confirmed)

Route next to `session_shell`, plus registration
`.route("/api/session/{sessionID}/move", post(session_move))`:

```rust
async fn session_move(State(s): State<AppState>, Path(id): Path<String>,
                      Json(body): Json<Value>) -> impl IntoResponse {
    // Upstream decodes the payload schema before the handler: a missing,
    // non-string or empty `directory` is 400 even for a missing session.
    let Some(directory) = body.get("directory").and_then(|v| v.as_str())
        .filter(|d| !d.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request("directory is required"))).into_response();
    };
    // `delivery` in the payload: accept, ignore (engine applies immediately).
    match s.engine.move_session(&id, directory.to_string()) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(), // 204
        Err(session::SessionError::NotFound(_)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"_tag": "SessionNotFoundError", "sessionID": id}))).into_response(),
        Err(e @ (session::SessionError::DirMissing(_) | session::SessionError::NotDir(_))) => (
            StatusCode::BAD_REQUEST,
            Json(crate::types::invalid_request(&e.to_string()))).into_response(),
    }
}
```

- Payload is top-level `{directory, delivery?}` only (upstream
  `groups/session.ts`); do not add a nested `location` form.
- **Compile break to fix in the same commit**: the new `SessionError`
  variants make the single-arm matches in main.rs `create_session`
  (:239) and `patch_session` (:284) non-exhaustive — add
  `Err(session::SessionError::DirMissing(_) | session::SessionError::NotDir(_)) => 500 …`
  (unreachable there) or a wildcard arm to each.
- Interactions (upstream test's real assertion; Rust stores are global):
  on success call `routes_misc::purge_session_interactions(&id)` as
  `delete_session` does, so source global form/permission lists drain.
  Caveat from r3: move-back won't resurrect them (per-location keying is
  the larger alternative). The shim test remains blocked upstream of
  this route at `waitForAskPermission` (config shim gap, B).
- Mirror test `tests/official_session2.rs::session_move_active` pins:
  missing dest → 400 `InvalidRequestError`, missing field → 400, missing
  session + valid dest → 404 `SessionNotFoundError`, success → 204 then
  `location.directory == dest` for session **and** same-dir child. The
  spec above satisfies all four.

## Verification status

- Shim baselines run first (above); neither file re-run post-change
  (route wiring is main-owned; engine code cannot be exercised until
  main builds — no-cargo rule here).
- `rustfmt --edition 2024 --check src/session.rs` → exit 0.
- New unit tests **not executed** — main should run
  `cargo test session::` (message + move tests) and, after wiring,
  `cargo test --test official_session2 session_move_active` plus the two
  shim files (expect: message still 1/2 full-file for the isolation
  reason in (a), move still 0/1 at `waitForAskPermission`).

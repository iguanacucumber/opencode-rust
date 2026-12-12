# Round 3 subagent 5/12 — session-move + shell-machine-cwd (tools.rs slice)

Scope owned: `src/tools.rs` only (shell cwd semantics). No edits to
`src/session.rs` / `src/main.rs` / `src/routes_misc.rs` — wiring spec for
the owning agents is at the bottom. Shim: existing `target/debug/opencode-rust`
(no cargo run per brief), port **14505**, own DB `/tmp/opencode/r3-5.db`,
`nice -n 10`, upstream `/tmp/opencode/upstream` tree with the round-2
3-file shim patches already applied.

Run (from `packages/server`, upstream's own runner):

```bash
RUST_TEST_URL=http://127.0.0.1:14505 nice -n 10 bun run ../core/script/test.ts test/session-move-interactions.test.ts
RUST_TEST_URL=http://127.0.0.1:14505 nice -n 10 bun run ../core/script/test.ts test/shell-machine-cwd.test.ts
```

Logs: `/tmp/opencode/r3-5-move.log`, `/tmp/opencode/r3-5-shellcwd.log`.

## Shim results (pre-change binary, both run first)

- `session-move-interactions.test.ts` — **0 pass / 1 fail**. `TimeoutError`
  after 5s at ~5009 ms total. Failure phase: the first
  `waitForAskPermission` (test :21, polls `GET /api/agent` for
  `build` + `{action:"shell", resource:"*", effect:"ask"}`). Rust replies
  `permissions:[{"*","allow","*"}]` for build — the shim discards the
  fixture `config.content` permissions, so the predicate can never hold
  (classification **B shim-isolation**; same blocker would hit the second
  wait at :61). The test never reaches the move call via shim. Direct
  probe of the route itself: `POST /api/session/ses_nope/move
  {"directory":"/tmp"}` → **405** (route absent — classification **A**).
- `shell-machine-cwd.test.ts` — **0 pass / 2 fail** (classification **A**,
  route-owned by `routes_misc.rs`, not `tools.rs`):
  1. "runs a command in a plain local cwd" (:40): create 200, poll leaves
     `running` (stub `shell_get` always reports `exited`), then
     `GET /api/shell/{id}/output` returns `{"output":"","cursor":0,...}`
     — never spawns, so `"hi"` absent (:52).
  2. "resolves a cwd on an unknown machine…" (:56): `cwd:"nope:/tmp"` →
     **200** `running` stub; expected **503**
     `{_tag:"ServiceUnavailableError", service:"shell"}`,
     message not containing `"failed to spawn"`.

## Brief-vs-upstream discrepancies (verified in upstream source)

- Move payload is **top-level `{directory, delivery?}`**, not `{location}`:
  `packages/protocol/src/groups/session.ts:369-373`
  (`...Location.PublicRef.fields` = `{directory}` only,
  `packages/schema/src/location.ts:14-16`) and test :44
  `body: { directory: destination.path }`. Handler:
  `packages/server/src/handlers/session.ts:300-322`.
- Session-shell payload is **`{id?, command}` only** — no cwd/workdir keys
  (`groups/session.ts:493-500`); it runs in the session's current cwd
  (`packages/core/src/session/shell.ts:11-26`, `SessionCwd.current` else
  `session.location.directory`, `timeout: 0`, background). Start failures
  → `Session.ShellStartError` → handler maps to **503**
  `ServiceUnavailableError{service:"shell"}` (`handlers/session.ts:446-460`),
  after recording a synthetic `User shell command failed to start:\n{command}\n\n{message}`
  (`packages/core/src/session/session.ts:210-257`); success returns
  `204` only after the command finishes (`Fiber.join`).
- Global shell create (`handlers/shell.ts:20-35`): `cwd || location.directory`,
  `access.resolve({path:cwd, kind:"directory"})`, any resolve error →
  503 `ServiceUnavailableError{service:"shell"}` (hence unknown-machine
  cwd → 503 before any spawn; message comes from the resolver, never
  "failed to spawn").
- Shell-tool workdir errors (the strings `tools.rs` already had from
  round 2): `packages/core/src/tool/plugin/shell.ts:358-374` —
  `Working directory does not exist: {absolute}` /
  `... does not exist on {machine}: {absolute}` /
  `Working directory is not a directory: {absolute}`.

## tools.rs changes (this subagent, complete)

New pub helpers next to the arg helpers, and the `bash|shell` branch
refactored onto them (behavior unchanged, existing tests pin it):

- `pub fn validate_workdir(cwd: &Path, workdir: &str) -> Result<PathBuf, String>`
  — resolves via existing `resolve()` (relative joins `cwd`, `.` stripped),
  exact upstream strings `Working directory does not exist: {resolved}` /
  `Working directory is not a directory: {resolved}`. Empty `workdir`
  validates `cwd` itself (preserves old no-workdir branch, which also
  checked `cwd`). Machine-prefixed strings (`nope:/tmp`) are deliberately
  **not** interpreted: they resolve under `cwd` and report does-not-exist
  — HTTP handlers must detect a machine prefix first and answer 503
  (see spec).
- `pub fn shell_command_string(args: &Value) -> Option<String>` — `Some`
  only for a non-empty string `command` key (same rule as the tool).
- `pub fn shell_workdir_string(args: &Value) -> Option<String>` (bonus,
  same extraction family) — `workdir` wins, `cwd` alias, empty/non-string
  loses, so handlers get both fields from one payload shape.
- `bash|shell` branch now: `shell_command_string` →
  `shell_workdir_string` → `validate_workdir(cwd, workdir|"")` → `run_bash`.
- Unit tests added: `validate_workdir_resolves_and_reports_upstream_messages`
  (relative/absolute/`./`/empty Ok paths, exact missing/file/missing-cwd
  strings, machine-prefix local resolution),
  `shell_command_and_workdir_strings_extract_for_handlers` (extraction
  precedence/fallbacks + handler-shaped extract→validate flow).
  **Not executed: no-cargo rule.** `rustfmt --edition 2024 --check
  src/tools.rs` exits 0 (parse + format clean).

## Wiring spec for main/session/routes_misc owners (do not edit here)

### 1. `POST /api/session/{sessionID}/move` (main.rs route + session.rs engine)

Route (main.rs, next to `session_shell`):

```rust
.route("/api/session/{sessionID}/move", post(session_move))
async fn session_move(State(s), Path(id), Json(body)) -> impl IntoResponse {
    // 404 first, existing pattern:
    //   {"_tag":"SessionNotFoundError","sessionID":id}
    // directory = body["directory"].as_str() (canonical; optionally tolerate
    //   body["location"]["directory"] for the brief's paraphrase — upstream
    //   schema is top-level only, strict clients send top-level)
    // missing/empty/non-string -> 400 types::invalid_request(...)
    // delivery = body["delivery"] — accept, ignore (apply immediately)
}
```

Engine (`Engine::move_session`, modeled on private `update_info` at
`session.rs:337`, which persists + emits `session.updated`):

- Resolve destination against the **session's** `location.directory`
  (upstream `SessionMove.resolveDestination`, `core/src/session/move.ts:77-105`):
  trim, expand leading `~`/`~/` to `$HOME`, relative joins session dir.
- Stat dest: missing → 400 `InvalidRequestError`
  `Directory does not exist: {abs}`; file → 400
  `Not a directory: {abs}`; (upstream also has `Directory is unavailable:
  {abs}` 400 for location-init failure — map any Rust-side init failure
  there). **Do not reuse `validate_workdir`'s message here** — move
  strings differ (`Working directory …` is the tool's). Session missing
  → 404 above; validation order upstream: session get → dest resolve.
- On success set `info["location"] = {"directory": dest}` **and**
  `info["directory"] = dest` (Rust keeps both fields; `create_session_with`
  at `session.rs:118-162`), preserve `projectID` (no per-dir project
  resolver in Rust — known deviation vs upstream `projectID`+`subpath`),
  return 204. Test polls `GET /api/session/{id}` until
  `data.location.directory == destination` (accepts async apply, 5s).
- Children: upstream recursively moves children in the same workspace
  (`move.ts:169-186`, failures logged+skipped). Rust: children via
  `list_filtered(ParentFilter::ChildrenOf(&id), None)` whose
  `location.directory == old_dir`, recurse, skip/log errors.
- Interactions (the test's actual assertion): upstream leaves forms/
  permissions in per-Location in-memory stores, so destination-scoped
  session routes can't list/answer them and source global lists drain
  (`untilEmpty` on source `/api/form`, `/api/permission/request`).
  Rust stores are global statics; minimal parity: after a successful
  move call existing `routes_misc::purge_session_interactions(&id)`
  (already used by delete at main.rs:251). Caveat: moving back would not
  resurrect them (upstream would) — per-location keying is the larger
  alternative, routes_misc owner's call. Also needed for the test tail:
  `POST /api/session/{id}/form/{formID}/reply` → 204 + drop the form row
  (no such route today; only DELETE exists), permission reply → 204
  (exists).
- Shim blocker independent of this route: `waitForAskPermission` needs
  the fixture config's `shell * ask` rule in `GET /api/agent` — with the
  shim discarding `serveRoutes`/`ServerFetch.make` options this test
  cannot pass via shim until the harness forwards config or the agent
  fixture grows that rule (config/agent owner, **not** move).

### 2. `POST /api/session/{id}/shell` (main.rs `session_shell`, currently 204 no-op ignoring `_body`)

```rust
if engine.get(&id).is_none() { 404 SessionNotFoundError } // existing
let Some(command) = tools::shell_command_string(&body) else {
    400 types::invalid_request("command is required") // upstream: required String
};
let sess_dir = info.location.directory | info.directory | engine.directory;
// upstream payload has no cwd; if a Rust caller sends workdir/cwd, honor it:
let workdir = tools::shell_workdir_string(&body);
let cwd = match workdir {
    Some(w) => tools::validate_workdir(Path::new(&sess_dir), &w),
    None => tools::validate_workdir(Path::new(&sess_dir), &sess_dir),
};
// machine-prefix check BEFORE validate (see §3): -> 503 shell
// Err(e) -> 503 types::err_body("ServiceUnavailableError", &e,
//             vec![("service", json!("shell"))])
//   + optionally engine.add_synthetic(id, format!("User shell command
//     failed to start:\n{command}\n\n{e}")) mirroring upstream
```

Success path: run to completion before responding (upstream `Fiber.join`),
e.g. `tools::execute("bash", &json!({"command": command}), &cwd)` (sync;
`run_bash` is private), persist a synthetic shell-result message via
existing `engine.add_synthetic`, then `204 NoContent`. Note
`execute`'s output ends with `(exit N)` — synthetic text shape is the
session agent's existing convention to check against
`session-shell.test.ts` expectations.

### 3. `POST /api/shell` (+ get/output) (routes_misc.rs `shell_create` stub)

- `command = tools::shell_command_string(&parsed)`; absent → 400.
- `cwd_raw = tools::shell_workdir_string(&parsed)` (payload key is `cwd`;
  helper also accepts `workdir`) defaulting to server directory.
- **Machine prefix first**: if `cwd_raw` matches upstream machine form
  (`<id>:<path>`, e.g. `nope:/tmp`) and the machine is unknown → **503**
  `types::err_body("ServiceUnavailableError", <resolve msg without
  "failed to spawn">, vec![("service", json!("shell"))])`. Do not feed it
  to `validate_workdir` (that yields a local does-not-exist under cwd).
  Use `types::err_body`, not routes_misc's local `err_body` (that adds
  `name`/`data` keys the `ServiceUnavailableErrorEncoded` schema forbids).
- Else `cwd = tools::validate_workdir(server_dir_path, &cwd_raw)`; Err →
  same 503 mapping (upstream maps resolve errors, incl. missing dir,
  to 503 here — different from the tool, which returns the string as
  tool output).
- Spawn for real in a thread (`bash -c command` in validated cwd,
  capture output), store record keyed by the `sh_` id that
  `shell_shape` already mints; `shell_get` reports live status,
  `shell_output` returns captured text (`cursor`/`size`/`truncated`
  fields already shaped). This fixes shell-machine-cwd test 1 in the
  stub at `routes_misc.rs:786-807` (currently never spawns, `output:""`).

## Verification status

- Shim: move 0/1, shell-cwd 0/2 (above; binary pre-change, no cargo).
- `tools.rs`: rustfmt clean; unit tests written but **not run** (no-cargo
  rule) — main agent should run `cargo test tools::` when cargo is back.
- Expected shim delta after §2/§3 + move route land (still pre-config-fix):
  shell-cwd 2/2 reachable; move still blocked at `waitForAskPermission`
  until the agent-config shim gap is closed.

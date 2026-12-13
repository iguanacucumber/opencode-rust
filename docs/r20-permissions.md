# R20-3 — Managed-policy permission enforcement parity (audit + fix)

Scope owned this round: `src/session.rs` (prompt-loop tool-execution region),
`src/tools.rs`, this doc, and `tests/official_permissions.rs`. Upstream read:
`packages/core/src/managed-policy.ts`, `permission.ts`, `permission/policy.ts`,
`permission/saved.ts`, `shell/permissions.ts`, `session/model-request.ts`, and
the tool plugins under `tool/plugin/`.

## Upstream semantics (managed policy)

Configuration `policies` (and legacy `experimental.policies`) are statements
with `{action, resource, effect: allow|deny}`. `ManagedPolicy.match` /
`policy_match_effect` in Rust: earliest-loaded document with any match wins,
last matching rule inside that document wins (`routes_misc::policy_match_effect`,
pre-existing).

For a tool permission request `{action, resources, save?, metadata?}`:

1. **`tool.use` deny outranks everything.** If any resource matches a
   `tool.use` deny for `"{action}:{resource}"`, the request is decided
   `deny` with the statement message ("Blocked by configuration policy" /
   org variant). The tool settles as a model-facing error
   (`Permission.BlockedError` -> `permission.rejected`) and never executes.
2. **`experimental.tool.auto` deny -> ask.** If no `tool.use` deny but any
   resource matches an `experimental.tool.auto` deny, the effective effect
   is forced to `ask` (returned as `{effect: "ask"}` from `toolPolicy`).
   `Permission.assert` then publishes a `permission.asked` request and
   blocks awaiting a reply (`once`/`always` -> proceed, `reject` -> declined,
   with a feedback `CorrectedError` variant). In unattended contexts
   (no one present; `Unattended` rules absent) an ask-from-auto-deny becomes
   a deny: `Permission {action} needs approval, and nobody is present to
   give it`.
3. **`experimental.permission.save` deny -> no saved approvals.**
   `saveDenied` checks resources **and** save candidates. When denied:
   (a) saved approvals (`PermissionSaved`, per project/action/resource) are
   excluded from the fallback policy that settles asks, and (b) the request
   carries no `save`, so an "always" reply persists nothing.
4. **Opaque shell.** `ShellPermissions.requests` runs the portable shell
   scanner. Unanalyzable (opaque) commands: if the agent/session policy has
   any `shell` deny -> `UnverifiableError` (blocked); otherwise they ask for
   `external_directory:*` + `shell:{command}` with `metadata.reason` and no
   save. `toolPolicy` additionally forces ask for opaque shell when the
   last broad (`*` / `shell:*`) `tool.use`/`experimental.tool.auto` statement
   is a deny.

Pre-existing Rust enforcement (unchanged): `policy_match_effect` already
decided `mcp.use` / `integration.connect` / `provider.use` /
`integration.use` / `experimental.server.pair` at their HTTP surfaces.
The prompt loop previously executed every local tool unconditionally.

## What was implemented

`src/tools.rs`:

- `tool_permission_request(name, args, cwd)` derives the upstream-style
  request per Rust tool. Action mapping: `bash|shell -> shell`,
  `write|edit -> edit`, `list -> read` (directory read), all others assert
  under their own name (`grep`, `glob`, `read`, `webfetch`, `websearch`),
  unknown tools keep their name. Resources/save mirror the upstream leaves:
  file tools -> target resource (edit save = resource; read/list save `*`),
  grep/glob -> pattern (save `*`), websearch -> query (save `*`), webfetch
  -> URL without fragment (save = `Permission.site(url)` port: origin and
  `origin/*`, or the URL itself, or nothing for wildcard URLs), shell ->
  whole command string as both resource and save candidate (no scanner in
  Rust; see Deferred). Missing/empty resource arguments derive no resources.
- `decide_tool_policy_with(request, matcher)` mirrors
  `toolPolicy` + `saveDenied` exactly in order: `tool.use` deny (message
  `Blocked by configuration policy: tool.use denies {action}:{resource}`),
  else `experimental.tool.auto` deny -> `Ask`, else `Allow`; `save_denied`
  is computed over resources + save candidates for `experimental.permission.save`
  and carried on every variant.
- `decide_tool_policy(directory, request)` wires the matcher to
  `routes_misc::policy_match_effect(directory, action, resource)`.

`src/session.rs` prompt loop (only calls that would otherwise execute;
length/filter/parse/abort settlements keep precedence):

- **Deny** -> tool part `state.error = {type: "permission.rejected",
  message}`; `tools::execute` is never called. Selective per resource:
  sibling calls in the same step are unaffected.
- **Ask** (`experimental.tool.auto` deny) -> publishes a
  `permission.asked` event (`types::permission_request_wire`, source
  `{type:"tool", messageID, id}`) on the bus and records it; when
  `save_denied`, the asked request's `save` is `[]`. The call itself is
  **not** executed: it settles as a `permission.rejected` tool part with
  upstream's unattended message
  `Permission {action} needs approval, and nobody is present to give it`.
  This is the unattended branch of upstream ask semantics (see Deferred for
  the blocking waiter).
- **Allow** (including `save_denied` alone) -> executes exactly as before.
  `save_denied` on an allowed call has no prompt-loop effect today because
  the prompt loop never consults/persists saved approvals (see Deferred).

### Enforced matrix

| Policy (resource `"{action}:{resource}"`) | Effect on prompt-loop tool call |
| --- | --- |
| `tool.use` = deny (any resource) | Blocked before execution; `permission.rejected` tool part error; message names the denied `tool.use` resource |
| `tool.use` = allow / no match | Falls through to auto check, then allow |
| `experimental.tool.auto` = deny (any resource, no tool.use deny) | Ask: `permission.asked` published, call not executed, unattended-denial tool part error |
| `experimental.permission.save` = deny (resource or save candidate) | Ask (if any) carries `save: []` — no approval persistable for it; also recorded as `save_denied` on allow/deny decisions |
| No matching policy | Unchanged execution |

Tool coverage: `read`, `write`, `edit`, `bash`/`shell`, `grep`, `glob`,
`list`, `webfetch`, `websearch` (resource derivation); unknown tools derive
no resources so managed policy cannot match them and they keep the existing
"unknown tool" result.

## Tests

- Unit (`src/tools.rs`): action/resource/save derivation per tool; webfetch
  site/fragment rules; decision precedence (`tool.use` > auto > allow/none);
  `save_denied` via resource and via save-only candidate and combined with
  ask; directory-document wiring through `policy_match_effect`.
- Integration (`tests/official_permissions.rs`, mock SSE provider):
  `tool.use` deny blocks only the matching `write`, sibling executes;
  `tool.auto` deny + `saveDenied` blocks execution, error message exact,
  `permission.asked` observed on `/api/event?types=permission.asked` with
  `"save":[]`; shell `tool.use` deny (`shell:echo *`) outranks a broad
  `experimental.tool.auto` deny and blocks the command.

## Deferred (explicitly not implemented)

1. **Blocking ask / reply wakeup.** Upstream `Permission.assert` blocks on
   a deferred until `permission.reply`. Rust has no waiter: the prompt loop
   is synchronous around `tools::execute`, and `routes_misc` permission
   reply only mutates the request store (no bus publish, no wakeup, and the
   store/`lock_permission_requests` are private to that file, which this
   round does not own). Prompt-generated asks therefore are not inserted
   into `PERMISSION_REQUESTS` (list/get/reply endpoints cannot see them;
   a reply to one would 404) — they exist as `permission.asked` events plus
   the settled error part. Wiring needs a `pub(crate)` register/waiter API
   in `routes_misc` (store insertion on ask, reply publishes/wakes) owned
   by that file's round. Until then ask = unattended denial, never execution.
2. **`saveDenied` gate in `routes_misc` reply persistence.** For requests
   created through the HTTP `permission_create` surface, `permission_reply`
   ("always") still persists `save` entries without consulting
   `experimental.permission.save` for the exchange's directory (the handler
   does not even receive `State`). Enforcing there needs that handler to
   take the app directory and call the same decision; out of owned files.
   Prompt-generated asks are covered by stripping `save`.
3. **Saved-approval fallback in prompts.** Upstream settles agent/session
   `ask`s with saved approvals unless `saveDenied`. Rust's prompt loop does
   not evaluate agent/session permission rulesets at all (defaults allow),
   so there is no fallback to suppress; implementing full
   `Permission` evaluation (agent + session rules, `evaluateAll`
   deny>ask>allow, saved fallback, unattended rules, plugin hook) is a
   separate parity item beyond managed policy.
4. **Portable shell scanner.** No `ShellParse`/`scan` port: shell resources
   are the whole command, so narrow subcommand denies inside compound or
   dynamic commands (`shell:rm *` vs `eval $(...)`) do not match, and the
   opaque-shell arms (`UnverifiableError`, broad-deny ask with
   `metadata.reason`, external-directory request) are absent. Broad managed
   denies (`tool.use: *`/`shell:*`, `shell:echo *`) still block via
   whole-command matching. The multi-request shell flow
   (`external_directory` + `shell` asserts) is likewise not modeled.
5. **Tool catalog filtering.** Upstream drops whole-action-denied tools
   from the model-visible catalog (`isActionDenied`); Rust still offers
   every tool and enforcement happens at execution (the model receives the
   error part and can adapt). Execution-time blocking is strictly safer
   but differs in what the model sees.
6. **Case-insensitive path matching** (`ignoresCase` for `read`/`edit`/
   `external_directory` on macOS/Windows/machine paths) is not applied to
   managed-policy resource matching; `policy_match_effect` globbing is
   case-sensitive, as before for the other policy actions.
7. **Other execution surfaces.** Only the prompt loop calls
   `tools::execute` (verified by grep), so no other surface needed the
   branch this round; direct HTTP shell/tool endpoints, if added later,
   must reuse `decide_tool_policy` rather than `tools::execute` raw.

## Verification

`flock /tmp/opencode/cargo-bench.lock` wrapping
`CARGO_BUILD_JOBS=2 nice -n 10 cargo test --bin opencode-rust tools::` plus
`cargo test --test official_permissions` and
`cargo test --test official_session_stream` (regression: prompt-loop
streaming/tool execution unchanged when no policy matches).

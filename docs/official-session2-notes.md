# Official session tests, round 2 — port notes

Scope: 8 upstream files in `/tmp/opencode/upstream/packages/server/test/`
ported to black-box HTTP tests in `tests/official_session2.rs` (std-only,
helper copied from `tests/conformance.rs`, unique port `14212`). No `src/`
edits (another agent owns `src/session.rs`); no cargo runs were performed
for this round — active tests were mapped by tracing current handlers, and
the file was parse-checked with `rustfmt` only.

## Rust evidence used for classification

Present today:

- `GET /api/session/{id}/message` — `src/main.rs`, `session_messages`.
  Returns `{data:[...], cursor:{previous:null,next:null}}` in insertion
  order. **No query handling**: `type`/`order`/`limit`/`cursor` are ignored
  and unknown types are not rejected.
- Session create/get — `src/main.rs` (`create_session`, `get_session`).
  Create ignores `location.directory` and any `x-opencode-directory`
  header; the server has a single directory.
- `GET /api/form` — `src/routes_misc.rs` `list_forms` stub:
  location-wrapped `{data:[]}` always.
- `GET /api/permission/request` — global (not per-location/per-session)
  in-memory store in `src/routes_misc.rs`.
- Per-session permission routes — `src/routes_misc.rs`:
  `POST …/permission` (`{data:{id,effect}}`, effect defaults to `"ask"`),
  `GET …/permission`, `GET …/permission/{requestID}` (404
  `PermissionNotFoundError` when the id belongs to another session),
  `POST …/permission/{requestID}/reply` → always `204` (even for foreign
  ids; upstream expects `404` there).
- Global shell/pty stubs — `src/routes_misc.rs`: `POST /api/shell` and
  `POST /api/pty` always return `200` `"running"` shapes.

Absent today (hence `#[ignore = "pending: …"]`):

- `POST /api/experimental/session/import`, `GET /api/experimental/session/{id}/export`
- Message type filter/order/limit/cursor pagination and type validation
- `POST /api/session/{id}/move`; per-location form/permission stores
- `GET /api/session/{id}/diff`
- Per-session form routes `POST/GET /api/session/{id}/form`,
  `GET …/form/{formID}`, `POST …/form/{formID}/reply`
- `POST /api/session/{id}/shell`; 503-no-execution-plane semantics for
  session shell, `/api/shell`, `/api/pty`
- `POST /api/session/{id}/synthetic`, `POST /api/session/{id}/compact`
  (only the internal `Engine::add_synthetic` in `src/session.rs` exists)
- Per-session Effect-style instances (LayerMap selector, plugin hooks,
  TestLLM) — see not-black-box below

## Per-file classification

| Upstream file | Upstream tests | Active Rust tests | Ignored-pending | Not-black-box |
| --- | ---: | ---: | ---: | ---: |
| `message.test.ts` | 2 | 1 | 2 | 0 |
| `session-move-interactions.test.ts` | 1 | 2 (slices, see below) | 1 | 0 |
| `session-diff.test.ts` | 1 | 0 | 1 | seeding sub-assertions |
| `session-import.test.ts` | 7 | 0 | 7 | 0 |
| `session-instances.test.ts` | 1 | 1 (slice, see below) | 0 | 1 (root) |
| `session-admit-location.test.ts` | 1 | 0 | 1 | internal sub-assertions |
| `session-form.test.ts` | 1 | 1 (global stub slice) | 1 | 0 |
| `session-shell.test.ts` | 2 | 0 | 2 | 0 |
| **Total** | **16** | **4 active Rust tests** | **15** | **1** |

Reading the table: every upstream test maps to exactly one Rust
`#[ignore]` test (15 `pending:` + 1 root not-black-box `session-instances`
skeleton, itemised below; the ignored columns sum to the upstream
count). The 4 active tests are **additional current-shape slices**, not
1:1 upstream ports, per the round-2 brief ("message list/get shapes, form
routes exist? — write active assertions"):

- `message_list_get_shapes_active` — `message.test.ts` slice: session
  create/get envelopes and the empty-list shape
  `{data:[], cursor:{previous:null,next:null}}` (the upstream end-page
  expectation).
- `global_form_list_shape_active` — `session-form.test.ts` /
  move-interactions slice: `GET /api/form` → located `{data:[]}`.
- `global_permission_request_list_shape_active` — move-interactions
  slice: `GET /api/permission/request` → located `{data:[]}` on a fresh
  server.
- `session_permission_lifecycle_active` — move-interactions +
  instances slices: permission create `effect:"ask"`, list/get, foreign
  GET → `404 PermissionNotFoundError`, own reply → `204`, list empty
  after reply. (Foreign *reply* `404` is not active: Rust returns `204`.)

### Rust test inventory (20 tests)

Active (4): listed above.

Ignored-pending features (15):

- `message_filter_pagination_both_directions_pending` (message)
- `message_unknown_type_rejected_pending` (message)
- `session_move_clears_source_interactions_pending` (move)
- `session_diff_range_validation_pending` (diff)
- `import_preserves_parent_id_pending`,
  `import_upgrades_legacy_native_pending`,
  `import_rejects_clone_with_existing_messages_pending`,
  `import_rejects_duplicate_message_ids_pending`,
  `import_rejects_invalid_message_pending`,
  `import_rejects_missing_parent_pending`,
  `import_rejects_self_parent_pending` (import ×7)
- `admit_synthetic_compact_deleted_location_pending` (admit-location)
- `session_form_deleted_and_live_location_pending` (form)
- `session_shell_unavailable_host_503_pending`,
  `global_shell_pty_unavailable_host_503_pending` (shell ×2)

Not-black-box at root (1):

- `session_instances_http_isolation_skeleton` (instances). The ignored
  body asserts only HTTP-visible isolation (own form/permission listed,
  foreign GET/reply `404`, own reply `204`) because per-session seeding
  is impossible black-box (below).

## Why some upstream assertions are not black-box

- `session-instances.test.ts` (root): builds per-session Effect instances
  through a `LayerMap` + `Instance.Service` selector, registers a plugin
  via `define({… ctx.agent.transform / ctx.session.hook("prompt"|"context"|"generate")
  / ctx.permission.hook / ctx.tool.transform / ctx.command.transform })`,
  drives `TestLLM`/`TestAI` and a replaced `SessionRunnerModel`, then reads
  `Form.Service`, `Permission.Service`, `sessions.*` (core service API,
  not HTTP) and `LocationServiceMap.keys`. Boot-once ordering, hook
  temperature/tool/command effects and `locations.keys == []` have no HTTP
  equivalent. Only the foreign-id `404` isolation slice is HTTP-visible
  (partially active today for permission GET).
- `session-diff.test.ts` (seeding sub-part): upstream stubs
  `SessionExecution.Service` and publishes `Bus` events
  (`InboxDelivered`, `Step.Started`, `Step.Ended`) to deliver a prompt/step
  without a model. The `from=<assistant id> → 400 {field:"from"}` case
  depends on that seeded turn; the HTTP range validation (empty diff,
  unknown `from` → `404 MessageNotFoundError`, unknown session → `404`)
  is pending-feature, not not-black-box.
- `session-admit-location.test.ts` (internal sub-assertions):
  `locations.keys == []` after each admission and
  `sessions.inbox(...)` type ordering are TS-internal state. HTTP-visible
  admission (`POST …/synthetic`, `POST …/compact` → `200` on a deleted
  worktree) is pending-feature.
- `message.test.ts` setup uses the generated client plus
  `api.experimental.session.import` — HTTP-reachable once import exists,
  so pending-feature rather than not-black-box. Likewise the move test's
  `waitForAskPermission` is polling `GET /api/agent`; only per-location
  activation/move semantics are missing.

## Notes / risks for whoever un-ignores these

- Current Rust behaviours that contradict upstream expectations and are
  therefore *not* asserted actively: message handler ignores `type`
  (unknown types return `200` with all messages, not `400`); foreign
  permission reply returns `204` (upstream `404`); global shell/pty stubs
  always `200 "running"` (upstream `503 ServiceUnavailableError` with no
  host); `GET /api/form` always `[]` regardless of session.
- Ignored import tests build payloads by string surgery on the
  create-session response (`data_object`/`with_new_id`/`with_parent_id`
  helpers). When import lands with strict schema validation, tighten
  these to a real `Session.Info` fixture and re-check field names
  (`parentID`, `location.directory`, native-upgrade shapes).
- The clone-conflict test currently asserts `GET …/export → 200` then
  re-imports the same message id directly; upstream builds the clone from
  the exported `{info, messages}` payload. Rewire to the exported payload
  once export exists.
- The cursor tokens in the pagination test are treated as opaque strings
  (`"next"`/`"previous"` fields), matching the generated-client contract;
  if Rust emits a different cursor envelope, adjust extraction, not the
  ordering assertions.
- Helper provenance: copied from `tests/conformance.rs` with port
  `14199 → 14212`, temp-dir prefix renamed, and one added header-aware
  request variant (`x-opencode-directory`) for the move test. The server
  ignores that header today; the test sends the raw (unencoded) path —
  temp paths used contain no characters needing URL-encoding.

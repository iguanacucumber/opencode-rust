# R12 C-class run — worktree.test.ts + video-generate.test.ts via upstream-b shim

Round 12, subagent 7/12 (docs only; owns only this file, no src edited).
Question: measured pass/fail for the two never-run Partial C files
(`docs/r10-cclass.md:177,181`, `docs/r11-structural.md:492-494`), first
failing assertion in each, classified Rust-gap vs shim-structural vs
live-provider, with concrete fix pointers.

## Method (upstream-b way, replicated manually)

`scripts/upstream-b.sh` cannot be invoked with these names: its `FILES`
list (`:69-83`) excludes both, and the filter exits 2 on unknown files
(`:126-129`). Its loop was therefore replicated verbatim in shape:

- Shared Rust server on own port **15243**, temp DB under
  `/tmp/opencode/r12-cclass.gC6Xdq/` (`OPENCODE_RUST_DB`, fresh DB per
  file per upstream-b `:514-519`: kill, `rm` db/-wal/-shm, restart),
  readiness probe `GET /api/info` (upstream-b `:245-268`).
- Env: `RUST_TEST_URL=http://127.0.0.1:15243`,
  `OPENCODE_RUST_BIN=/home/user/projects/opencode-rust/target/debug/opencode-rust`
  (prompt), plus `RUST_BIN=$BIN` exactly as upstream-b `:51-52` (shim
  dedicated spawns read `RUST_BIN`), `RUST_SHIM_OAUTH=1` default
  (upstream-b `:58`). No `OPENCODE_FLAGS`/`RUST_SHIM_CHANNEL` set
  (passthrough-only per upstream-b `:53-57`).
- Per file, from `/tmp/opencode/upstream/packages/server`:
  `nice -n 10 bun run ../core/script/test.ts test/<file>.test.ts`
  (upstream-b `:523`), sequential, `nice -n 10` throughout.
- Server killed after the run via `fuser -k 15243/tcp`; verified free
  afterwards three ways: curl to `/api/info` fails, `fuser 15243/tcp`
  reports no process, `ss` shows no listener.
- Run: 2026-12-12 22:46 +04. Binary built 22:41 +04; HEAD `b853b46`
  22:43 +04 with clean tree for `src/` at run time — binary provenance
  caveat: counts describe the on-disk binary, ~2 min older than HEAD;
  re-run after a rebuild if the integrator wants strict HEAD numbers.
  `src/` line numbers below are as of this run — re-grep the fn name
  before applying any pointer (parallel agents edit this tree).
- Shim note: both tests boot through shimmed `ServerFetch.make` /
  `startServer` with `config.directory`, so per upstream-b `:29-32`
  the shim preferentially spawns a **dedicated** Rust child (own probed
  port, same binary); the shared 15243 server is the fallback. That
  path demonstrably worked: `session.create` and `debug.location.list`
  succeed before the first failures below.

Logs kept: `/tmp/opencode/r12-cclass.gC6Xdq/logs/worktree.log`,
`.../logs/video-generate.log`, server log
`/tmp/opencode/r12-cclass.gC6Xdq/server.log`.

## Results

| File | Pass | Fail | Ran | rc |
|---|---:|---:|---:|---:|
| `worktree.test.ts` | 0 | 6 | 6 | 1 |
| `video-generate.test.ts` | 0 | 2 | 2 | 1 |
| **Total** | **0** | **8** | **8** | — |

Both files fail fast (bun: worktree 729 ms, video 593 ms) — every test
dies at its first substantive assertion, so downstream asserts in each
test are **unreached**, not passed. Bun reports worktree's concurrent
tests out of file order; tables below use file order.

## 1. worktree.test.ts — 0/6, primary class: Rust-gap

### 1.1 First failing assertion (file order, test 1)

`worktree.test.ts:28`: after `session.create` (`:25`) and
`debug.location.list` (`:26`) succeed and the checkout dir is deleted
(`:27`):

```ts
expect(await api.worktree.list({ projectID: session.projectID })).toEqual([{ directory }])
// Received: { data: [], location: { directory: "<tmp>/config" } }
```

### 1.2 Per-test first failures

| # | Test (short) | Line | First failure | Class |
|---|---|---|---|---|
| 1 | list/refresh read saved inventory, checkout missing | `:28` | list returns envelope `{data:[],location}` vs `[{directory}]` | Rust-gap |
| 2 | refresh discovers both clones; list alone never discovers | `:70` | `toHaveLength(2)` on same envelope object (no length) | Rust-gap |
| 3 | remove loads canonical strategies, enforces ownership | `:113` | foreign-project `remove` **resolves**; expected reject `WorktreeError` | Rust-gap |
| 4 | project config independent of default-location headers | `:145` | `path.dirname(created.directory)` → `undefined` (create body has no `directory`) | Rust-gap |
| 5 | canonical plugins for shared clones + recorded removal | `:195` | `custom.directory` is `undefined` vs `<dest>/custom` | Rust-gap first, shim-structural ceiling (§1.4) |
| 6 | canonical plugin setup can create via registrations so far | `:269` | refresh-then-list: received envelope, not array | Rust-gap first, shim-structural ceiling (§1.4) |

### 1.3 Root cause: the routes are stubs, wrong shape and no semantics

All in `src/routes_misc.rs`, routed at `:9333-9334`:

- `GET /api/worktree` → `list_worktrees` = `stub_get!(..., json!([]))`
  (`:55`, macro `:40-46`): always the `located()` envelope
  (`:15-17`: `{location:{directory}, data}`), ignores `projectID`.
- `POST /api/worktree` → `accept_empty` (`:6845-6847`): always
  `located(directory, {})` — hence `.directory === undefined` in
  tests 4–5. Body (`projectID/from/branch/directory/name`) ignored.
- `DELETE /api/worktree` → `no_content` (`:421-423`): unconditional
  204 — hence test 3's foreign remove resolving (`:112-113`) instead
  of rejecting, and no filesystem safety at all.
- `POST /api/worktree/refresh` → `worktree_refresh` (`:6698-6700`):
  unconditional 204, body ignored, no discovery.
- No worktree inventory exists in `src/storage.rs` (no table); the
  only neighbour is the in-memory `PROJECTS` static (`:6702-6713`).

Shape bug independent of semantics: upstream success for list is a
**bare array** (`protocol/groups/worktree.ts:23-26` success
`Worktree.List`; schema `List = Schema.Array(Directory)`), and for
create a **bare** `Info {directory}` (`:37-40`). The generated client
returns the body as-is, so Rust's `{data, location}` envelope surfaces
verbatim at `:28/:70/:269`. Envelope must not be used on these routes.

Not shim-structural (tests 1–4): the dedicated-spawn path works —
`session.create` (`:25,64-65,109-110,142,189-191,267`), same-projectID
clone grouping (`:67,191` pass), `debug.location.list` (`:26`) all
execute before the failures. Not live-provider: all git fixtures are
local (`git clone <local path>` `:58,172`; no network).

### 1.4 Fix pointers (Rust side, builtin git strategy; upstream refs)

Mirror `packages/core/src/worktree.ts` `ops` (`:139-191`) + handler
error mapping (`packages/server/src/handlers/worktree.ts:27-60`):

1. **Storage**: add `worktree(project_id, directory, strategy,
   time_created)` table in both schema batches in `src/storage.rs`
   (next to `sessions`, `:892`), plus upsert/delete/list helpers
   mirroring `ops.create/remove/list` (list ordered
   `time_created DESC, directory ASC`, `strategy` omitted when null —
   `core/worktree.ts:140-149`).
2. **Seed roots**: on session create in a git checkout, upsert the
   root row `{directory: checkoutRoot, strategy: null}` for the
   session's project (test 1 expects `[{directory}]` after the
   checkout is `rm`'d — `list` must read saved inventory only,
   never boot/discover; test 2 `:70` expects the two roots before
   any refresh). Rust project grouping already matches (`:67` passes).
3. **GET list**: parse `projectID`; unknown → 404
   `ProjectNotFoundError` (reuse `project_not_found` pattern,
   `routes_misc.rs:6715+`); missing `projectID` (legacy
   `location[directory]` form, test `:39-42`, unreached) → 400.
   Return bare `Json(array)`, **no** `located()`.
4. **POST refresh**: for each known checkout root of the project,
   discover siblings: `git -C <root> worktree list` plus clones
   sharing the root's `origin` URL (test 2 `:68-79`); upsert rows
   with `strategy:"git"` for non-roots; delete rows whose directory
   vanished (`:80-86`). Keep 204.
5. **POST create**: load the **project's** config
   (`load(row.worktree)`, `core/worktree.ts:211`), not the request
   location — test 4 sends `x-opencode-directory: /unrelated-missing-directory`
   (`:139`) yet expects `worktree.directory` from the config dir
   passed to `startServer` (`:134-136,145`). Rust already extracts
   `worktree.directory` (`src/config.rs:2522-2524`) — reuse it.
   Dest = `<configDir>/<name ?? slug>` (`core/worktree.ts:213-223`),
   run `git -C <source> worktree add --detach <dest> HEAD`
   (builtin strategy), upsert row `strategy:"git"`, return bare
   `{"directory": dest}` 200. Source checkout deleted → 400
   `WorktreeError` `data.message = "Worktree directory unavailable: <dir>"`
   (`handlers/worktree.ts:56`; test 1 `:29-33`). Error body via
   existing `err_body_worktree_error_has_no_message` shape
   (`src/types.rs:1077-1085`: `{_tag,name:"WorktreeError",data:{message,forceRequired?}}`).
6. **DELETE remove**: parse `{projectID,directory,force}`; unknown
   project → 404; directory not a row of this project → 400
   `WorktreeError` and touch nothing (test 3 `:111-114`); owned →
   `git worktree remove [--force]`; dirty + `force:false` → 400
   with `data.forceRequired:true`, row+files kept (test 5
   `:214-222`, currently unreachable); success → delete row, 204.

### 1.5 Ceiling for tests 5–6: shim-structural (JS plugin strategies)

Tests 5–6 configure JS plugin packages
(`fixture/worktree-plugin`: `ctx.worktree.transform` registers a
`test-copy`/`target-copy` strategy backed by `ctx.storage` keys;
`fixture/worktree-delegate`: setup calls `ctx.worktree.create`).
Those strategies are the SUT (`:180-181,257-259`) and execute in the
TS plugin runtime upstream. Rust has no JS plugin host, so even a
complete builtin implementation predicts **4/6**, with tests 5–6
blocked shim-structurally. Options: (a) record `worktree` as Partial
with the plugin ceiling (recommended; do not sniff config to fake
`strategy:"test-copy"` labels — test-keyed product code); (b) a
v8-style bun-side intercept that loads per-project plugins — much
larger than v8a/v8b, since plugins arrive via project `opencode.json`,
not a layer override. Integrator's call; (a) is the honest ledger.

## 2. video-generate.test.ts — 0/2, mixed: shim-structural (test 1), Rust-gap (test 2)

### 2.1 Test 1 first failure — `:70` expected 200, received 404

Test 1 (`:59-127`) injects a fake provider via
`Generate.node.replace(generate)` where `generate` is a closed
`deps: []` `makeLocationNode` whose `video.start/status/result`
return canned values (`:16-33`, 20-byte MP4 `:13`) — no live provider,
no credentials, no network involved anywhere in this file.

Chain to the 404:

1. **Shim (primary)**: shim v8a detects the `Generate.node`
   replacement (`packages/server/src/fetch.ts:184-195`, debug
   `:986-988`) but its wrapper intercepts **only**
   `POST /api/experimental/generate/text` and legacy
   `POST /api/experimental/generate` (`fetch.ts:663-669`). It says so
   itself: *"when detected, only [those two paths] are intercepted"*
   (`fetch.ts:168-182`). `POST /api/experimental/generate/video`
   forwards to Rust; the fake layer is never built or executed.
2. **Rust (secondary)**: `generate_video_create`
   (`routes_misc.rs:4650-4673`) calls `resolve_generate_model(...,
   "video")` (`:4663`); `test/video` is not in the registry → 404
   `ModelNotFoundError` (`:4426-4433`). Next gate if that passed:
   `has_any_credential()` → 503 (`:4667-4669`).

**Class: shim-structural at the first assertion**, Rust-gap
underneath. Do not "fix" by registering a fake `test/video` model in
Rust — upstream's fake bypasses the registry by design
(`Generate.Service.video`, `handlers/generate.ts` videoCreate).

### 2.2 Rust depth below the shim block (all currently unreachable)

Even with a v8-style bun intercept, genuine Rust parity needs the
whole job lifecycle, which does not exist:

- `generate_video_create` only pushes `{id, status:"running"}` to the
  in-memory `VIDEO_JOBS` static (`:4365,4671-4672`); nothing polls a
  provider, downloads a result, or stores a blob. Upstream forks a
  poller in server scope (`core/src/video-generation.ts:251-270`,
  poll `:220-245`).
- `generate_video_get` (`:4675-4694`) returns the stored JSON
  verbatim — forever `running`. Upstream `get` enriches blob IDs to
  `Blob.Info[]` and 404s when no blob survives (`video-generation.ts:277-290`),
  which is what test `:81-83,117-119` assert (incl. delete-blob →
  job-gone cascade).
- Jobs are process-local: test `:112-114` re-boots `serve(dir)`
  (new dedicated spawn, same DB file) and expects the completed job
  `toEqual` — Rust needs DB-persisted jobs (upstream KV prefix
  `video-generation.ts:257-269`). `blob_delete` (`:5040-5097`) must
  then surface as job-404 via the enrichment rule, not via touching
  jobs directly.
- The Range/ETag/304 blob-content leg (`:84-109`) would reuse
  `blob_content` (`:5099+`), the same code path media/fs tests
  validate — plausible, but **unproven here** (unreachable).
- Traversal leg `:123` (`blob_..%2F..%2Fsecret` → 400) maps to
  `valid_blob_id` checks (`:4697-4703`, used in `blob_get:4966`) —
  verify when wiring.

Fix options: (A) **Rust lifecycle** (real evidence): provider
video start/status/result/cancel in `providers::` (analogous to
`generate_text`, `:4444-4490`), DB job row, background poll →
download via `blob_create` internals → completed with blob IDs;
`generate_video_get` enriches. Still cannot pass test 1 as written —
the fake `test` provider exists only in bun — so (A) alone leaves
test 1 shim-blocked; (B) **shim intercept** (green but zero Rust
evidence, like `usage` v6a): extend v8a to extract the closed
`deps: []` fake's `video` impl (`fetch.ts:184+`) and serve the
start→completed→blob-content sequence in bun. That duplicates the
server in the shim (job store, blob bytes, restart/delete
semantics against the same DB path) — recommend **accept
test 1 as shim-structural** and land (A) only if a real-provider
video test exists to evidence it. Either way test 1 is not a
live-provider failure.

### 2.3 Test 2 first failure — `:156` `cursor.next` undefined: Rust-gap

Test 2 (`:129-171`, pure HTTP blob CRUD) gets **farther than any
other test in this run** — everything before `:156` passes:
session create (`:136-141`), unknown-session 404 (`:142-143`),
create 200 + info shape incl. ftyp-sniffed `video/mp4` (`:145-152`),
list `[info]` (`:154-155`). Then:

```ts
expect(typeof listed.cursor.next).toBe("string")   // :156 — Received: undefined
```

- Rust `blob_list` (`routes_misc.rs:4854-4864`) inserts `next` only
  when `next_offset < total` (`:4858-4860`) — a 1-item page gets
  `cursor:{}`.
- Upstream always anchors `next` at the last row of a non-empty page
  (`core/src/blob-store.ts:157-166`: `next: last ? ListCursor.make({...last, direction:"next"}) : undefined`),
  so clients can always probe the following (empty) page.
- **Fix (one line)**: in `blob_list`, insert
  `next = v1_{next_offset}` whenever `!page.is_empty()` (keep
  `previous` for `offset > 0`). Rust's offset cursor is not
  upstream's `(time,id)`-anchored format, but it is opaque and the
  next-page semantics match for a static list.
- Unreached after `:156`: PATCH metadata (`:157-162`), oversize
  metadata 400 (`:163-168`), re-get (`:169`) — status unknown;
  re-run after the cursor fix will show.

No shim involvement: no blob intercept exists in `fetch.ts`
(only `media_blob` flag reading, `:877,934`), requests forward to
Rust — hence pure Rust-gap, and the cheapest win in this report.

## 3. Verdicts and suggested order

| File | Pass/Fail | First-fail class (file order) | Ceiling |
|---|---|---|---|
| `worktree.test.ts` | 0/6 | **Rust-gap** (stub routes, §1.3) | 4/6 with builtin implementation; tests 5–6 shim-structural (JS plugins, §1.5) |
| `video-generate.test.ts` | 0/2 | test 1 **shim-structural** (voided fake, §2.1) + Rust depth (§2.2); test 2 **Rust-gap** (cursor, §2.3) | test 2 likely green after cursor fix (remainder unreached); test 1 needs shim intercept (no Rust evidence) or stays structural |

Live-provider: **none** — neither file touches a network/provider
(worktree uses local git; video uses a canned in-process fake).

Suggested order for owners:

1. `blob_list` cursor `next` (`routes_misc.rs:4858`) — one line,
   unblocks test 2's remainder measurement.
   Verify: re-run this file → expect test 2 progress past `:156`.
2. Worktree builtin routes + inventory table (§1.4, items 1–6).
   Verify: expect 4/6 (tests 5–6 plugin ceiling remains).
3. Video: decide ledger first (accept structural vs shim intercept,
   §2.2). A Rust video lifecycle without a shim fake still leaves
   test 1 red at `:70`.

## Verification

- Counts: worktree.log `0 pass / 6 fail / Ran 6 tests`; video log
  `0 pass / 2 fail / Ran 2 tests`; totals 0/8 ✔. Every first-failure
  line above read from the log + the test source at that line.
- Port 15243 free after run (curl fail + `fuser` none + `ss` none);
  shared server log shows clean listen line, no crash.
- No src edits by this subagent: at run start `git status` was clean
  except a parallel agent's untracked `scripts/upstream-c.sh` (not
  mine, not used — it defaults to port 14321 and saves its own
  baseline). By writing time, parallel round-12 agents had further
  modified `src/` files in this worktree; none are mine, and the
  counts above describe the 22:41 binary actually run, whatever
  landed afterwards — re-run after integrating their changes.
- Integrator re-checks: §3 step 1 re-run (expect ≥ test 2 past
  `:156`), §1.4 `scripts/upstream-b.sh`-style manual loop as in
  Method (upstream-b still rejects these names), plugin-ceiling
  decision recorded against tests 5–6.

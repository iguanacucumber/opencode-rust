# R5 space notes: experimental space sync (key-value + revisions/epochs)

Round 5 subagent 24/24 (docs only; no `src/` edits). Owns only this file.

Sources read:

- Spec: `docs/spec/openapi.json` — paths `/api/experimental/space/*`,
  schemas `Space.*`, event schemas `experimental.space.*` (extracted by
  script, not eyeballed).
- Upstream HTTP test: `/tmp/opencode/upstream/packages/server/test/space.test.ts`
  (428 lines, 2 `it.live` cases, read in full).
- Upstream store test: `.../test/space-store.test.ts` (973 lines, 19
  `it.live` cases, skimmed: harness + case names + assertion styles).
- Upstream implementation (for semantics the spec text omits):
  `packages/server/src/handlers/space.ts`,
  `packages/server/src/space-store.ts`,
  `packages/schema/src/space.ts`, `packages/core/src/space.ts`.
- Current Rust landing spots: `src/main.rs` (`event_stream` :593,
  `AppState` :38), `src/events.rs` (`EventBus::envelope` :235,
  `stream_id` :152), `src/routes_misc.rs` (`heap_authorized` :3575),
  `src/types.rs` (`err_body` :172 / `invalid_request` :190).
  There is **no** `/api/experimental/space/*` route in Rust today
  (`docs/route-coverage.md:232-236`, MISSING ×5).

## Headline

- **Portable count: 2 / 21 upstream cases** are HTTP-portable unchanged —
  both `space.test.ts` cases (class B, `ServerFetch`). The other
  **19 / 19 `space-store.test.ts` cases are layer-graph C** as written
  (direct `LayerNode.compile` + recorded SQL + `Deferred` gates).
- Under the literal in-memory-only MVS below: **1 of the 2 portable cases
  passes in full** (`two clients follow one space…`); the other
  (`syncs a space…across a restart`) passes its entire first-boot segment
  and fails only the post-restart segment, which needs persistence
  (upgrade path §6). With the SQLite-backed store, both pass.
- Spec discrepancy, measured: the brief said "10 ops". The spec contains
  **5 HTTP `operationId`s** (`experimental.space.write|sync|subscribe|
  unsubscribe|reset`) + **3 SSE event types**
  (`experimental.space.updated|deleted|resync`) = **8 distinct space
  wire ops**. All 8 are tabled below; nothing else with `space` in an
  operationId exists in `openapi.json`.

## 1. Model in one paragraph

A *space* is a client-named namespace (`Space.Name`) holding
`key → value`, both opaque strings (value is arbitrary client text, e.g.
JSON; server never parses it). Every key-changing write in a space takes
that space's next **revision** (per-space monotonic `u64` from 1; 0 =
never written; never reused). Server identity is an **epoch** (UUID);
a **cursor** is an opaque server string `"{epoch}.{revision}"` (plus a
`"{epoch}.{revision}.{head}"` continuation form while a snapshot is
paging). Clients sync by paging (`Space.Page` = `Snapshot` | `Delta`),
save the page cursor, then `subscribe` an open `/api/event` stream:
the server replays changes since the cursor (catch-up) and then streams
live changes as `updated`/`deleted` events, or sends `resync` when the
cursor is unusable or the catch-up does not fit. `reset` replaces the
epoch only (data and revisions stay), invalidating every saved cursor —
the post-backup-restore escape hatch. This is CRDT-*ish* only in the
loose sense: last-writer-wins per key by server revision order, no
client-side merge/conflict logic; the server is the single sequencer.

## 2. Op table (spec-exact)

All five HTTP ops are `POST`, JSON in/out, `tags:["experimental"]`, no
parameters. Common errors: `400 InvalidRequestErrorEncoded`
(`{_tag,message,kind?,field?}`), `401 UnauthorizedErrorEncoded`.
Limits (schema + handler): write 1–1024 changes, values ≤ 1 MiB UTF-8
total; sync/subscribe/unsubscribe 1–100 spaces, each once; sync pages
and subscribe catch-ups share a **500-row budget** across the request,
in request order.

| # | Op (`operationId`) | Path | Request | Success response |
|---|---|---|---|---|
| 1 | `experimental.space.write` | `POST /api/experimental/space/write` | `{changes: Space.Change[1..1024]}` | `200 {spaces:[{space, revision, cursor}]}` — one entry per space **in first-appearance order**, `revision`/`cursor` = that space's head after the write |
| 2 | `experimental.space.sync` | `POST /api/experimental/space/sync` | `{spaces:[{space, cursor?}[1..100 distinct]}` | `200 {pages: Space.Page[]}` — ≤1 page per requested space, in request order; spaces past the 500-row budget get **no page** (array shorter than request) |
| 3 | `experimental.space.subscribe` | `POST /api/experimental/space/subscribe` | `{stream: string, spaces:[{space, cursor}[1..100 distinct]}` (cursor required) | `204` (empty). Side effect on the named open `/api/event` stream, see §3 |
| 4 | `experimental.space.unsubscribe` | `POST /api/experimental/space/unsubscribe` | `{stream: string, spaces: Space.Name[1..100 distinct]}` | `204`. Unknown-to-stream spaces ignored; unknown **stream** → `400` |
| 5 | `experimental.space.reset` | `POST /api/experimental/space/reset` | no body | `204`. Replaces epoch; every saved cursor becomes unusable (next sync = snapshot, subscribe catch-up = `resync`) |

SSE events on the subscribed stream (envelope = common
`{id, created, type, data}` core, cf. `src/events.rs:235`):

| Event type | `data` | When |
|---|---|---|
| `experimental.space.updated` | `{space, key, value, revision}` (all required) | A subscribed key is set (catch-up: coalesced per key; live: per revision-changing change — §4) |
| `experimental.space.deleted` | `{space, key, revision}` | Same, for a delete that removed a live key |
| `experimental.space.resync` | `{space}` | Catch-up cannot be served: cursor unusable (wrong epoch / malformed / snapshot-continuation form), or the space's coalesced changes don't fit the remaining 500-row budget, or budget already exhausted by earlier spaces. Client must re-`sync` + re-`subscribe` that space |

Canonical client flow (spec description, repeated on all 5 ops): open
`GET /api/event`, read `data.stream` from the `server.connected` seed
frame → `sync` until no page has `next` and every space got a page →
`subscribe` with the saved cursor(s) → apply stream events in order;
on `resync` repeat sync+subscribe for that space; after a reconnect,
subscribe again on the new stream with the latest cursor.

### 2.1 Shapes (`docs/spec/openapi.json` components, verbatim field sets)

| Schema | Fields (required marked *) | Notes |
|---|---|---|
| `Space.Name` | string, `^[A-Za-z0-9._-]{1,128}$` | |
| `Space.Key` | string, length 1–1024 | |
| `Space.Value` | string (any) | opaque; echoed unchanged |
| `Space.Revision` | integer 0..2^53−1 | per-space |
| `Space.Epoch` | string | upstream: UUID (`crypto.randomUUID()`) |
| `Space.Cursor` / `Space.Cursor_1` / `Space.Cursor_2` | string | `_2` = "covers every change up to this page; save it"; `_1` = pass back as `cursor`/`next`. Wire format upstream: `"{epoch}.{rev}"`, snapshot continuation `"{epoch}.{rev}.{head}"` (`space-store.ts:337-345`) |
| `Space.Change` | `{space*, key*, value*}` where `value: Space.Value \| null` | `additionalProperties:false`; missing `value` → 400 (test :248); `null` = delete |
| `Space.Entry` | `{key*, value*}` | |
| `Space.Snapshot` | `{type:"snapshot"*, space*, epoch*, revision*, entries*, cursor*, next?}` | `Space.Page` member; replaces client's whole held state for the space after its last page |
| `Space.Delta` | `{type:"delta"*, space*, epoch*, revision*, entries*, cursor*, deleted*, next?}` | `deleted: Space.Key[]`; apply entries+deletions at once |
| `Space.Page` | `anyOf[Space.Snapshot, Space.Delta]` | discriminated by `type` |

No `location`/`data` wrapper anywhere on this surface (unlike most
experimental ops) — bare `{spaces}` / `{pages}` / 204.

### 2.2 Validation & error cases (spec + `handlers/space.ts` + tests)

| Case | Result | Source |
|---|---|---|
| No/invalid credentials on any of the 5 ops, or on `GET /api/event` | `401 UnauthorizedError` | test :184-192, :321 |
| `changes` empty, >1024, non-string/non-null value, missing `value`, missing `space` | `400` | test :244-251 |
| Total non-null value bytes > 1 MiB UTF-8 (keys not counted; `é`=2 bytes counts) | `400 {field:"changes"}` | handler :17-24; test :255-273. Exactly 1 MiB OK |
| Write rejected for size ⇒ **atomic**: no space commits anything | (same 400) | test :274-296 (heads stay 1027 / 0) |
| sync/subscribe/unsubscribe: 0 spaces, >100 spaces, or a space named twice | `400`; duplicate specifically `{_tag:"InvalidRequestError", field:"spaces"}` | handler :10-11,30,37,45; test :205-228 |
| subscribe/unsubscribe with closed or never-existent `stream` id | `400 {_tag:"InvalidRequestError", kind:"stream_not_found", field:"stream"}` | handler :8-9,38,46; test :144-153 |
| unsubscribe a space the stream doesn't follow (stream exists) | `204` silently | test :138-139 |
| sync/subscribe with wrong-epoch, malformed, or post-`reset` cursor | sync → `snapshot` page; subscribe → `resync` event (not an HTTP error) | spec descriptions; test :322-325 |
| Delete of unset / already-deleted key | no revision taken, no event; write still reports space head (possibly 0 → cursor `"{epoch}.0"`) | test :164-168, :291-296; `core/space.ts:39-49` |

## 3. Minimal viable server design (in-memory)

Target: pass `space.test.ts` both cases except the restart segment
(§6). One new module (e.g. `src/space.rs`), one `AppState` field, five
routes (register alongside the other experimental routes in
`src/routes_misc.rs`, or in `main.rs` next to `/api/event`), and a
small change to `event_stream` (`src/main.rs:593`). No new crate deps:
UUIDs via the existing `/dev/urandom` pattern in
`events::stream_id()` (`src/events.rs:152`).

### 3.1 State

```rust
pub struct SpaceStore { inner: Mutex<Inner> }   // std Mutex, never held across .await

struct Inner {
    epoch: String,                               // uuid; replaced by reset, else stable
    spaces: BTreeMap<String, SpaceState>,        // space name -> state
    streams: HashMap<String, Attached>,          // stream_id -> attached /api/event conn
}

struct SpaceState {
    head: u64,                                   // last assigned revision; 0 = never written
    live: BTreeMap<String, (String, u64)>,       // key -> (value, revision-of-last-set)
    dead: BTreeMap<String, u64>,                 // key -> revision-of-delete (tombstone)
}

struct Attached {
    tx: mpsc::UnboundedSender<Value>,           // SSE frames for this conn (space events only)
    covered: HashMap<String, u64>,               // space -> revision the catch-up covered
}
```

Notes: `BTreeMap` gives deterministic lookup; **wire `entries` order is
revision-ascending, not key order** — build pages by collecting
`(rev, key, value)` and sorting by rev (see §4; upstream snapshot order
is by row revision, `core/space.ts:164-167`). Tombstones are never
purged in the MVS ⇒ per-space *floor* is permanently 0 ⇒ any
same-epoch cursor yields a `Delta`, never a forced snapshot (upstream
purge/floor divergence, §6).

### 3.2 Cursor codec

```
cursor        = "{epoch}.{since}"                // delta form: "everything after since"
continuation  = "{epoch}.{since}.{head}"         // snapshot form: live rows in (since, head]
parse(c, epoch): strip "{epoch}." prefix; split '.'; 1–2 parts, each all-digits
                 and a safe integer; else Unusable
```

### 3.3 `write` — validate-all, then commit-all under one lock

1. Decode `{changes}` (1..1024, `additionalProperties:false`-equivalent
   strictness via serde); per change validate `Space.Name` pattern,
   key length 1..1024, `value` present and `string|null`.
2. Sum UTF-8 byte lengths of non-null values; `> 1 MiB` →
   `400 {field:"changes"}` **before touching state** (atomicity).
3. Lock; apply changes **in request order**:
   - set (`value` string): `rev = ++head`; `live[key]=(value,rev)`;
     remove `dead[key]`; record written change `(space,key,value,rev)`
     (even if the same value was already there — upstream `set`
     always takes a revision, `core/space.ts:23-36`).
   - delete (`null`): only if `live` contains key: `rev = ++head`;
     move key to `dead[key]=rev`; record `(space,key,null,rev)`.
     Unset/already-deleted ⇒ record nothing, no revision.
4. Heads: per space in first-appearance order — last written rev in
   this batch, else current `head` (0 if never). Respond
   `{spaces:[{space, revision:head, cursor:"{epoch}.{head}"}]}`.
5. Still under the lock (or collecting then sending before unlock):
   for each written change in order, for each attached stream with
   `covered[space] = c` and `rev > c`, enqueue one frame:
   `updated {space,key,value,revision}` or
   `deleted {space,key,revision}` (envelope via
   `EventBus::envelope`, `src/events.rs:235`). `try_send` on an
   unbounded channel never blocks ⇒ safe under the lock, and gives
   catch-up/live ordering for free (§3.5).

### 3.4 `sync` — 500-row budget, request order

1. Decode `{spaces:[{space,cursor?}]}`; reject 0 / >100 / duplicates
   (`400`, duplicates with `field:"spaces"`).
2. Lock; `budget = 500`; for each requested space **in order**:
   `if budget == 0 { break }` (remaining spaces get no page);
   emit one page (§3.4.1); `budget -= entries.len() + deleted.len()`.
3. Respond `{pages}`.

#### 3.4.1 One page

Let `head_now = state.head` (0 for unknown space).

- **Snapshot** (no cursor | unusable cursor | continuation cursor
  with `since > head_part` | delta cursor with `since > head_now`):
  rows = live entries with `since < rev ≤ until`, `until = head_now`
  (fresh) or the cursor's head part (continuation), ordered by rev asc.
  Take ≤ `budget` rows (probe one extra to know `more`).
  `revision = more ? last_kept_rev : until`;
  `cursor = "{epoch}.{revision}"`;
  `next = more ? "{epoch}.{last_kept_rev}.{until}"
        : (continuation && head_now > until) ? "{epoch}.{until}" : absent`.
  (Empty/unknown space ⇒ `entries:[]`, `revision:0`, `cursor:"{epoch}.0"`.)
- **Delta** (delta-form cursor, `since ≤ head_now`; MVS floor=0 so
  always servable): per key, its latest change with `rev > since` —
  from `live` (rev>since ⇒ entry) or `dead` (rev>since ⇒ deleted) —
  ordered by that rev asc; take ≤ `budget` rows total.
  `revision = last_kept_rev` (or `since` if none);
  `cursor = "{epoch}.{revision}"`;
  `next = "{epoch}.{revision}"` iff more rows remain.

Client contract the server must honour: a `Delta` applies atomically;
a `Snapshot`'s entries apply at once and, after its last page, the
client drops keys no snapshot page held. (Both exercised by the
`follower` in `space-store.test.ts:92-113`; HTTP-visible in
`space.test.ts:169-181`.)

### 3.5 `subscribe` / `unsubscribe` / `reset`

**subscribe** `{stream, spaces:[{space,cursor}]}`:

1. Validate 1..100 distinct spaces (duplicates → `400 field:"spaces"`).
2. Lock; look up `streams[stream]` — absent (never existed or already
   closed) → `400 {kind:"stream_not_found", field:"stream"}`.
3. `budget = 500`; for each requested space **in request order**:
   - `attached.covered[space] = head_now` (replace any earlier
     subscription of that space on this stream — re-subscribe is
     "replace", test `:742`-equivalent behaviour in store suite).
   - Catch-up rows = coalesced per-key latest changes with
     `rev > cursor.since`, rev-ascending (same derivation as Delta,
     using live+dead maps).
   - If cursor unusable (wrong epoch / malformed / continuation form)
     **or** `rows.len() > budget` **or** `budget == 0`: enqueue one
     `resync {space}` frame; consume the whole remaining budget
     (`budget = 0`) — upstream subtracts rows actually read, capped by
     the budget+1 probe, which is equivalent once not-fitting
     (`space-store.ts:246-247`).
   - Else enqueue one `updated`/`deleted` frame per row, in rev order;
     `covered[space] = last_row_rev ?? cursor.since`; `budget -= rows.len()`.
4. Unlock; `204`. Because commit (§3.3) and subscribe both take the
   same lock and sends are non-blocking, a write lands either fully
   before the catch-up snapshot (included as catch-up) or fully after
   `covered` is set (delivered live) — never missed, never duplicated,
   no pending queue needed (upstream needs one only because its store
   lock is per-space and delivery is async, `space-store.ts:97-109,252-258`).

**unsubscribe** `{stream, spaces}`: validate distinct 1..100; stream
absent → same `stream_not_found` 400; else remove those spaces from
`covered` (absent spaces ignored) → `204`.

**reset**: auth (§3.6) → `epoch = new_uuid()` under lock → `204`.
Deliberately **nothing else**: spaces, heads, tombstones, and existing
stream subscriptions survive (upstream `resetEpoch` swaps only the
epoch row, `core/space.ts:231-240`). Old cursors then parse as
unusable ⇒ sync snapshots / subscribe resyncs; live delivery on
already-subscribed streams continues by revision number.

### 3.6 SSE wiring (`GET /api/event`) and auth

Current Rust `event_stream` (`src/main.rs:593-632`) discards the seed
stream id after framing `server.connected` and filters **all** frames
through the `types` query. Space needs three changes:

1. **Register before seeding**: `let id = events::stream_id();`
   create `mpsc::unbounded_channel`, insert
   `Attached{tx, covered:{}}` into `spaces.streams[id]`, then seed
   `connected_envelope(&id)` as today. Hold a drop guard carrying
   `(Arc<SpaceStore>, id)` inside the stream state so disconnect
   removes the registration (closed-stream subscribe ⇒
   `stream_not_found`, test :145-147).
2. **Merge two sources** in the unfold: `tokio::select!` over bus
   `rx.recv()` (existing `types` filter applies) and the space
   channel `rx2.recv()` (**no** filter — upstream attaches space
   delivery outside the `types` filter; the test subscribes with
   `?types=session.created` yet reads `experimental.space.*` frames,
   `space.test.ts:88,124-135`). Upstream ordering across the two
   sources is write order in its single feed; `select!` can only
   approximate cross-source races — acceptable for the tests (writes
   are awaited sequentially), noted as the one ordering caveat.
3. Lagged/closed bus ⇒ end stream as today; space-channel close ⇒
   end stream too.

**Auth.** All 5 ops + `/api/event` must 401 unauthenticated when a
password is configured (test :184-192, :321). Reuse the Basic check
behind `heap_authorized` (`src/routes_misc.rs:3575-3591ff`:
`OPENCODE_RUST_PASSWORD` | `OPENCODE_SERVER_PASSWORD` |
`OPENCODE_PASSWORD`, user `opencode`) and `types::err_body` for the
exact `{_tag,kind,field}` extras. Caution: `heap_authorized`'s
no-env fallback accepts password `"secret"`, correct for heap-dump's
shim expectations but would newly gate `/api/event` on the shared
shim server; for space+event, gate on **explicitly configured**
password only, and have the dedicated-process shim spawn with
`OPENCODE_PASSWORD=secret` (cf. `docs/upstream-shim.md` round-4
mechanism). Error bodies: `400` via
`err_body("InvalidRequestError", msg, [("field",…)] / [("kind","stream_not_found"),("field","stream")])`;
`401` via the existing `UnauthorizedError` body (`routes_misc.rs:3792`).

### 3.7 What the MVS deliberately does not do

- No persistence (§6 upgrade), no tombstone purge/floor (unbounded
  `dead` growth; delta-forever instead of snapshot-after-purge), no
  per-space lock striping (one global `Mutex` — writes to unrelated
  spaces serialise internally but never observably reorder, since
  revisions are per-space), no `listen` extension point (upstream
  plugins never see space changes — `space-store.ts:59-63` — and no
  Rust consumer needs it yet), no backpressure beyond the unbounded
  per-stream channel (upstream bus capacity 4096/`Lagged` applies to
  bus frames only).

## 4. Ordering & coalescing rules (the easy-to-get-wrong part)

| Path | Granularity | Order | Evidence |
|---|---|---|---|
| Live events from `write` | **Per revision-changing change** — same key twice in one write ⇒ two events (rev n, n+1) | global write order; per space = revision order | spec write description; store case "write commits all…then sends each" |
| Subscribe catch-up | **Coalesced per key**: one event per key, its latest change after the cursor (set-then-delete while offline ⇒ only `deleted` at the delete rev) | by that latest rev asc | store `:390-406` (missed `a=4`@5 then `a=null`@7 ⇒ only `deleted a@7`); HTTP test has no offline-repeat catch-up — catch-up there is single-change (:119-127) |
| `sync` Delta page | Coalesced per key, same derivation | latest rev asc across entries+deleted combined | test :169-181 (`draft/2` twice ⇒ one entry `4`@5; `draft/3` set+deleted ⇒ `deleted:[draft/3]`@7; no-op deletes absent) |
| `sync` Snapshot page(s) | Live rows only (no tombstones read), `rev ≤ head-at-snapshot-start` | rev asc — **not key order**: final snapshot in test :415-420 is `[y@3, z@4, b@6, c@8]`, key order would be `[b,c,y,z]` | store case :195; test :409-423 |
| Multi-space write response | — | spaces in first-appearance order | test :94-99, :291-296 |
| Multi-space sync pages / subscribe catch-up+budget | — | request order; 500-row budget consumed in that order | spec; store cases :597, :662 |

## 5. Upstream test portability

Harness classes per `docs/official-classification.md:151-152` and
`docs/r4-bc-feasibility.md:159-160` (both already rated `space`=B/Y,
`space-store`=C/N — this pass confirms by reading the files).

### 5.1 `space.test.ts` — 2/2 HTTP-portable (class B, `ServerFetch`)

Both cases use only `ServerFetch.make` + the `@opencode/client`
generated client + a raw SSE reader over the handler (:20-45). No
injected service, no `Context.get`. Shim needs: password→env,
`database.path` reused across the two boots of case 1, SSE body
streamed through fetch-forwarding to the real Rust process.

| Case (line) | Segments | MVS (in-memory) verdict |
|---|---|---|
| `syncs a space through the API and follows it on the event stream, across a restart` (:47) | **A. First boot** (:67-298): connected-seed uuid shape, `types=` filter + other-event delivery, multi-space write/sync snapshots, subscribe catch-up (`draft/2`@2), live `deleted`@3 with cross-event ordering vs `session.created`, unsubscribed-stream isolation, unknown-space unsubscribe OK, closed/unknown stream ⇒ `stream_not_found`, offline coalesced write⇒head 7 + Delta, anon 401 ×(write,sync,subscribe,unsubscribe,event), 0/101/duplicate-space 400s ×3 ops, 100-space sync/sub/unsub OK, write 0/1025/bad-value shape 400s, 1024-change write ⇒ rev 1024, 1 MiB exact OK / +1 byte (`é`) 400, atomic reject, no-op write reports head — **all assertable over HTTP** | ✅ passable in full |
| | **B. Restart** (:301-326): same DB file, new boot; pre-restart cursor `{epoch}.7` subscribes on a fresh stream, writes continue rev 8, 9; anon `reset` 401; `reset`; sync with old cursor ⇒ snapshot, new epoch | ❌ fails with pure in-memory state (epoch regenerates, heads restart at 0, old cursor unusable ⇒ snapshot/resync instead of rev 8/9 catch-up). Passes with §6 persistence, or if the shim's "restart" merely re-`make`s against the same live process |
| `two clients follow one space on their own streams, through unsubscribe and a reconnect` (:330) | Two streams, empty-space snapshot `{revision:0,cursor:"{epoch}.0"}` ×2; both receive updated/deleted@1-3; B unsubscribes ⇒ A gets `z`@4, B gets only `session.created`; B closes, misses @4-7, reconnects with cursor `{epoch}.3` ⇒ catch-up `[z@4, b@6, deleted a@7]` then live `c@8`; fresh client snapshot = `[y,z,b,c]` rev-ordered | ✅ passable in full **provided** snapshot/delta/catch-up entries are rev-ordered (§3.1) and space frames bypass the `types` filter (§3.6) |

### 5.2 `space-store.test.ts` — 0/19 portable unchanged (class C)

Harness (`:18-48`): builds `Database`/`Bus`/`SpaceStore` via
`LayerNode.compile`, records every SQL statement via `recordedSql()`,
pauses change delivery mid-commit with `Deferred` release gates
(`hold(revision)`), reads streams via `EventFeed.make(...extensions)`
with the store attached directly, and asserts on raw
`SpaceTable`/`SpaceRows` rows plus statement counts. None of that
exists across HTTP. Per case:

| # | Case | Why C (as written) |
|---|---|---|
| 1 | syncs a space in pages: live rows to starting head, then delta of what changed meanwhile (:129) | direct `store.sync` + `hold()` gate between pages; overlapping-write timing cannot be staged over HTTP |
| 2 | snapshot reads no tombstones, last page reports starting head (:195) | recorded-SQL / row-level assertions |
| 3 | syncs each space from its cursor: final values and deletions, else snapshot (:216) | direct store + `follower` client logic over store pages; semantics overlap §3.4 but statements/gates are SUT |
| 4 | cursor below floor ⇒ snapshot, at/above ⇒ delta, after a restart too (:281) | floor manipulation via `SpaceRows.purge` + store restart over shared in-memory DB |
| 5 | delta whose deletions were purged ⇒ snapshot (:319) | purge/floor SQL state is the SUT (MVS has no floor at all) |
| 6 | restarted store resumes revisions/sync from storage alone (:357) | fresh layer graph over preserved DB — process-internal restart, recorded statements |
| 7 | subscription sends changes since cursor once, then live, its spaces only (:381) | `store.listen`/`EventFeed.make` stream, no HTTP/SSE framing |
| 8 | write commits all across spaces at once, each at next revision, then sends each (:415) | `hold()` gate between commit and delivery; send-order asserted inside the graph |
| 9 | writes sharing spaces take locks in one order, crossing writes never wait (:499) | `KeyedMutex` lock-ordering under `Fiber` concurrency — internal scheduling is the SUT |
| 10 | write committed before subscribe read, delivered after ⇒ reaches stream once, in order (:539) | `hold(revision)` gate straddling the subscribe read — unstageable over HTTP |
| 11 | concurrent writes reach a subscribed stream in revision order (:567) | gated concurrent fibers |
| 12 | subscribe catch-ups share one batch: not-fit / all-after / unusable ⇒ resync (:597) | direct `store.subscribe` + `feed` reads; budget accounting asserted per-space internally (behaviour itself is HTTP-visible, harness is not) |
| 13 | sync several spaces in one request: order, one batch of rows, unread once used up (:662) | recorded rows/read-once statement assertions |
| 14 | subscribe needs an open stream; stream leaves store when it closes (:723) | `attach` scope lifecycle inside the graph (HTTP analogue exists — `stream_not_found` — but as written it pokes the registry directly) |
| 15 | re-subscribing a space on same stream replaces subscription (:742) | in-graph stream state; overlapping-subscribe timing |
| 16 | two overlapping subscribes: only the newer sends (:786) | `hold()` gate makes subscribes overlap deterministically — impossible to stage over HTTP |
| 17 | unsubscribe stops events, also mid catch-up, others keep flowing (:837) | mid-catch-up stop requires the delivery gate |
| 18 | client syncs while writes go on, then subscribes, ends with exactly current state (:873) | gated interleaving of sync vs writes inside one graph |
| 19 | tombstone checks on first delete after start, then every 64th (:914) | purge cadence asserted via recorded SQL counts — pure store internals |

Re-expressing the *behaviour* of cases 1–3, 7, 12–14 black-box over
HTTP is possible later (they overlap §3.4–3.5), but that is a rewrite,
not a port, and cases 4–6, 9–11, 15–19 test mechanisms (floor/purge,
lock order, delivery gates, replacement races) that the MVS
intentionally lacks. **Portable unchanged: 0/19.**

### 5.3 Count summary

| File | Class | Cases | HTTP-portable unchanged | Notes |
|---|---|---:|---:|---|
| `space.test.ts` | B | 2 | **2** | 1 fully under in-memory MVS; 1 needs persistence for its restart segment (§6) |
| `space-store.test.ts` | C | 19 | **0** | layer graph + recorded SQL + `Deferred` gates throughout |
| **Total** | | **21** | **2** | |

## 6. Persistence upgrade path (closes the one MVS gap)

Mirror upstream `core/space.ts` in the existing rusqlite `Db`
(`src/storage.rs`), one table:

```sql
CREATE TABLE space(space TEXT, key TEXT, value TEXT NULL, revision INTEGER,
                   PRIMARY KEY(space, key));        -- NULL value = tombstone
CREATE INDEX space_revision_idx ON space(space, revision);
-- meta rows live in the same table under space='' (unnameable by clients):
--   ('', 'epoch', '<uuid>', 0), ('', 'floor:<space>', '<rev>', 0)
```

`write` = one transaction (next revision = `max(revision)+1` per space
inside the txn, so commit order = revision order); epoch read-or-create
at boot; `reset` = upsert new epoch row. Everything in §3 keys off the
same structures, just DB-backed (`live`/`dead` become queries: live =
`value IS NOT NULL`, per-key latest = the row itself, head =
`max(revision)`). Add `floor:<space>` + the upstream purge policy
(keep newest 10 000 tombstones, check on first tombstone-creating
delete after boot then every 64th, `space-store.ts:15-16,82-95`) only
when store cases 4–5/19 are ever targeted — until then floor stays 0
and behaviour matches §3 exactly. This turns case 1 segment B green
and makes epoch/cursors survive real restarts, at the cost of one
table and transactional writes.

## 7. Implementation checklist (next slice, for whoever picks this up)

1. `src/space.rs`: `SpaceStore`, cursor codec, write/sync/subscribe/
   unsubscribe/reset per §3; unit tests from §5.1 segment values
   (heads 1024/1027, delta coalescing, rev-ordered snapshot).
2. `src/main.rs`: `AppState.spaces: Arc<SpaceStore>`; register 5 routes;
   `event_stream` registration + `select!` merge + drop-guard (§3.6).
3. Auth helper: explicit-env-password Basic check shared by the 5 ops
   and `/api/event`; `err_body` extras for `field`/`kind` (§3.6).
4. Shim (upstream tree only, per `docs/upstream-shim.md`): dedicated
   spawn env `OPENCODE_PASSWORD=secret`; for case 1 either persist
   (§6) or keep one process across both boots.
5. Re-run: `space.test.ts` (expect 2/2 with §6, 1/2 + restart-segment
   failure without), plus existing `event_stream` consumers as
   regression (`types` filter, lagged-stream termination).

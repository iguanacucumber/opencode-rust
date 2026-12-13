# R24-7 — `space_store_ignored` audit: paged-sync leg is wire-observable

Scope: docs only (this file, new). No builds/runs (per brief);
expected wire values below are derived by reading code, not executed.
Target: `space_store_ignored` (`tests/official_experimental.rs:2257`),
whose doc comment (`:2244-2255`) and panic body (`:2260-2262`) claim
its first assertion — paged sync of `SpaceStore.BatchSize + 10`
changes (`space-store.test.ts:123-140` in the numbering that comment
cites; **129-193** in the upstream checkout read here) — is
"unreachable over HTTP".

**That claim is wrong for this case.** Every assertion in the
"syncs a space in pages" case (`space-store.test.ts:129-193`) is
observable over `POST /api/experimental/space/{write,sync}` today.
The `LayerNode`/`recordedSql`/`Deferred` harness exists in the file
(`:18-48`), but this case uses none of it load-bearing: no `hold()`
gate, no statement-count assertion, no raw SQL, no `SpaceRows`
call. The sequential `write`/`syncOne` calls between pages map 1:1
onto sequential HTTP POSTs against a fresh server.

## Verdict per assertion group

Upstream case: `space-store.test.ts:129-193` ("syncs a space in
pages: live rows up to the starting head, then a delta of what
changed meanwhile"), helpers `write`/`syncOne`/`syncAll`/
`follower`/`current` at `:66-125`.

| Group | Upstream lines | Assertions | Verdict |
|---|---|---|---|
| G0 harness (`setup`/`boot`/`hold`, `LayerNode.compile(Database/Bus/SpaceStore)`, `recordedSql`, `store.listen` gate) | `:18-48` | Fixture construction only; this case destructures only `{ boot }` (`:131`) and never touches `hold`/`db`/`statements` | **STRUCTURAL as mechanism, inert here** — replaceable by `start_server()`; no assertion depends on it |
| G1 seed write + first snapshot page | `:133-148` | 510 sets (`k0..k509`); first page `[snapshot, 500, 500, "{epoch}.500", "{epoch}.500.510"]` | **FLIP-WIRE** |
| G2 writes between pages | `:150-153` | delete `k0`, set `k1="new"`, set `k505="new"`, delete `k506`, each awaited in turn — no gate, no concurrency | **FLIP-WIRE** (4 sequential write POSTs) |
| G3 second (continuation) snapshot page | `:155-167` | exact page object: 8 entries, `revision:510`, `cursor:"{epoch}.510"`, `next:"{epoch}.510"` | **FLIP-WIRE** |
| G4 third delta page | `:168-180` | exact page object: entries `k1`,`k505`; `deleted:["k0","k506"]`; `revision:514`; no `next` | **FLIP-WIRE** |
| G5 resume-from-cursor loop + `current` | `:182-191` (helpers `:76-125`) | for each of the 3 pages: apply via test-local `follower`, re-`syncAll` from `page.cursor`, assert no `snapshot` page and applied state `== current()`; `k0` absent | **FLIP-WIRE** (`follower`/`syncAll` are client logic in the test, ported as local helpers over wire pages; nothing injected into the SUT) |

So: `space_store_ignored`'s named first-unreachable assertion
flips. The whole upstream *file* does not (see §5), so a future
flip replaces the panic body with an active wire test for this one
case and keeps the excluded-cases note — the same pattern as the
neighbouring `workerd_profile_ignored` (`:2285`).

## 1. Upstream → Rust primitive mapping

`BatchSize = 500` upstream (`packages/server/src/space-store.ts:13`);
Rust constant is `SYNC_ROW_BUDGET = 500` (`src/space.rs:46`), spent
the same way: one shared budget per sync request, in request order
(upstream `space-store.ts:214-224`; Rust `sync_spaces`,
`src/space.rs:508-529`). With a single requested space the budget
is just that page's row limit.

| Upstream (in-process) | HTTP wire equivalent | Rust landing |
|---|---|---|
| `store.write(changes)` (`space-store.ts:184-207` → `core/space.ts:56-80`) | `POST /api/experimental/space/write` `{"changes":[{space,key,value}]}` → `200 {"spaces":[{"space","revision","cursor"}]}` | `space_write` (`src/routes_misc.rs:12291-12314`) → `SpaceStore::write_batch` (`src/space.rs:400-486`). 510 changes ≤ `MAX_CHANGES_PER_WRITE` 1024 (`src/space.rs:42`); value total tiny vs 1 MiB cap |
| `store.sync([{space, cursor?}])`, unwrapped `[0]` by `syncOne` (`:70-73`) | `POST /api/experimental/space/sync` `{"spaces":[{"space":"big","cursor"?}]}` → `200 {"pages":[<page>]}` — port must unwrap `pages[0]` and assert `pages.len()==1` | `space_sync` (`src/routes_misc.rs:12342-12377`) → `sync_spaces` → `build_page` (`src/space.rs:967-978`) |
| `store.epoch` (`space-store.ts:208-210`) | no dedicated route needed: `epoch` field of any sync page (or prefix of any write `cursor`, split at first `.` — epochs are UUIDs, dot-free) | page `epoch` in `SpacePage::to_value` (`src/space.rs:116-152`) |
| `SpaceStore.BatchSize` (500) | literal `500` in the test | matches `SYNC_ROW_BUDGET` |
| `syncAll` follow-`next` loop (`:76-84`) | repeated sync POSTs feeding `page.next` back as `cursor` until absent | — (client side) |
| `follower`/`applyPages`/`current` (`:89-125`) | pure functions over parsed pages (`BTreeMap<String,String>`): delta applies entries+deletions at once; snapshot accumulates held keys and drops unheld keys after the last page | — (client side) |

Routes are registered (`src/routes_misc.rs:13729-13744`, write at
`:13730`, sync at `:13734`). The existing active `space_sse` test
already drives both routes with `http_request_auth(..., AUTH)`
(`tests/official_experimental.rs:2053-2057`); the recipe reuses
that authenticated helper pair, so no auth-surface question arises.

### Why the Rust paging code produces the same pages (read, not run)

- Page 1: no cursor → `build_page` falls to snapshot `since=0,
  until=head_now=510` (`src/space.rs:976`); `snapshot_page`
  (`:915-948`) takes live rows with `0 < rev ≤ 510` in revision
  order (`snapshot_rows`, `:875-889`) — 510 rows, `more=true`,
  taken 500 (`k0..k499`, revs 1..500), so `revision=500`,
  `cursor="{epoch}.500"`, `next="{epoch}.500.510"`
  (continuation form, `:841-843,931`). Upstream: same shape via
  `space-store.ts:142-152` over the live-row SQL
  (`core/src/space.ts:164-167`).
- Page 2: continuation cursor `"{epoch}.500.510"` parses as
  `Continuation{since:500, head:510}` (`src/space.rs:850-864,
  972-973`) → snapshot rows `500 < rev ≤ 510`. After G2, `k505`
  holds rev 513 and `k506` is a tombstone at 514, so both fall
  out of the live `(500,510]` window (Rust keeps latest rev per
  key in `live`/`dead`, `src/space.rs:154-161,423-449`) —
  exactly upstream's behaviour, where the one-row-per-key SQL
  table's rows for those keys now carry revs 513/514. 8 rows,
  `more=false`, `revision=until=510`, and because this is a
  continuation with `head_now=514 > until`, `next="{epoch}.510"`
  (`src/space.rs:934-935`; upstream `space-store.ts:152`).
- Page 3: delta cursor `"{epoch}.510"` → `delta_page`
  (`src/space.rs:950-965`) over `coalesced_rows` (`:893-913`):
  per-key latest change with `rev > 510`, revision-ascending —
  `k0` deleted@511, `k1`@512, `k505`@513, `k506` deleted@514.
  `revision=514`, no `next` (4 rows ≤ budget). The wire delta
  renders `entries` (live rows) and `deleted` (tombstone keys)
  in that revision order (`src/space.rs:134-145`).

Divergences that exist in general but are **not triggered** by
this case: Rust has no tombstone purge/floor (upstream
`SpaceRows.purge`/`floor`, `core/src/space.ts:82-127`), so a
below-floor delta that upstream would snapshot stays a delta in
Rust (`build_page`, `src/space.rs:971-977`). This case never
purges and never syncs from below a floor; all cursors are
server-issued moments earlier. Multi-space budget splitting and
subscribe catch-up are likewise unused here.

## 2. Port recipe (future implementer; not implemented here)

Add/convert one active test in `tests/official_experimental.rs`
(replacing the `space_store_ignored` panic body at `:2258-2263`
and rewriting its doc comment `:2244-2255`). The file is std-only
(`:18-19`), so build payloads with `format!`/joins and assert with
the existing `assert_contains`/`json_string_after` helpers
(`:334-380`) plus two small local extractors (scan `"key":"…"`
pairs for `entries`; scan the `"deleted":[…]` array for
deletions) to feed a ported `follower`/`syncAll` over
`BTreeMap<String,String>`.

Fresh server via `start_server()`; `E` = epoch captured from the
first sync page's `"epoch"`.

0. **Seed** — `POST /api/experimental/space/write` (auth) with 510
   changes: `{"space":"big","key":"k{i}","value":"{i}"}` for
   `i in 0..510`, generated programmatically. Expect `200` and
   `"revision":510` with cursor `"{E}.510"` in `spaces[0]`.
1. **Page 1** — `POST …/space/sync` `{"spaces":[{"space":"big"}]}`.
   Expect exactly one page:
   `type:"snapshot"`, `space:"big"`, `epoch:E`, `revision:500`,
   `entries` = 500 items `k0="0" … k499="499"` in order (upstream
   asserts type/revision/length/cursor/next at `:142-148`; assert
   the exact entry sequence too — it is implied and cheap with a
   generated expected string), `cursor:"{E}.500"`,
   `next:"{E}.500.510"`, no `deleted` field.
2. **Between pages** — four separate sequential write POSTs
   (upstream `:150-153`), each `200`:
   `k0:null` (→511), `k1:"new"` (→512), `k505:"new"` (→513),
   `k506:null` (→514). Assert those revisions in each response —
   upstream does not, but they pin the staging.
3. **Page 2** — sync with `cursor = page1.next`. Expect exactly:
   `type:"snapshot"`, `revision:510`, `cursor:"{E}.510"`,
   `next:"{E}.510"`, `entries` = 8 items in order
   `k500="500", k501="501", k502="502", k503="503", k504="504",
   k507="507", k508="508", k509="509"` (offsets 5,6 excluded —
   rewritten/deleted meanwhile; upstream `:157-167`).
4. **Page 3** — sync with `cursor = page2.next` (`"{E}.510"`).
   Expect exactly `type:"delta"`, `revision:514`,
   `cursor:"{E}.514"`, **no** `next`,
   `entries:[{"key":"k1","value":"new"},{"key":"k505","value":"new"}]`,
   `deleted:["k0","k506"]` (upstream `:169-180`).
5. **Resume loop** (`:182-191`) — compute `current` as upstream
   does: `syncAll` with no cursor from `POST …/sync` (follow
   `next`; here 2 snapshot pages under head 514), applied through
   the ported `follower`. Final map: 508 entries — `k1="new"`,
   `k505="new"`, `k2..k504` and `k507..k509` at original values;
   assert `k0`/`k506` absent. Then for each page `P` in
   `[page1, page2, page3]`: apply `P` to a fresh `follower`,
   `syncAll(P.cursor)`, assert no resumed page has
   `type:"snapshot"`, and applying the resumed pages to a copy of
   the follower state yields `current`. Expected resumed shapes:
   - from `"{E}.500"`: one delta page, `revision:514`, entries in
     revision order `k500,k501,k502,k503,k504,k507,k508,k509`
     (original values), `k1="new"`, `k505="new"`;
     `deleted:["k0","k506"]`.
   - from `"{E}.510"`: the page-3 delta, verbatim.
   - from `"{E}.514"`: one empty delta (`entries:[]`,
     `deleted:[]`, `revision:514`, no `next`).

No `subscribe`/SSE leg is needed: this case never subscribes
(`feed`/`bus` unused after `boot`). The existing `space_sse`
test continues to cover subscribe/catch-up/restart/reset.

## 3. What stays STRUCTURAL

Flipping G1–G5 ports one of 19 upstream cases. The rest of
`space-store.test.ts` stays **STRUCTURAL as written** — direct
`SpaceRows.remove/purge/floor` on the raw DB (`:291-292`,
`:336-342`, `:612-613`, `:917-971`), `recordedSql` statement-count
assertions (`:639`, `:657`, `:689`), `hold()`/`pausedStream`
`Deferred` gates straddling commit/delivery/subscribe
(`:456`, `:506`, `:547`, `:768-784`, `:786-871`), lock-ordering
under `Fiber` concurrency (`:499-537`), and purge-cadence checks
via raw tombstone counts (`:914-973`) have no HTTP surface, and
Rust has no floor/purge/LayerNode/recorded-SQL equivalent to
stage them against (`src/space.rs` tombstones are never purged).
Some of those cases have wire-expressible *behaviour* (e.g. the
BatchSize+1 snapshot at `:195-214`, cursor-kind matrix at
`:216-278`, multi-space one-batch sync at `:662-721` minus its
statement assertion at `:689`) — candidates for later wire
rewrites, but out of scope for this ignored test and not claimed
here: the recipe above is deliberately the single case the
ignored test names.

## 4. Corrections owed elsewhere (not made — docs-only scope)

- `tests/official_experimental.rs:2250-2255,2260-2262` — "first
  assertion … unreachable over HTTP": false for the paged case
  (G1–G5). Its own in-crate unit tests in `src/space.rs` (e.g.
  `write_then_sync_cursor_continuation_snapshot_and_delta`,
  `src/space.rs:1036`) already pin the same paging at unit level,
  but the wire leg exists independently of that.
- `docs/r5-space-notes.md` §5.2 row 1 — "`hold()` gate between
  pages; overlapping-write timing cannot be staged over HTTP":
  the paged case has no gate (`space-store.test.ts:129-193`
  contains no `hold` call); writes between pages are plain
  sequential awaits. Earlier audits repeating "0/19 portable
  unchanged" (`docs/r10-cclass.md:173`, `docs/r19-notrun.md:406`)
  remain true *unchanged* — this recipe is a rewrite onto HTTP,
  not an unchanged port — but the paged case's *assertions* are
  wire-reachable, which those summaries did not credit.
- Line-number drift: the Rust comment cites
  `space-store.test.ts:123-140` for this case; the current
  upstream checkout puts its title at `:129` and its last
  assertion at `:191`. Same case, renumbered by the newer
  `current` helper at `:124-125`.

## 5. Sources

- `tests/official_experimental.rs:2244-2263` (ignored test),
  `:2035-2242` (`space_sse` neighbour), `:334-380` (helpers).
- Upstream (checkout `/tmp/opencode/upstream`):
  `packages/server/test/space-store.test.ts:18-48,66-193`;
  `packages/server/src/space-store.ts:13,114-155,214-224,337-345`;
  `packages/core/src/space.ts:56-80,145-208`;
  `packages/schema/src/space.ts:35` (`MaxChanges=1024`).
- Rust: `src/space.rs:42-46,116-152,400-529,841-978,1036-1080`;
  `src/routes_misc.rs:12291-12377,13729-13744`.

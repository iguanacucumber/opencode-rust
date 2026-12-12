# R8 media / blob storage design (docs only, no src edits)

Scope: backing + routes for `POST/GET /api/experimental/blob`, `GET/PATCH/DELETE
/api/experimental/blob/{blobID}`, `GET /api/experimental/blob/{blobID}/content`,
`GET /api/experimental/media/{hash}`. Message/inbox `media:` ref rewriting
(`experimental.media_blob` externalize/hydrate) is a sibling slice — only its
storage dependencies (`blob_refs`, §3.3) are designed here.

## 0. Sources

| Source | Pins |
|---|---|
| `docs/spec/openapi.json` ops `experimental.blob.{list,create,get,update,remove,content}`, `experimental.media.get`; schemas `Blob.ID/Info/{Image,Video,Audio,File}/Metadata/UpdatePayload/ListResponse/ListCursor`, `MediaHash`, `*ErrorEncoded` | wire shapes, query params, status sets |
| upstream `packages/server/test/media.test.ts` (in `/tmp/opencode/upstream`) | media route: headers/304/400/404, referenced-only, flag-off still serves (`:165-193,262-278,321-339`) |
| upstream `packages/server/test/video-generate.test.ts:81-123,129-171` | blob create/list/patch/delete/content exact asserts (Range/ETag/416, metadata cap) |
| upstream `packages/server/src/handlers/blob.ts`, `handlers/media.ts`, `content-headers.ts` | error mapping, header rules, check ordering |
| upstream `packages/core/src/blob-store.ts` + `blob-store/sql.ts` (catalog), `session/blob.ts` + `session/sql.ts:186-216` (media) | the two-store split (§1), `toInfo` omission rules, cursor anchor |
| `src/routes_misc.rs:103-111,4446-4778,7661-7667` | current handlers (in-memory; §2) |
| `src/storage.rs:730-731,766,1370-1409,1412-1464` | subagent-3 landed `blobs` table + `put_blob/get_blob/delete_blob/list_blob_hashes/sha256_hex` (verified in tree at write time) |
| `docs/r3-generate-notes.md` §3.3-3.4, `tests/official_events.rs:1299-1462` | R3 error slices (already green for missing/malformed cases) |

## 1. Upstream has TWO blob stores — do not conflate

| | Media store (`blob`) | Catalog store (`blob_v2`) |
|---|---|---|
| Row | `{hash PK, mime, bytes, width?, height?, data BLOB, time_created}` (`session/sql.ts:186`) | `{id blob_… PK, session_id?, hash, mime, bytes, name?, width?, height?, duration_ms?, metadata?, time_created, time_updated}` (`blob-store/sql.ts:12`) |
| Bytes | inline in row | file `<data>/blobs/<hash>` (SHA-256 of bytes); rows with same bytes share the file |
| Key | 64-hex SHA-256 (`MediaHash ^[0-9a-f]{64}$`) | `blob_[0-9a-f]{12}[0-9A-Za-z]{14}` |
| Served by | `GET /api/experimental/media/{hash}` — **only if referenced** (`blob_ref` exists) | `GET /api/experimental/blob/{id}` + `/content` — always |
| Refs | `blob_ref(session_id, message_id, hash, seq) PK triple`, FK cascade (`session/sql.ts:198`) | none; `session_id` is a label, no FK (deleting session keeps blob) |
| Write path | `SessionBlob.externalize` on import/prompt when `experimental.media_blob` on for the session location; `save()` is `onConflictDoNothing` (`session/blob.ts:316-352`) | `POST /api/experimental/blob` streams body → temp file → hash → row+rename in one tx (`blob-store.ts:215-282`) |

Consequence for Rust: subagent 3's landed `blobs(hash PK, mime, data, created)`
is exactly the media store (minus `bytes`/`width`/`height`, §3.1). It cannot by
itself back `experimental.blob.*`: two catalog blobs with identical bytes but
different `name`/`sessionID`/`metadata` need two rows keyed by `blob_` id.
Recommended backing (§3): keep landed `blobs` as the shared byte store, add a
catalog table beside it. (Single-table alternative — widen `blobs` with
catalog columns and demote `hash` from PK — breaks the landed hash-keyed API
and media dedupe; not recommended.)

## 2. Current Rust state

- `BLOBS: Mutex<Vec<BlobEntry{info: Value, bytes}>>` (`routes_misc.rs:103-111`)
  — all catalog state RAM-only: lost on restart (video test's restarted-server
  asserts at `video-generate.test.ts:111-114` cannot pass), unbounded growth
  (cf. `docs/REVIEW2.md:81-95`).
- Handlers exist and R3 error slices pass: pattern→400, missing→404
  `BlobNotFoundError{blobID}`, create unknown session→404, PATCH metadata
  cap→400 `field:"metadata"` before lookup, DELETE→204, content
  strong-ETag/Range/304/416. Divergences from upstream are listed in §5.
- `media_get` (`:4761-4778`) is a stub: pattern→400, then always 404
  `FileNotFoundError{path,message}` (correct for missing/unreferenced, wrong
  for stored+referenced). No `media:` refs, no `blob_refs`, no capability
  handling anywhere in `src/` today (grep: only the `media_blob` flag name in
  `config.rs`).
- Handler DB access pattern: `s.engine.db` (`Engine.db: Arc<Db>`,
  `session.rs:229`; used at `routes_misc.rs:130,7052,7543`). Blob handlers
  other than create take no `State` today — add it.

## 3. Storage design (`src/storage.rs`, for the storage owner)

### 3.1 Landed media/byte table — keep, one semantics fix

```sql
CREATE TABLE IF NOT EXISTS blobs (
  hash TEXT PRIMARY KEY, mime TEXT, data BLOB, created INTEGER);
```
(`storage.rs:730-731` in `open()`, `:766` in `in_memory()`.)
API as landed: `put_blob(hash, data, mime)`, `get_blob(hash) -> Option<(Vec<u8>, String /*mime*/)>`,
`delete_blob(hash) -> bool`, `list_blob_hashes()` (created ASC), `sha256_hex(bytes) -> String`
(pure-Rust, vector-tested `storage.rs:2382-2435`).

- `bytes` column: not needed — derive `length(data)` / `data.len()` at call sites
  (`Blob.Info.bytes`, range math). `width`/`height`: only needed by the
  media-ref `describe()` slice (sibling owner); add nullable columns then if at all.
- **`put_blob` is `INSERT OR REPLACE` (`storage.rs:1374-1377`) — flag.** Upstream
  media `save()` is do-nothing-on-conflict: re-storing same bytes must not
  clobber the first row's `mime`/`created`. Hazard: same bytes first stored as
  media (`mime:"text/html"`), later catalog-posted with a claimed
  `Content-Type: application/octet-stream` and no sniff hit → `put_blob`
  rewrites media mime → media route serves wrong type. Options for main:
  (a) change to `INSERT … ON CONFLICT(hash) DO NOTHING` (breaks the landed
  roundtrip assert "re-put replaces" at `storage.rs:2426-2428` — update it), or
  (b) add `put_blob_new` (ignore-if-present) and leave `put_blob` untouched.
  Recommend (b) if other R8 callers already rely on replace; (a) is cleaner
  long-term. Catalog rows carry their own `mime` (§3.2), so catalog content is
  immune either way; exposure is media-route mime only.
- Error mapping: any `Db` error in create → 503
  `ServiceUnavailableError{service:"blob"}` (upstream `handlers/blob.ts:37-38`);
  elsewhere → 500 (upstream dies; untested).

### 3.2 Catalog table (new, storage owner)

```sql
CREATE TABLE IF NOT EXISTS blob_catalog (
  id TEXT PRIMARY KEY,            -- blob_…
  hash TEXT NOT NULL,             -- sha256_hex(bytes); FK-less, indexes below
  session_id TEXT,                -- label only, NO FK (session deletion keeps blob)
  name TEXT,
  metadata_json TEXT,             -- Blob.Metadata object verbatim, NULL = absent
  mime TEXT NOT NULL,             -- detected ?? Content-Type header ?? octet-stream
  bytes INTEGER NOT NULL,
  width INTEGER, height INTEGER,  -- Blob.Size when both non-null (image/video)
  duration_ms INTEGER,           -- Blob.DurationMs (video/audio)
  time_created INTEGER NOT NULL,
  time_updated INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_blob_catalog_session ON blob_catalog(session_id, time_created);
CREATE INDEX IF NOT EXISTS idx_blob_catalog_hash    ON blob_catalog(hash);
```
Add to both `open()` and `in_memory()` schema strings (same pattern as `blobs`).
Name is free (Rust schema is its own: `sessions/messages/inbox_items/events/blobs`);
`blob_catalog` recommended. Methods the handlers need (signatures indicative):

```rust
insert_blob_catalog(row) -> anyhow::Result<()>                       // create
get_blob_catalog(id) -> anyhow::Result<Option<BlobCatalogRow>>      // get/content/patch/delete
list_blob_catalog(session_id: Option<&str>, mime_prefix: Option<&str>,
                  limit: usize, anchor: Option<Anchor>)
    -> anyhow::Result<Vec<BlobCatalogRow>>        // newest-first; anchor paging §4
update_blob_catalog(id, name: Option<Option<String>>, metadata: Option<Option<Value>>)
    -> anyhow::Result<Option<BlobCatalogRow>>     // outer None = field untouched,
                                                  // inner None = clear; bumps time_updated
delete_blob_catalog(id) -> anyhow::Result<Option<String /*hash*/>>  // row gone iff Some
blob_catalog_count_by_hash(hash) -> anyhow::Result<usize>            // delete refcount §4
```
`to_info(row) -> Value` lives in the handler (or storage): build conditionally,
never emit nulls — base `{type,id,mime,bytes,time{created,updated}}` always;
`sessionID/name/metadata` only when non-NULL; `size{width,height}` only
image/video with both non-null; `durationMs` only video/audio non-null;
`type` from mime prefix (`image/`→image, `video/`→video, `audio/`→audio, else
file) per `blob-store.ts:303-306` — **not** from the sniff tuple (claimed
header mime can disagree with extension fallback).

### 3.3 `blob_refs` (new — required for referenced-only media)

```sql
CREATE TABLE IF NOT EXISTS blob_refs (
  session_id TEXT NOT NULL, message_id TEXT NOT NULL,
  hash TEXT NOT NULL, seq INTEGER NOT NULL,
  PRIMARY KEY (session_id, message_id, hash));
CREATE INDEX IF NOT EXISTS idx_blob_refs_hash ON blob_refs(hash);
```
Route check is `EXISTS(SELECT 1 FROM blob_refs WHERE hash=?1)` AND
`get_blob(hash).is_some()` — upstream `SessionBlob.read` (`session/blob.ts:226-244`).
Writers are the externalize paths (import/prompt/inbox — sibling owner):
record ref per (session,message,hash) only for hashes whose blob row exists at
write time (`recordHashes`, `session/blob.ts:416-449`); release on
message/inbox delete, revert, session delete (`:451-503`).

**Rejected alternative: scan `messages.data_json`/`inbox_items.payload_json`
for `media:<hash>`.** Indistinguishable post-hoc from a legit ref, and wrong on
the orphan case: upstream seeds a message naming `media:<orphan>` whose blob
exists but was never recorded → route must 404 and opted-in reads must show the
placeholder (`media.test.ts:219-266`). Scan would serve 200. Until the
externalize writers land, `blob_refs` stays empty and media route correctly
404s everything (same visible behaviour as today's stub for unstored hashes).

## 4. Per-op contract (exact shapes from tests + spec)

All JSON successes are `{"data": …}` (no `location` envelope on these ops).
Errors are bare `{_tag, message, …}` (`types::err_body`). 401
`UnauthorizedError` per spec is the global auth middleware's job — not these
handlers.

`Blob.Info` (spec `additionalProperties:false` per variant): required
`{type,id,mime,bytes,time{created,updated}}`; optional-omitted
`sessionID,name,metadata,size{width,height},durationMs` (§3.2 rules).

| Op | Request (exact) | Success (exact) | Errors (exact, in check order) | Test asserts |
|---|---|---|---|---|
| `experimental.blob.create` `POST /api/experimental/blob` | **Raw bytes body**, `application/octet-stream` (spec `format:binary`, required) — not JSON/multipart. Query: `?name=` display name, `?sessionID=` Session.ID. Request `Content-Type` header = claimed mime. | 200 (not 201) `{"data":<Blob.Info>}`. `mime` = sniffed-from-bytes (first 64 B) ?? header ?? `application/octet-stream`; `type` from final mime prefix; `bytes` = body len; `time.created==updated==now`. Empty body stores a 0-byte blob. | 404 `SessionNotFoundError{sessionID,message:"Session not found: <sid>"}` if `sessionID` given and unknown — **before storing** (absent sid skips check; deleted session's blobs stay listable). 400 `InvalidRequestError{"The upload ended before its body was complete"}` on truncated upload. 503 `ServiceUnavailableError{service:"blob"}` on store failure. | video `:142-152`: unknown sid→404; `?name=clip.mp4&sessionID=` + octet-stream 20 B ftyp body → `data` matches `{type:"video",name:"clip.mp4",sessionID,mime:"video/mp4",bytes:20}` |
| `experimental.blob.list` `GET /api/experimental/blob` | Query `sessionID?`, `mime?` (case-sensitive **prefix**, literal — no LIKE wildcards in value), `limit?` string int (default 50), `cursor?` opaque. | 200 `{"data":[<Blob.Info>…],"cursor":{previous,next}}` — **newest first** (`time_created DESC, id ASC` tiebreak). Cursor anchor = base64url(JSON`{sessionID?,mime?,time,id,direction:"previous"\|"next"}`) carrying the filter: a cursor **overrides** query `sessionID/mime`. Upstream always emits both `previous` and `next` anchors when page non-empty (even single-item/end pages), `{}` when empty. | 400 `InvalidCursorError{message:"Invalid cursor"}` on undecodable cursor. | video `:154-156`: `?sessionID=` list `data` equals `[createdInfo]` **and `typeof cursor.next === "string"`** (single item!) |
| `experimental.blob.get` `GET …/blob/{blobID}` | Path `blobID` must match `^blob_[0-9a-f]{12}[0-9A-Za-z]{14}$`. | 200 `{"data":<Blob.Info>}`. | 400 `InvalidRequestError` (message unpinned upstream; status only asserted) on malformed/traversal id — **never reaches storage**. 404 `BlobNotFoundError{blobID,message:"Blob not found: <id>"}`. | video `:123` (malformed→400); R3 B1/B2 |
| `experimental.blob.update` `PATCH …/blob/{blobID}` | JSON `Blob.UpdatePayload{ name?: string\|null, metadata?: object\|null }` (`additionalProperties:false`). `null` clears the field; absent leaves it. | 200 `{"data":<Blob.Info>}` with `time.updated` bumped (created preserved) — except empty patch `{}` returns current info **unchanged** (no bump). Bytes/mime/size/duration never change. | 400 `InvalidRequestError{message:"metadata must be at most 102400 bytes as JSON",field:"metadata"}` when `JSON.stringify(metadata)` byte length > 102400 (=100·1024) — **before lookup** (oversize on missing id is still 400). 404 `BlobNotFoundError` as get. | video `:157-169`: patch `{metadata:{starred:true}}` → `data` matches `{name:"clip.mp4",metadata:{starred:true}}`; 100 KiB note →400 and stored metadata unchanged |
| `experimental.blob.remove` `DELETE …/blob/{blobID}` | Path id pattern as get. | 204 empty. Catalog row deleted; byte row (`blobs[hash]`) deleted **only if** no other catalog row and no `blob_refs` row names the hash (upstream file-share rule, `blob-store.ts:192-213`). | 400 malformed / 404 missing as get. | video `:117-118`: DELETE→204, content→404 (job-get 404 at `:119` is the video owner's cascade — not this handler's) |
| `experimental.blob.content` `GET …/blob/{blobID}/content` | Path id pattern; headers `Range`, `If-Range`, `If-None-Match`. | 200 full / 206 slice bytes. Headers: `etag:"<blobID>"`, `accept-ranges:bytes`, `cache-control:private, max-age=31536000, immutable`, `content-disposition: attachment` (**bare, always** — handler passes no filename, `handlers/blob.ts:53`), `content-type` = stored mime **except** html/js/xml-ish mimes downgraded to `text/plain; charset=utf-8` (`content-headers.ts:14-16`: `/^(text\/html\|text\/javascript\|application\/(x-)?javascript)\b\|[/+]xml\b/i`), plus `content-security-policy`, `referrer-policy:no-referrer`, `x-content-type-options:nosniff` (via `download()`). `Range bytes=a-b`→206 `content-range: bytes a-b/<len>`; suffix `-n` ok; `If-Range` strong-etag mismatch→200 full; `If-None-Match` (`*` or weak-strip == etag)→304 empty. | 400 malformed / 404 missing (also 404 if catalog row exists but byte row gone). 416 empty + `content-range: bytes */<len>` (keeping the other headers) when range start ≥ len. | video `:86-109`: ct `video/mp4`, `accept-ranges:bytes`, `etag:"<blob>"`, disposition `attachment`, body bytes; `bytes=2-5`→206 `bytes 2-5/20`; `bytes=-3`; `bytes=20-`→416 `bytes */20`; stale If-Range→200; INM→304 empty |
| `experimental.media.get` `GET /api/experimental/media/{hash}` | Path `hash` must match `^[0-9a-f]{64}$` (lowercase). No query/body; capabilities header **not** consulted (raw `Request` in tests). | 200 raw bytes, full body always (**no Range support** upstream). `content-type` = blob mime iff mime ∈ {`image/png`,`image/jpeg`,`image/gif`,`image/webp`}, else `application/octet-stream` (svg/html/text/pdf all octet-stream). Headers: `etag:"<hash>"`, `content-disposition:attachment`, `cache-control:private, max-age=31536000, immutable`, `x-content-type-options:nosniff`, `content-security-policy:default-src 'none'; img-src 'self'; media-src 'self'; sandbox`, `referrer-policy:no-referrer`. `If-None-Match` (`*`/weak-strip match)→304 empty, etag + same headers. Serves regardless of `experimental.media_blob` flag (disabled-server assert `:269-278`). | 400 `InvalidRequestError` (status-only pinned) for `deadbeef`, 64×`A`, 64×`g`. 404 `FileNotFoundError{path:"/api/experimental/media/<hash>",message:"Media blob not found: <hash>"}` — **identical for missing and for stored-but-unreferenced** (no `blob_refs` row). | media `:165-193,263,273,321,331`: png headers+body equal fixture; svg/html→octet-stream; weak INM→304 etag, 0-byte body; three malformed→400; `0`×64→404; orphan (stored, unreferenced)→404; generated-client `experimental.media.get` returns png bytes (`:193`) |

Adjacent media.test asserts **not** owned by these handlers (sibling slice,
listed so storage choices stay compatible): opted-in `message.list` file
parts become `{uri:"media:<sha256>",mime,source,name,bytes}` with no `data`
(`:112-140`), tool file `uri` rewritten to `media:<sha256>` (`:153`),
unavailable placeholder `{data:base64("[media unavailable: gone.png (image/png)]"),mime:"text/plain",source:{type:"inline"},name:"gone.png"}`
for gone **and** orphan refs (`:250-266`), prompt attachment by `media:` ref
rejects unreferenced hash (`:332-339`). These consume `get_blob` +
`blob_refs` + `width/height` meta — the storage contract above suffices.

## 5. Handler changes (implementer checklist; `routes_misc.rs:4446-4778`)

Keep: `valid_blob_id`, `make_blob_id` (satisfies the pattern: 12 lowercase-hex
+ 14 alnum from `types::gen_id`), `blob_not_found`, `blob_malformed`,
`detect_blob_type` (mime part), range/INM machinery in `blob_content`.

1. **Replace `BLOBS`/`lock_blobs`/`BlobEntry` with `s.engine.db` calls** (§3
   methods). `blob_info_of` becomes catalog-row→`Value` (§3.2 omission rules;
   type from mime prefix).
2. **create**: add `HeaderMap`; mime = `detect_mime(bytes, name) ?? header content-type ?? "application/octet-stream"`.
   Header verbatim per upstream (`handlers/blob.ts:34`) — params like
   `; charset=` ride along; note only. Then `hash=sha256_hex(bytes)`,
   `put_blob_new(hash,bytes,mime)`, insert catalog, 200 `{data}`.
   Session-exists check stays first (404 before storing).
3. **list**: newest-first + anchor cursor. Reuse the base64url helpers pattern
   in `session.rs:1837,1855` (private there — duplicate small or hoist).
   Anchor JSON keys exactly `{sessionID?,mime?,time,id,direction}`; filter
   from anchor when cursor present, else from query. Emit both
   `previous`/`next` when page non-empty (video test). Invalid → 400
   `InvalidCursorError{same}`. Today offset/`v1_` cursor + oldest-first +
   missing keys (§2) all change.
4. **patch**: keep oversize-before-lookup and exact message/`field`.
   Add: no-op patch (neither key present) returns current info without
   `time.updated` bump; non-object non-null `metadata` → 400 (schema
   `Blob.Metadata` is a record; today any JSON accepted). Invalid JSON body:
   `body_json` (`:144`) forgives to `{}` → would become no-op 200 where
   upstream schema-400s; acceptable divergence unless main wants strictness.
5. **content**: disposition always bare `attachment` (drop filename branch);
   apply `download()` content-type downgrade (html/js/xml→text/plain);
   keep etag/range/INM. Minor: `If-Range` must be **strong** exact match —
   today `strip_weak` both sides accepts weak If-Range (upstream: whole body) —
   tighten. 416: keep base headers + `content-range`.
6. **delete**: catalog delete → refcount check (§4) before `delete_blob(hash)`.
7. **media_get**: implement §4 success path: `get_blob` + `blob_refs` EXISTS →
   404 `FileNotFoundError` (unchanged body) if either absent; else inline-mime
   rule, full header set, INM→304. Delete the "always 404" comment.
8. All handlers: `Db` error → create: 503 `{service:"blob"}`; others 500.
   Pattern validation stays before any DB touch (traversal id never queried).

## 6. Decisions for main

1. `put_blob` REPLACE→IGNORE (§3.1a) vs new `put_blob_new` (§3.1b), and fix
   the landed replace assert if (a).
2. `blob_refs` ownership: storage owner adds table now; writers land with the
   media_blob externalize slice. Until then media route 404s all hashes —
   correct, but `media_stored_blob_headers_and_304` stays `#[ignore]`d.
3. Catalog table name (`blob_catalog` proposed) — cosmetic, Rust-own schema.
4. Video-job cascade on blob delete (`video-generate.test.ts:119`): video
   owner's record must check blob existence on job-get; catalog DELETE itself
   does not cascade.
5. Upstream media.test seeds raw `bun:sqlite` into `blob`/`session_message`
   (`:221-249,325-329`) — Rust tables are `blobs(hash,mime,data,created)` /
   `messages(id,session_id,data_json,time_created)`, so the upstream file
   cannot seed a Rust DB as-is (class C, `docs/r4-bc-feasibility.md:139`).
   Rust-native equivalents go in `tests/official_events.rs`
   (`media_stored_blob_headers_and_304` un-ignore via `put_blob`+ref seeding
   through `Db` in-process, or HTTP import once externalize lands).

## 7. Verification (implementer's)

- `cargo test --test official_events blob_ media_` — active R3 slices
  (`blob_missing_get_and_content_404_blob_not_found`, `blob_malformed_id_400`,
  `media_missing_blob_404_file_not_found`, `media_invalid_hash_400`,
  `blob_create_unknown_session_404_session_not_found`) must stay green.
- Un-ignore `blob_upload_label_and_metadata_edit` (create→patch→oversize,
  `official_events.rs:1330`) once catalog lands; un-ignore
  `media_stored_blob_headers_and_304` once `blob_refs` seeding exists.
- Restart-persistence spot check: create blob → restart server → get/content
  still 200 (the property the in-memory store lacks).
- No `src/` edits made by this doc (subagent 24/24, docs only).

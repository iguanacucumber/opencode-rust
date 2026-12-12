# R3 fs notes — upstream `fs.test.ts` Range/HEAD/ETag/watch handler spec

Round 3 subagent 10/12. Scope owned: this doc + `#[ignore]`d tests in
`tests/official_config.rs`. Handler owner: subagent 1 (`src/routes_misc.rs`).
No `src/` changes here, no cargo run (memory constraint).

Upstream: `/tmp/opencode/upstream` `packages/server/test/fs.test.ts` (443 lines, 5 tests),
handler `packages/server/src/handlers/fs.ts:20-32,68-108,123-192`,
range parser `packages/server/src/range.ts:4-16`,
download headers `packages/server/src/content-headers.ts:11-33`,
endpoint defs `packages/protocol/src/groups/fs.ts:37-50,101-132`.

Current Rust: only `GET /api/fs/read/{*path}` (`src/routes_misc.rs:351-368`, route `:927`):
confine → `std::fs::read` whole file → `200`, `content-type: application/octet-stream`, nothing else.
No `HEAD` route registration (Axum auto-HEAD strips body, handler still reads file),
no range/conditional logic, no `/api/experimental/fs/watch` route at all.

## 1. Shim run (as instructed)

```bash
# server (existing binary, no rebuild):
OPENCODE_RUST_PORT=14510 OPENCODE_RUST_DB=/tmp/opencode/r3-fs.db \
  OPENCODE_RUST_DIRECTORY=/tmp/opencode/r3-fs/project \
  nice -n 10 ./target/debug/opencode-rust

# from /tmp/opencode/upstream/packages/server:
RUST_TEST_URL=http://127.0.0.1:14510 nice -n 10 bun run ../core/script/test.ts test/fs.test.ts
# log: /tmp/opencode/r3-fs-shim.log
```

Result: **0 pass / 5 fail, 7 expect() calls** (Effect aborts each test at first failure,
so later assertions in each test never execute in the shim). First failure per test:

| # | Test (`fs.test.ts`) | First failing assertion | Expected → Received | Class |
|---|---|---|---|---|
| 1 | browsing/MCP reuse (`:9-79`) | `:45` `result.location.directory` | tmp `…/root/current` → `/tmp/opencode/r3-fs/project` | B/C shim isolation — Rust ignores `location[directory]` (server dir wins), MCP subprocess fixture never runs. Not a Range gap. |
| 2 | Range/conditional/confinement/large (`:81-300`) | `:121` `accept-ranges` on full GET | `"bytes"` → `null` (status 200 at `:120` passed) | **A** |
| 3 | downloads/content headers (`:302-373`) | `:343` `content-type` for `page.html` | `text/plain; charset=utf-8` → `application/octet-stream` (status 200 passed) | **A** |
| 4 | HEAD opens no file / abort closes (`:375-414`) | `:397` HEAD status | `200` → `404` | B first (`large.bin` exists only in upstream tmp, not server dir), then A (see §3) |
| 5 | watch confinement/disabled (`:416-443`) | `:438` `POST ../outside.ts` | `404` → `405` (`allow: GET,HEAD`, from `fallback(get(..))` in `src/main.rs:435`) | **A** — route absent |

Isolation caveat for Tests 2–3: upstream `tmpdirScoped()` files are invisible to the Rust
server, which serves its startup directory. Tests reached header assertions only because the
probe fixture (below) coincidentally contains same-named `clip.mp4` (`0123456789`), `page.html`,
etc. Without that, they'd fail earlier at 404 (as Test 4 did). §3 direct probes remove this
distortion — same assertions, fixture inside server dir.

## 2. Direct probe (fixture = server dir, `curl`-equivalent via python `urllib`)

Fixture `/tmp/opencode/r3-fs/project/`: `clip.mp4="0123456789"`, `empty.bin=""`,
`notes.txt="compressible "*1024`, `large.mp4` 4 MiB+321 pattern `(i*31+(i>>8))&0xff`,
`page.html/logo.svg/feed.xml/app.js/photo.png`, `naïve 100% (1).txt`, `a.ts`,
`nested/`, `escape-link → ../outside` (`secret.txt` outside).

Observed current Rust behaviour, every row:

- `GET clip.mp4` → `200`, `content-type: application/octet-stream`, `content-length: 10`, body correct.
  **Missing:** `accept-ranges`, `etag`, `last-modified`, `cache-control`, `referrer-policy`,
  `content-disposition`, `content-security-policy`, `x-content-type-options`.
- `HEAD clip.mp4` (±`Range: bytes=0-3`) → `200`, empty body, `content-length: 10`,
  `application/octet-stream`. (Axum auto-HEAD: status/length/empty body already match upstream;
  all validator/download headers missing, content-type wrong.)
- Every `Range` (`bytes=0-0,2-5,7-99,6-,-3,-99,10-12,10-,-0,5-2`, on clip; `0-0` on empty;
  large slice `1048593-2097663`) → `200` full body. **Never** `206`/`416`, no `content-range`.
  Malformed ranges also `200` full — accidentally correct outcome, wrong reason.
- Conditional: no `etag`/`last-modified` emitted, and `If-None-Match: *`,
  `If-Modified-Since: <past>`, `If-Range: W/"stale"` all ignored → `200`. Never `304`.
- MIME: `page.html`, `logo.svg`, `feed.xml`, `app.js`, `photo.png`, `clip.mp4`, named txt
  all → `application/octet-stream`. Expected per §4.6.
- `Accept-Encoding: gzip` on `notes.txt` → `200`, correct length/body, no `content-encoding`
  (trivially passes Test 2 §9 today — there is no compression layer in `src/main.rs`; keep it that way for this route).
- Full `large.mp4` body bytes correct (length 4194625). Range slice wrong (full body).
- Confinement: `..%2Foutside%2Fsecret.txt` → `400 InvalidRequestError`;
  `escape-link/secret.txt` → `400`; `nested` (directory) → `400`.
  Upstream expects **`404 FileNotFoundError`** for all three (Test 2 §8, `fs.test.ts:262-271`).
  Missing file → Rust `404 FileNotFoundError` ✓.
- Watch: `POST`/`DELETE /api/experimental/fs/watch` (any path) → `405`, `allow: GET,HEAD`, empty body.

## 3. Handler spec for `routes_misc` owner — `GET|HEAD /api/fs/read/{*path}`

Implement order exactly as upstream `serveFile` (`handlers/fs.ts:123-170`); precedence matters.

### 3.1 Resolve, confine, probe (before any range logic)

- Decode path segment (`decodeURIComponent` upstream, `fs.ts:115-121`); decode failure → 404.
- Resolve against server directory, lexical containment **and** realpath containment
  (symlink escape rejected) — Rust `confine()` already does this; keep.
- Probe existence/kind/size/mtime **without reading bytes** (upstream zero-byte ranged read,
  `core/src/filesystem.ts:182-193`). HEAD must use only this probe (§3.5).
- Errors: missing, escape, symlink-escape, directory, undecodable → **`404`**
  `{"_tag":"FileNotFoundError","path":<path>,"message":"File not found: <path>"}`
  (protocol `groups/fs.ts:40` lists only `FileNotFoundError`+`ServiceUnavailableError` for `fs.read`;
  `errors.ts:130-138` status 404). ⚠ **Decision point:** Rust today returns `400 InvalidRequestError`
  for escape/dir/symlink, and two existing tests assert that (`official_config.rs`
  `fs_write_read_roundtrip_and_confinement` directory case, `fs_read_rejects_symlink_escape`).
  Matching upstream Test 2 §8 requires changing `fs_read` (read only) to 404 and updating those
  two assertions. List/write confinement codes are out of this spec's scope.
- Unavailable environment → `503 ServiceUnavailableError{service:"filesystem",…}` (not reachable locally; ignore).

### 3.2 Validators (computed for every existing file)

From `handlers/fs.ts:128-139` + `core/src/filesystem.ts:188`:

```
etag          = W/"{size:x}-{mtime_ms:x}"        # lowercase hex, weak prefix, quoted
last-modified = mtime.toUTCString()              # e.g. Sat, 12 Dec 2026 16:29:54 GMT
cache-control = private, no-cache, no-transform  # on 200/206/304 only; 416 overrides (§3.4)
```

- `mtime_ms` = milliseconds since epoch; if mtime is `0`/absent → etag suffix `0`, **omit** `last-modified`.
- Fixture check: `clip.mp4` size 10 → `W/"a-…"`; Test 2 regex `^W/"[0-9a-f]+-[0-9a-f]+"$` (`:129`).
- Same etag/last-modified on full, HEAD, 206, and 304 responses for a given file state (Tests 2 §1–3,6).

### 3.3 Conditional requests — before Range (`fs.ts:140-141,172-182`)

304 iff `isNotModified`:

1. If `If-None-Match` present (any value): split on `,`, trim each entry; match if entry is `*`
   or `stripWeak(entry) == stripWeak(etag)`, where `stripWeak` trims and removes leading `W/`
   (case-insensitive). **If-None-Match decides alone**: no match → serve normally even if
   `If-Modified-Since` would match (Test 2 `:232-236`).
2. Else if `If-Modified-Since` present and `last-modified` exists and
   `Date.parse(lastModified) <= Date.parse(ims)` → 304. Unparseable date → `NaN` comparison → false → 200.
   (Test 2 `:211,225-229`: equal → 304, year-2020 → 200.)

304 response: status `304`, **empty body**, headers = validators (§3.2) + all download headers (§3.6);
no `accept-ranges`, no `content-length`, no `content-range`, no `content-encoding`.
Applies to GET and HEAD alike (code path is method-agnostic).

### 3.4 Range — GET only, single range (`range.ts:4-16`, `fs.ts:143-156`)

- HEAD ignores `Range` entirely (Test 2 §2 `:134-139`: 200, full length, `content-range` absent).
- `If-Range` gate first (`fs.ts:144-147,184-188`): absent → allow. If value matches
  `/^\s*(w\/)?"/i` → weak-etag equality as above. Else → date equality
  `Date.parse(ifRange) === Date.parse(lastModified)` (invalid date never equals).
  Mismatch → ignore Range → **200 full** (even if the range would be unsatisfiable; parse never runs).
  Test 2 §7 (`:239-260`): etag / strong-etag / last-modified → 206 `1234`; `W/"stale"`, `"stale"`,
  past date, `not-a-date` → 200 full.
- Parse (`range.ts` verbatim semantics): trim header, regex
  `/^bytes=\s*(\d*)\s*-\s*(\d*)\s*$/i`.
  - No match, or both groups empty → **undefined → 200 full**. This covers all of Test 2 §5 (`:191`):
    `bytes=0-1, 4-5` (multi-range), `items=0-3`, `bytes=`, `bytes=-`, `bytes=abc-def`, `bytes=0-1-2`.
  - Suffix form (`bytes=-N`): `N==0` or `size==0` → unsatisfiable; else
    `start=max(size-N,0)`, `end=size-1`.
  - Explicit form: `end = (second empty ? size-1 : N2)`; `start > end` or `start >= size` →
    unsatisfiable; else `end = min(end, size-1)`.
  - Unsatisfiable → **416**, empty body, headers **only**:
    `accept-ranges: bytes`, `cache-control: private, no-store`, `content-range: bytes */{size}`
    (no etag/last-modified/content-*; Test 2 §4 `:171-187`:
    `10-12`, `10-`, `5-2`, `-0` on size-10; `0-0` on empty → `bytes */0`).
  - Satisfiable → **206**: body = bytes `[start..=end]`, `content-range: bytes {start}-{end}/{size}`,
    `content-length: end-start+1`, plus §3.2 validators + §3.6 download headers + `accept-ranges: bytes`.
    Test 2 §3 table (`:147-152`): `0-0→"0" 0-0/10`, `2-5→"2345"`, `7-99→"789" 7-9/10` (clamped),
    `6-→"6789" 6-9/10`, `-3→"789" 7-9/10`, `-99→full 0-9/10`.

200 (full GET/HEAD): validators + download headers + `accept-ranges: bytes`,
`content-length: {size}`, no `content-range`, no `content-encoding`. Body = whole file (GET) / empty (HEAD).

### 3.5 HEAD and streaming semantics (Test 4, `:375-414`)

- HEAD: metadata probe only — **must not open/read file content** (upstream checks open fds = 0).
  Rust: `fs::metadata` path only; return §3.4-200 headers with empty body.
  Register an explicit `head` handler (or `Method` extractor) so this branch runs;
  today Axum auto-HEAD runs the GET handler, which `std::fs::read`s the whole file — wrong for this test.
- GET: stream only the slice (`seek(start)`, take `length`); aborted download must close the file.
  Whole-file `std::fs::read` passes byte tests but not abort/fd semantics or memory on large files.
  Recommended: `tokio::fs::File` + `Body::stream(ReaderStream…take(len))` (or equivalent in tree).
- Note: Test 4's fd counting inspects `process.pid` of the *test* process — in shim mode that is
  the bun process, so it is vacuous there; it only has teeth in-process upstream. Ported Rust tests (§5) assert headers only.

### 3.6 Download headers — on 200, 206, HEAD-200, and 304 (`content-headers.ts:11-22`)

```
content-disposition: attachment; filename="{fallback}"; filename*=UTF-8''{encoded}
content-security-policy: default-src 'none'; img-src 'self'; media-src 'self'; sandbox
referrer-policy: no-referrer
x-content-type-options: nosniff
```

- `fallback`: basename with every char matching `[^\x20-\x7E]` or `"`, `\`, `%` replaced by `_`.
- `encoded`: `encodeURIComponent(basename)`, then `['()*]` each → `%XX` (uppercase hex of char code).
- Empty basename → bare `attachment` (unreachable for file read; keep for completeness).
- Worked example (Test 3 `:368-371`): `naïve 100% (1).txt` →
  `attachment; filename="na_ve 100_ (1).txt"; filename*=UTF-8''na%C3%AFve%20100%25%20%281%29.txt`.
- `content-type`: `mime = mime-types.lookup(path) || "application/octet-stream"`
  (`util/src/fs-util.ts:226-228`), then if mime matches
  `/^(text\/html|text\/javascript|application\/(x-)?javascript)\b|[/+]xml\b/i`
  → `text/plain; charset=utf-8`, else mime unchanged. Test 3 table (`:331-339`):
  `page.html→text/plain; charset=utf-8`, `logo.svg→text/plain; charset=utf-8` (`image/svg+xml` has `+xml`),
  `feed.xml→text/plain; charset=utf-8`, `app.js→text/plain; charset=utf-8`,
  `photo.png→image/png`, `clip.mp4→video/mp4`.
  Rust needs an extension→mime table at least for these + `txt→text/plain`, unknown/`.bin`→octet-stream.
- Never gzip this route: no `content-encoding` ever (Test 2 §1/§9, `:124,274-278`);
  `no-transform` in cache-control is the upstream guard. If a compression layer is ever added, exclude this route.

### 3.7 Worked header sets (clip.mp4, size 10)

| Case | Status | Key headers |
|---|---|---|
| GET full | 200 | `accept-ranges: bytes`, `content-length: 10`, `content-type: video/mp4`, `etag: W/"a-…"`, `last-modified`, `cache-control: private, no-cache, no-transform`, `referrer-policy: no-referrer`, disposition/CSP/nosniff, body `0123456789` |
| HEAD ±Range | 200 | same as full; no `content-range`; body empty |
| GET satisfiable Range | 206 | full-set + `content-range: bytes s-e/10`, `content-length: e-s+1`, sliced body |
| GET unsatisfiable Range | 416 | only `accept-ranges`, `cache-control: private, no-store`, `content-range: bytes */10`; empty body |
| GET/HEAD conditional hit | 304 | validators + download headers; empty body |

## 4. Watch spec — `POST|DELETE /api/experimental/fs/watch` (currently no route → 405)

Upstream: `handlers/fs.ts:68-108`, defs `groups/fs.ts:101-132`, success = `NoContent` → **204**.

- Payload: JSON `{"path":"<relative path>"}`; `location[directory]` ignored by Rust convention.
- `POST`:
  1. Same confinement/existence probe as read (§3.1): escape/missing → **404 `FileNotFoundError`**
     (Test 5 `:438-439`: `../outside.ts`, `missing.ts` → 404).
  2. Existing confined file: if Rust has no watcher → **503**
     `{"_tag":"ServiceUnavailableError","service":"filewatcher","message":"File watching is disabled"}`
     (upstream `DisabledError` message `core/src/filesystem/file-watch.ts:28-31,60-61`, mapped at `fs.ts:92-94`;
     Test 5 `:440` expects 503). If a real watcher is implemented later → `204` empty, 24h TTL,
     `filesystem.changed` events — behaviour change that would break Test 5 as written; flag before doing it.
- `DELETE`: **204** empty, always (idempotent; no existence check, `fs.ts:98-108`; Test 5 `:441`).
- Malformed/missing `path`: upstream framework 400-ish, untested — Rust `400 InvalidRequestError` acceptable.

## 5. Ported tests added (`tests/official_config.rs`, all `#[ignore]`d)

No cargo run in this round, so tests are `#[ignore="pending: fs range/head"]` until subagent 1 lands §3–4;
then remove `ignore` (and adjust the two confinement-code assertions noted in §3.1 if 404 is adopted).

- `fs_read_range_and_conditionals` — full-200 headers + etag format (Test 2 §1 `:118-131`),
  six satisfiable ranges (§3 `:145-168`), five unsatisfiable (§4 `:171-187`),
  six malformed/multi fallbacks (§5 `:190-200`), INM/IMS 304 set + precedence (§6 `:202-236`),
  If-Range match/mismatch (§7 `:238-260`).
- `fs_read_head_and_download_headers` — HEAD ignores Range (§2 `:133-142`),
  download MIME/disposition/CSP table incl. UTF-8 filename (Test 3 `:321-371`), gzip-no-encoding (§9 `:273-278`).
- `fs_watch_confinement_and_disabled` — `#[ignore="pending: fs watch"]` (Test 5 `:416-443` → §4 above).

Harness note: existing `http_request` has no custom-header support; a header-capable helper
(and JSON-body variant for watch) was added alongside. Binary byte-integrity of the 4 MiB+
slice (Test 2 §10) is **not** ported — harness bodies are `String` (lossy UTF-8); header/length
assertions plus small-slice equality cover the handler contract. HEAD fd-count/abort
semantics (Test 4) likewise not portable black-box; §3.5 is the spec.

## 6. Implementation checklist for subagent 1 (`src/routes_misc.rs`)

1. `fs_read`: take `HeaderMap` + method; `fs::metadata` probe first (size, mtime_ms, is_file).
2. Compute etag/LM (§3.2); 304 check (§3.3) before range.
3. Range parse port of `range.ts` incl. If-Range gate (§3.4) — ~30 lines, pure function, unit-testable.
4. Response builder: status/headers per §3.7 table; `content-range`/`content-length` exact;
   416 header set is the exception (no validators/download headers).
5. MIME table + download-header fn (§3.6) — shared by 200/206/304/HEAD.
6. HEAD: register `.head(…)` (or method branch) → metadata-only, empty body.
   GET: stream slice, drop closes file.
7. Watch routes (§4): POST probe→404 / disabled→503 stub; DELETE→204.
8. Decide §3.1 confinement code (404 vs current 400) and update the two existing Rust assertions if changed.
9. Un-ignore §5 tests; re-run shim `fs.test.ts` — expect Tests 2,3,5 to pass modulo §1 isolation
   (Tests 1,4 remain B/C-bound in shim mode: location directory + fd/MCP fixtures).

# R3 generate / video / blob / media error-shape spec

For: subagent #1 (`src/routes_misc.rs` owner) + main. This Round-3 slice
owns only this doc and the active tests in `tests/official_events.rs`.
`src/providers/mod.rs` is subagent #8's — see the registry hooks in §7.

## 0. Sources and classification

| Upstream file | What it pins |
|---|---|
| `packages/server/test/generate.test.ts` | C via `ServerFetch.make({overrides:[Generate.node.replace(fake)]})`; HTTP slices: text success envelope (L115–132), unknown image/decision models → 404 `ModelNotFoundError` (L81–113), duplicate decision questions → 400 (L110–112) |
| `packages/server/test/video-generate.test.ts` | C via fake `Generate.Service` + `Global` replace; HTTP slices: video create/get lifecycle, blob Range/ETag/304/416, unknown video → 404 (L121), malformed blob id → 400 (L123), blob create unknown session → 404 (L142–143), metadata oversize → 400 (L158–169) |
| `packages/server/test/media.test.ts` | C via raw `bun:sqlite` seeding (L220–249, L324–331); HTTP slices: stored-media headers/304 (L165–193), malformed hash → 400 (L186–189), absent hash → 404 (L190–192), unreferenced blob → 404 (L263) |
| `packages/server/src/handlers/generate.ts` | handler mapping, duplicate check order, `generateError` switch (L87–117) |
| `packages/server/src/handlers/blob.ts`, `handlers/media.ts` | blob/media error mapping and lookup order |
| `packages/protocol/src/groups/generate.ts`, `groups/blob.ts`, `groups/media.ts` | routes, request fields, per-op error unions |
| `packages/protocol/src/errors.ts` | `_tag` → HTTP status (`httpApiStatus`) for every error below |
| `packages/core/src/generate.ts` | resolution order: `missing()` 404 vs 422, no-model 503, provider 502 |

Class-C note: the upstream tests inject a fake `Generate.Service`, so the
*success* paths (real text/image/decisions/video, Range serving, stored
media) are not black-box reachable in Rust today and stay `#[ignore]` in
`official_events.rs`. The slices activated in Round 3 are only the
pre-provider error shapes — schema/param validation, duplicate-name
validation, model-resolution misses, no-model/no-credential, and
absent-blob/media/video lookups — none of which need a provider call or a
fake. They are active tests and are expected **red** until #1 lands the
handlers (probe in §1).

## 1. Current Rust state (verified 2026-12-12, bun probe, port 14512)

Binary `target/debug/opencode-rust`, all provider keys stripped:

| Request | Today | Upstream |
|---|---|---|
| `POST /api/experimental/generate/text {"prompt":"hello"}` | 200 bare `{"text":"","usage":{"inputTokens":0,"outputTokens":0}}` | 503 `ServiceUnavailableError` (no model/key) |
| `POST /api/experimental/generate` (legacy) | 200 same stub | same 503 |
| `POST .../generate/image` unknown model | 200 same stub | 404 `ModelNotFoundError` |
| `POST .../generate/decisions` unknown model | 200 same stub | 404 `ModelNotFoundError` |
| `POST .../generate/decisions` duplicate names | 200 same stub | 400 `InvalidRequestError` |
| `POST .../generate/video` unknown model | 200 same stub | 404 `ModelNotFoundError` |
| `GET .../generate/video/video_<12×0><14×A>` | 200 fallback HTML | 404 `VideoNotFoundError` |
| `GET /api/experimental/media/<64×0>` | 200 fallback HTML | 404 `FileNotFoundError` |
| `GET /api/experimental/media/deadbeef` | 200 fallback HTML | 400 |
| `GET /api/experimental/blob/blob_<26×0>` (+`/content`) | 200 fallback HTML | 404 `BlobNotFoundError` |
| `GET /api/experimental/blob/blob_..%2F..%2Fsecret` | 200 fallback HTML | 400 |
| `POST /api/experimental/blob?sessionID=ses_<26×0>` (raw body) | 200 `{"data":{},"location":{…}}` (`accept_empty`) | 404 `SessionNotFoundError` |

Root cause: `src/routes_misc.rs:843-845,952-959` — one `generate_stub`
returns the bare 200 payload for every generate POST (including the
non-upstream `generate/speech` and `generate/transcription` routes, see
§8); there is no `GET .../generate/video/{id}`, no
`/api/experimental/blob/{id}` route, and no media route at all, so those
fall through to the HTML fallback.

## 2. Routes and request fields

All routes are under `/api/experimental`. Error bodies are the bare
encoded error object (no `data` wrapper): `{"_tag": ..., ...fields}`.

| Method + path | Operation | Request fields | Success (for context) |
|---|---|---|---|
| `POST /api/experimental/generate/text` | `experimental.generate.text` | `prompt` string **required**; `model` optional `Model.Ref` | 200 `{"data":{"text":string}}` |
| `POST /api/experimental/generate` | `experimental.generate.textLegacy` | identical contract (deprecated alias, same handler) | same |
| `POST /api/experimental/generate/image` | `experimental.generate.image` | `model` **required**, `prompt` **required**; optional `images:[{data,mime,name?}]`, `n` int >0, `aspect`, `resolution` | 200 `{"data":{images:[…],…}}` |
| `POST /api/experimental/generate/decisions` | `experimental.generate.decisions` | `model` **required**, `input` array **required** (parts: `{type:"text",text}` \| `{type:"json",value}` \| `{type:"file",data,mime,name?}`), `questions` array **required**, min 1 (predicate/choice/score; names unique) | 200 `{"data":{answers:[…],…}}` |
| `POST /api/experimental/generate/video` | `experimental.generate.video.create` | `model` **required**, `prompt` **required**; optional `start`/`end` `{data,mime,name?}`, `references:[{data,mime,name?}]`, `duration` int >0, `aspect`, `resolution`, `sound` bool | 200 `{"data":{"id":"video_…","status":"running"}}` |
| `GET /api/experimental/generate/video/{id}` | `experimental.generate.video.get` | path `id` must match `^video_[0-9a-f]{12}[0-9A-Za-z]{14}$` | 200 `{"data": <running\|completed\|error job>}` |
| `GET /api/experimental/blob` | `experimental.blob.list` | query `sessionID?`, `mime?` (prefix), `limit?` positive int (default 50), `cursor?` opaque | 200 `{"data":[…],"cursor":{previous?,next?}}` |
| `POST /api/experimental/blob` | `experimental.blob.create` | query `name?`, `sessionID?`; body = **raw bytes** (`application/octet-stream`, not JSON) | 200 `{"data": <Blob.Info>}` |
| `GET /api/experimental/blob/{blobID}` | `experimental.blob.get` | path `blobID` must match `^blob_[0-9a-f]{12}[0-9A-Za-z]{14}$` | 200 `{"data": <Blob.Info>}` |
| `GET /api/experimental/blob/{blobID}/content` | `experimental.blob.content` | same path param; `Range`/`If-Range`/`If-None-Match` headers | 200/206 bytes |
| `PATCH /api/experimental/blob/{blobID}` | `experimental.blob.update` | JSON `{name?: string\|null, metadata?: object\|null}` | 200 `{"data": <Blob.Info>}` |
| `DELETE /api/experimental/blob/{blobID}` | `experimental.blob.remove` | same path param | 204 empty |
| `GET /api/experimental/media/{hash}` | `experimental.media.get` | path `hash` must match `^[0-9a-f]{64}$` (SHA-256 hex, lowercase) | 200 bytes |

`Model.Ref` = `{"providerID": string (required), "id": string (required),
"variant"?: string}`. Payload schemas are `additionalProperties: false`
upstream; whether Rust should reject unknown fields is a separate
decision (`docs/spec-matrix.md` §19) — do not block the error slices on it.

## 3. Error shapes per case

Statuses are from `packages/protocol/src/errors.ts` (`httpApiStatus`).
"Upstream asserts" = checked by the named test; "derived" = handler/core
code or the spec's response list, not asserted upstream — pin only where
the active test says so.

### 3.1 Generate (text / legacy / image / decisions / video.create)

Shared error union per op (`groups/generate.ts:16-24`):
`InvalidRequestError` 400, `ProviderNotFoundError` 404,
`ModelNotFoundError` 404, `UnsupportedModelError` 422,
`ProviderRequestError` 502, `ServiceUnavailableError` 503,
`LocationNotFoundError` 404. Mapping in `handlers/generate.ts:87-117`.

| # | Case (trigger + preconditions) | Status | Body (`_tag` + fields) | Source |
|---|---|---|---|---|
| G1 | text/legacy with **no `model`**, no default/available model and no provider credential (test harness strips all `*_API_KEY`, empty temp config dir) | **503** | `{"_tag":"ServiceUnavailableError","message":"No model specified and no supported model is available"}` (`service` absent) — credential-failure variant: `"Generation credentials are unavailable"` | core `generate.ts:150-151,294-300`; handler L111-115. **Not asserted by upstream server test** (it injects a model), but it is the real no-fake path. Active test `generate_text_no_model_no_key_503_service_unavailable` pins status+tag only. |
| G2 | any generate op with explicit `model:{providerID:"nowhere",id:"nothing"}` — ref exists in **no** catalog type | **404** | `{"_tag":"ModelNotFoundError","providerID":"nowhere","modelID":"nothing","message":"Model not found: nowhere/nothing"}` | upstream test L102–109 asserts image+decisions; core `missing()` L180–184 derives text/video (video L266). Active tests pin image+decisions (upstream), plus text/legacy/video create (derived, same helper). |
| G3 | explicit model exists in catalog but **wrong type** (e.g. a chat model ref passed to image) | **422** | `{"_tag":"UnsupportedModelError","providerID":…,"modelID":…,"capability":"chat"\|"image"\|"decision"\|"video","message":"{p}/{id} is a {other-type} model, not a {type} model"}` | core `missing()` L169–179. Not black-box tested (needs a typed catalog entry); spec for #1's lookup helper. Note capability is `decision`, singular. |
| G4 | decisions with duplicate question `name`s | **400** | `{"_tag":"InvalidRequestError","message":"Decision question names must be unique","field":"questions"}` | handler L46–51; upstream test L110–112 asserts status with an *unknown* model — so the check runs **before** model resolution. Active test pins status+tag+field. |
| G5 | model resolved, provider rejects/fails the call | **502** | `{"_tag":"ProviderRequestError","providerID":…,"reason":"authentication"\|"rate_limit"\|"content_filter"\|"invalid_request"\|"overloaded"\|"provider","message":…,"status"?:int,"retryAfterMs"?:int}` | handler L103–110; core `providerError` L372–389. Needs a live provider — not active-tested. |
| G6 | variant/config/package resolution failures | 400 or 422 | `InvalidRequestError{field:"model"\|"model.variant"}` (config/init/variables/compaction/variant) or `UnsupportedModelError` (package has no API for the capability) | core `resolutionError` L333–354. Not active-tested. |
| G7 | body schema failure (missing `prompt`/`model`, wrong types) | 400 | `InvalidRequestError` (framework encoding) | spec response list. Ordering: schema validation precedes the handler, hence precedes G4. |

Ordering for #1 (generate): schema 400 (G7) → decisions-duplicate 400
(G4) → model resolution miss 404/422 (G2/G3) → no-model/no-credential
503 (G1) → provider call 502 (G5). G1 only applies when `model` is
absent (text/legacy); image/decisions/video require `model` in schema,
so an absent-model request there is G7, never G1.

### 3.2 Video job get

| # | Case | Status | Body | Source |
|---|---|---|---|---|
| V1 | well-formed unknown id `video_` + 12×`0` + 14×`A` | **404** | `{"_tag":"VideoNotFoundError","videoID":<id>,"message":"Video not found: <id>"}` | upstream test L57,L121 asserts status; handler L67–72 + protocol errors derive tag/fields; message from `video-generation.ts:277`. Active test `video_unknown_job_404_video_not_found`. |
| V2 | malformed id (fails `^video_[0-9a-f]{12}[0-9A-Za-z]{14}$`) | 400 | `InvalidRequestError` listed in spec; upstream test does not cover — status-only derived | `groups/generate.ts:88-91` error union `[VideoNotFoundError, LocationNotFoundError]` + spec 400 response. Active test asserts status only. |
| V3 | job whose blobs were all deleted (or finished >24h ago) | 404 | same as V1 | upstream test L116–119 (after blob delete, job get → 404). Covered by the ignored lifecycle test. |

### 3.3 Blob get / content / update / remove / create / list

| # | Case | Status | Body | Source |
|---|---|---|---|---|
| B1 | well-formed absent `blob_` + 26×`0`, on `GET /{id}` and `GET /{id}/content` (also PATCH/DELETE) | **404** | `{"_tag":"BlobNotFoundError","blobID":<id>,"message":"Blob not found: <id>"}` | handler `blob.ts:20-21,45-49`; message `blob-store.ts:91`. Tag asserted in active test (derived from protocol `BlobNotFoundErrorEncoded`); upstream test asserts only the deleted-blob content 404 status (L118). |
| B2 | malformed/traversal id, e.g. `blob_..%2F..%2Fsecret` | **400** | upstream asserts status only (L123, "never reaches the disk"); spec lists 400 `InvalidRequestError` | pattern from `schema/blob-store.ts:10`. Active test asserts status only — do not pin `_tag` without upstream evidence. |
| B3 | `POST /api/experimental/blob?sessionID=ses_<26×0>` (unknown session), raw body | **404** | `{"_tag":"SessionNotFoundError","sessionID":<id>,"message":"Session not found: <id>"}` | upstream test L142–143 asserts status; handler `blob.ts:31-32` + `session-error.ts` derive body. Check runs before storing; absent `sessionID` skips it (deleted session's blobs are kept/listed). Active test `blob_create_unknown_session_404_session_not_found`. |
| B4 | `PATCH /{id}` with `metadata` JSON > 102400 bytes (100 KB) | **400** | `{"_tag":"InvalidRequestError","message":"metadata must be at most 102400 bytes as JSON","field":"metadata"}` | handler `blob.ts:88-95`; `METADATA_LIMIT = 100*1024` (`schema/blob-store.ts:25`). Upstream test L163–169 uses an existing blob (ignored lifecycle test); note the size check precedes the blob lookup in the handler, so oversize-on-missing is also 400 by construction. |
| B5 | `POST` body ends early (client disconnect mid-upload) | 400 | `{"_tag":"InvalidRequestError","message":"The upload ended before its body was complete"}` | handler `blob.ts:36-42`. Not black-box tested. |
| B6 | blob store unavailable on create | 503 | `{"_tag":"ServiceUnavailableError","message":…,"service":"blob"}` | handler `blob.ts:37-38`. Not tested. |
| B7 | `GET /api/experimental/blob?cursor=<garbage>` | 400 | `{"_tag":"InvalidCursorError","message":"Invalid cursor"}` | handler `blob.ts:24-28`; core `blob-store.ts:117`. Spec response list. Not active-tested (cursor format is Rust-internal until list lands). |

Success-path context (ignored tests): create returns
`{"data":<Blob.Info{type,id,sessionID,mime,bytes,name,metadata,time,…}>}` —
type/mime read from the bytes (20-byte MP4 `ftyp` fixture →
`type:"video", mime:"video/mp4", bytes:20`); content serving sends
`etag:"<blobID>"`, `accept-ranges: bytes`, `cache-control: private,
max-age=31536000, immutable`, download disposition; `Range bytes=2-5` →
206 `content-range: bytes 2-5/20`, suffix ranges, `bytes=20-` → 416
`content-range: bytes */20`, stale `If-Range` → 200 full,
`If-None-Match: "<blobID>"` → 304 empty (upstream test L86–109).

### 3.4 Media get

Route: `GET /api/experimental/media/{hash}`, hash pattern
`^[0-9a-f]{64}$` (`groups/media.ts:5`). Handler `handlers/media.ts`
serves only blobs referenced by a stored message/inbox item.

| # | Case | Status | Body | Source |
|---|---|---|---|---|
| M1 | well-formed absent hash `<64×0>` (fresh DB) | **404** | `{"_tag":"FileNotFoundError","path":"/api/experimental/media/<hash>","message":"Media blob not found: <hash>"}` | upstream test L190–192 asserts status; handler L16–18 derives body. Active test pins status+tag+path. |
| M2 | malformed hashes: `deadbeef`, `<64×A>` (uppercase), `<64×g>` | **400** | upstream asserts status only (L186–189); spec lists 400 `InvalidRequestError` | pattern validation. Active test asserts status only. |
| M3 | stored but **unreferenced** hash | 404 | same as M1 | upstream test L262–263 (orphan row → route 404) — needs DB seeding, stays in ignored tests. Fresh-server M1 covers the same code path. |

Success-path context (ignored): referenced blob → 200, inline-image
mimes (`image/png|jpeg|gif|webp`) served as themselves, everything else
`application/octet-stream`; headers `content-disposition: attachment`,
`cache-control: private, max-age=31536000, immutable`, `etag:"<hash>"`,
`x-content-type-options: nosniff`, `content-security-policy:
default-src 'none'; img-src 'self'; media-src 'self'; sandbox`,
`referrer-policy: no-referrer`; weak/`*` `If-None-Match` → 304 empty
(upstream test L166–185).

## 4. Active tests added (Round 3, expected red until #1 lands)

All in `tests/official_events.rs`, harness strips provider keys
(L67–74) and uses an empty temp directory — the G1 precondition holds.
Activated (were `#[ignore]` Class B):

| Test | Pins |
|---|---|
| `generate_text_no_model_no_key_503_service_unavailable` | G1: status 503 + `_tag` |
| `generate_unknown_image_and_decisions_models_404` | G2 image+decisions: 404 + `_tag` + `providerID`/`modelID`/`message` |
| `generate_decisions_duplicate_question_names_400` | G4: 400 + `_tag` + `field:"questions"` + message |
| `media_missing_blob_404_file_not_found` | M1: 404 + `_tag` + `path` |
| `media_invalid_hash_400` | M2: 400 (status only, ×3 shapes) |
| `blob_missing_get_and_content_404_blob_not_found` | B1: 404 + `_tag` + `blobID` + message |
| `blob_malformed_id_400` | B2: 400 (status only) |

New slices:

| Test | Pins |
|---|---|
| `generate_unknown_text_and_video_models_404` | G2 derived: text, legacy alias, video.create → 404 + fields |
| `video_unknown_job_404_video_not_found` | V1 (upstream status; tag/fields derived) + V2 malformed → 400 status |
| `blob_create_unknown_session_404_session_not_found` | B3: 404 + `_tag` + `sessionID` + message |

Still `#[ignore]` (need fake provider / seeded store — Class C):
`generate_text_returns_data_text_envelope` (success envelope),
`video_generate_lifecycle_and_blob_range`, `blob_upload_label_and_metadata_edit`,
`media_stored_blob_headers_and_304`, `media_capability_gated_refs`,
`media_project_flag_serves_only_referenced_blobs`.

## 5. What #1 must implement in `routes_misc.rs`

1. Replace `generate_stub` (L843–845) with real handlers per route —
   shared model-resolution helper (see §7), decisions duplicate check
   first, error envelope `{"_tag":…, …}` with the statuses in §3.
   Success payloads (when real generation lands) are
   `{"data":…}`-wrapped per §2, not the current bare stub body.
2. Add `GET /api/experimental/generate/video/{id}` (pattern check → 400,
   absent job → V1 404 `VideoNotFoundError`).
3. Add blob routes `GET/PATCH/DELETE /api/experimental/blob/{blobID}`
   and `GET …/{blobID}/content` (pattern → B2 400, absent → B1 404;
   update: B4 size check before lookup). Replace the
   `accept_empty` POST on `/api/experimental/blob` with the raw-body
   create + B3 session check (404 before storing).
4. Add `GET /api/experimental/media/{hash}` (pattern → M2 400,
   absent/unreferenced → M1 404 `FileNotFoundError` with `path`).
5. Keep `POST /api/experimental/generate` (legacy) byte-identical to
   `/generate/text` — same contract, same handler upstream.

## 6. Ordering summary (all routes)

1. Path/query/body schema + ID-pattern validation → 400 (G7, B2, M2, V2).
2. Handler pre-checks → 400: decisions duplicate names (G4, before
   model resolution), blob metadata size (B4, before blob lookup),
   blob create unknown session → 404 (B3, before storing).
3. Lookup misses → 404: model (G2, or 422 G3 when wrong type exists),
   video job (V1), blob (B1), media (M1).
4. No model / no credential for text → 503 (G1).
5. Provider/store call → 502 `ProviderRequestError` (G5), 503
   `ServiceUnavailableError{service:"blob"}` (B6).

## 7. Model-resolution hook for #1 (registry owned by #8)

Rust-side equivalents in `src/providers/mod.rs` (do not edit here):
`Registry::model(provider_id, model_id)` matches `id` or `model_id`
across all types; `Registry::filtered_models(&["image"])` filters by
`model_type` (normalized: split/trim/lowercase/dedupe, `normalize_model_types`).
Upstream semantics to reproduce:

- resolve by (providerID, id) in the **requested capability**
  (`chat` for text, `image`, `decision`, `video` — note decisions uses
  type `decision`, route is `decisions`);
- miss → look the ref up in **any** type: found-as-other-type → G3 422,
  not found anywhere → G2 404;
- text with no `model` → configured default / first available chat
  model; "available" must require a live provider credential, else G1
  503. Harness strips `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
  `OPENROUTER_API_KEY`, `XAI_API_KEY`, `GOOGLE_API_KEY`,
  `GEMINI_API_KEY`, `OPENCODE_API_KEY` and uses an empty temp config
  dir, so G1 must fire there even though the fallback catalog
  (`src/catalog.rs`) lists chat models: catalog presence without a
  credentialed provider is the upstream "credentials unavailable" →
  503 path, not a 502 provider call. `build_registry` registers the
  openrouter/go providers `from_env()` regardless — #1/#8 to decide
  the exact availability predicate; the test pins only 503+tag.

## 8. Divergences found in current Rust (flagged, not tested)

- `POST /api/experimental/generate/speech` and
  `POST /api/experimental/generate/transcription`
  (`routes_misc.rs:955-956`) have **no upstream counterpart** — absent
  from `docs/spec/openapi.json` and from `groups/generate.ts`. They
  currently return the 200 stub. No Round-3 test pins them; #1/main
  should remove them or confirm intent. (Upstream has separate voice
  routes, not generate/*.)
- Unmatched `/api/experimental/*` paths return 200 fallback HTML
  today, which masks every missing route above as a fake success.
  The active tests fail on that until the routes exist.

## 9. Verification (this subagent)

- Bun probe against the prebuilt binary on port 14512 (§1) — no cargo
  run, per memory note (parallel subagents share the build).
- `rustfmt --check` parse-check of `tests/official_events.rs` only.
- Main/#1 to run after the handler lands:
  `cargo test --test official_events -- generate_ media_ blob_ video_unknown`
  (the activated tests are expected red before that).

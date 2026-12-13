# R17b video probe: OpenRouter video API vs Rust stub

Date: 2026-12-13. Owner: R17b-5/12. Scope: `docs/r17-video.md` only; no `src/` edits.

## TL;DR

- OpenRouter **does** have a video API. `GET /api/v1/videos/models` returns 200 with 33 models; `POST /api/v1/videos` is a real authenticated endpoint (401 without auth, 402 with this account's key, 404 on wrong paths).
- Correct submit route is `POST /api/v1/videos`, **not** `/videos/generations`. There is no list route at `GET /api/v1/videos` (404).
- A live submit/poll/download could not be completed: this account returns `402 Insufficient credits` before a job is created. Request/response details below are therefore docs-derived where marked.
- Rust `POST /api/experimental/generate/video` is a **pure in-memory stub**: it returns `video_... / running`, never calls OpenRouter, never polls, never downloads, never stores a blob. All 15 polls stayed `running`; blob store and DB blob tables stayed empty.
- Minimum real implementation: submit to `{baseURL}/videos` with Bearer, persist a job, spawn a 2 s poll loop, download `unsigned_urls[]` on `completed`, store bytes with `Db::put_blob` + `Db::put_catalog2`, return `completed` with blob infos, and make `GET` enforce blob survival + 24 h expiry. Details in §4.

## 1. OpenRouter probes

All probes used `Authorization: Bearer $OPENROUTER_API_KEY` unless noted. No key or full URL was printed.

| Probe | Status | Body (truncated) |
|---|---:|---|
| `GET https://openrouter.ai/api/v1/videos/models` (no auth) | **200** | `{"data":[{"id":"black-forest-labs/flux-3-1-video",...,"supported_durations":[5,...20],"pricing_skus":{...}},...]}` — 33 models, 51,916 bytes |
| `GET https://openrouter.ai/api/v1/videos` (Bearer) | **404** | `404 Not Found` (plain text) |
| `POST https://openrouter.ai/api/v1/videos/generations` (Bearer) | **404** | `404 Not Found` (plain text) |
| `POST https://openrouter.ai/api/v1/videos` (Bearer, body below) | **402** | `{"error":{"message":"Insufficient credits. Add more using https://openrouter.ai/settings/credits","code":402,"metadata":{"limit_source":"openrouter_credits",...}}}` |
| `POST https://openrouter.ai/api/v1/videos` (no auth, same body) | **401** | `{"error":{"message":"No cookie auth credentials found","code":401}}` |
| `GET https://openrouter.ai/api/v1/videos/abc123` (Bearer) | **404** | `{"error":{"message":"Job abc123 not found","code":404}}` |

Submit body used for both POSTs:

```json
{"model":"google/gemini-omni-1.1-flash","prompt":"a red square"}
```

### 1.1 What the evidence proves

- The video models catalog is public and live.
- `/api/v1/videos` is a real authenticated submit route: wrong paths are 404, missing auth is 401, and the authenticated well-formed request reaches billing (402).
- `/api/v1/videos/generations` does **not** exist. Do not port an image-style `/generations` path.
- `GET /api/v1/videos` is not a job-list route. The only job read is the absolute `polling_url` returned at submit (and the equivalent `/api/v1/videos/{id}`).
- No submit `202`, job id, poll transition, or download was observed because the account has no video credits. This is a live-provider blocker, not an API-shape blocker.

### 1.2 Selected model: `google/gemini-omni-1.1-flash`

From `GET /api/v1/videos/models`:

| Field | Value |
|---|---|
| `id` | `google/gemini-omni-1.1-flash` |
| `canonical_slug` | `google/gemini-omni-1.1-flash-20260911` |
| `supported_durations` | `[3,4,5,6,7,8,9,10]` |
| `supported_resolutions` | `["720p","1080p","4K","360p"]` |
| `supported_aspect_ratios` | `["16:9","9:16"]` |
| `supported_frame_images` | `["first_frame","last_frame"]` |
| `supported_tasks` | `["generate","edit","extend"]` |
| `generate_audio` | `true` |
| `seed` | `true` |
| `pricing_skus` | `duration_seconds_with_audio` 0.104256, `..._4k` 0.208512, `..._360p` 0.023172, `..._720p` 0.069504 |

Other Rust-catalog video models use the same OR endpoint; the recipe is not Gemini-specific except where noted.

### 1.3 Docs-derived protocol (not live-proven here)

From <https://openrouter.ai/docs/features/video-generation> and the API reference:

- Submit: `POST {base_url}/videos`, JSON body, Bearer auth. Returns **202**:
  ```json
  {"id":"abc123","polling_url":"https://openrouter.ai/api/v1/videos/abc123","status":"pending"}
  ```
- Poll: `GET <polling_url>`, same Bearer auth. Status is one of `pending`, `in_progress`, `completed`, `failed`, `cancelled`, `expired`.
- Completed poll:
  ```json
  {
    "id":"abc123",
    "generation_id":"gen-...",
    "polling_url":"https://openrouter.ai/api/v1/videos/abc123",
    "status":"completed",
    "unsigned_urls":["https://openrouter.ai/api/v1/videos/abc123/content?index=0"],
    "usage":{"cost":0.25,"is_byok":false}
  }
  ```
- Download: `GET <unsigned_urls[i]>` with the same Bearer auth; bytes are returned directly. `urls[]` (if present) are signed, keyless URLs that 302 to storage; do not use them for this server path.
- Supported request fields: `model`, `prompt`, `task`, `duration`, `resolution`, `aspect_ratio`, `size`, `frame_images`, `input_references`, `generate_audio`, `seed`, `callback_url`, `previous_job_id`, `upscale_factor`, `creativity`, `user`, `session_id`, `trace`, `provider`.
- Regional origins allowed by OpenRouter docs: `https://openrouter.ai`, `https://eu.openrouter.ai`, `https://us.openrouter.ai`. Base URL is `.../api/v1`.

## 2. Rust server probe

Environment: `target/debug/opencode-rust`, `OPENCODE_RUST_PORT=15278`, `OPENCODE_RUST_DIRECTORY=/tmp/opencode/r17-video-server`, `OPENROUTER_API_KEY` loaded from `secrets.env`.

### 2.1 Create

```http
POST /api/experimental/generate/video
Content-Type: application/json

{"model":{"providerID":"openrouter","id":"google/gemini-omni-1.1-flash"},"prompt":"a red square"}
```

Response: **200**

```json
{"data":{"id":"video_01a26bf1d8a14gWSSMwQVnLpEJ","status":"running"}}
```

The model resolved from the catalog (`type:"video"`), so this passed `resolve_generate_model(..., "video")` and the generic credential gate.

### 2.2 Poll, every 2 s × 15

| Poll | Status | Body |
|---:|---:|---|
| 1–15 | **200** | `{"data":{"id":"video_01a26bf1d8a14gWSSMwQVnLpEJ","status":"running"}}` |

No transition to `completed` or `error`; no OR job id was returned; no OR request was made by the handler.

### 2.3 Blobs

| Check | Result |
|---|---|
| `GET /api/experimental/blob` | `{"cursor":{},"data":[]}` |
| `sqlite: select count(*) from blobs` | `0` |
| `sqlite: select count(*) from blob_catalog` | `0` |

A clean restart probe was inconclusive because several `opencode-rust` processes were racing for port 15278 (`Address already in use`). Persistence is nevertheless statically process-local: see `static VIDEO_JOBS` in §3.

## 3. Exact gap in `src/routes_misc.rs`

Line refs below are from the tree at probe time (2026-12-13); concurrent edits may shift them.

Current references:

| Item | Location |
|---|---|
| `static VIDEO_JOBS: Mutex<Vec<Value>>` | `routes_misc.rs:4452` |
| `lock_video_jobs()` | `routes_misc.rs:4454-4456` |
| `has_any_credential()` | `routes_misc.rs:4458-4471` |
| `model_ref()` | `routes_misc.rs:4473-4490` |
| `resolve_generate_model()` | `routes_misc.rs:4492-4522` |
| `valid_video_id()` / `make_video_id()` | `routes_misc.rs:4731-4745` |
| `generate_video_create()` | `routes_misc.rs:4747-4770` |
| `generate_video_get()` | `routes_misc.rs:4772-4792` |
| blob helpers (`valid_blob_id`, `make_blob_id`, `blob_create`, `blob_content`) | `routes_misc.rs:4794`, `4802`, `4964`, `5196` |
| Router registration | `routes_misc.rs:12716-12717` |

### 3.1 Create handler gap

`generate_video_create` currently does only:

1. Rejects non-string/missing `prompt` → 400.
2. Parses `model.providerID` + `model.id` → 400.
3. Resolves catalog model and requires `model_type == "video"` → 404/422.
4. Checks that **some** credential env var exists → 503.
5. `make_video_id()`, pushes `{"id": id, "status": "running"}` into the process-local `VIDEO_JOBS`, returns 200.

Missing:

- No request translation. `start`, `end`, `references`, `duration`, `aspect`, `resolution`, `sound` are accepted by the wire schema but completely ignored.
- No provider-specific credential check. Any of nine env keys satisfies the gate; an OR model can pass with only `ANTHROPIC_API_KEY` set, or with an invalid OR key.
- No `POST {baseURL}/videos`. No 202 handling, no `polling_url` capture, no OR error mapping.
- No job persistence: memory `Vec<Value>` only. Lost on restart; unbounded; no timestamps.
- No background poller. Status is immutable.
- No `put_blob` / `put_catalog2` / in-memory blob entry / `add_ref`.
- No provider error path; submit failures cannot produce 502 because submit never happens.

### 3.2 Get handler gap

`generate_video_get` currently validates the id pattern, finds the raw in-memory value, and returns it:

```json
{"data":{"id":"video_...","status":"running"}}
```

Missing:

- No DB read; jobs do not survive restart.
- No status-specific shape (`running` / `completed` with `blobs` / `error` with `error` + `reason`).
- No blob enrichment. A completed job must return `Blob.Info[]`, not blob ids.
- No “none of its blobs remain” → 404 rule.
- No 24 h post-finish expiry.
- No protection against a corrupted/raw stored OR payload.

### 3.3 What already works

- 400 for missing/non-string prompt and missing model ref.
- 404 `ModelNotFoundError` / 422 `UnsupportedModelError` from catalog resolution.
- 400 `InvalidRequestError` for a malformed video id.
- 404 `VideoNotFoundError` for a well-formed unknown id.
- ID generation matches `^video_[0-9a-f]{12}[0-9A-Za-z]{14}$`.
- Create response shape matches `GenerateVideoCreateResponse` (200, `data.id`, `data.status:"running"`).

## 4. Implementation recipe for main

### 4.1 Provider client and endpoint

Use the model's configured base URL and headers; do not hardcode `openrouter.ai` only.

```rust
let base = model.settings.get("baseURL").and_then(|v| v.as_str())
    .filter(|s| !s.is_empty())
    .unwrap_or("https://openrouter.ai/api/v1")
    .trim_end_matches('/')
    .to_string();
```

- Submit: `POST {base}/videos` (not `/videos/generations`).
- Poll: absolute `polling_url` returned by submit.
- Content: absolute `unsigned_urls[i]` returned by the completed poll.
- Auth: `Authorization: Bearer <OPENROUTER_API_KEY>` on all three.
- Echo the model's `headers` (`HTTP-Referer`, `X-Title`) on all three.
- Use `crate::http_client()` (already 600 s) or clone it; set a shorter per-poll timeout (e.g. 30 s) and a longer download timeout.
- Credential gate: require the key for the selected provider. For `openrouter`, `OPENROUTER_API_KEY` (or a configured `model.settings.apiKey` / `Authorization` header, if that path is supported). If absent, keep 503 `ServiceUnavailableError`. Do not let an unrelated provider key satisfy the gate.
- If the model's provider is not one that implements video, return 502 `ProviderRequestError` with `reason:"provider"`; do not create a running job.

Security: validate every URL returned by OpenRouter before requesting it. Accept only `https` (or an explicitly configured test base), a host that is either the configured base host or one of the documented OpenRouter origins (`openrouter.ai`, `eu.openrouter.ai`, `us.openrouter.ai`), and a path under `/api/v1/videos/`. Never send the Bearer token to an arbitrary host from `polling_url` or `unsigned_urls`. For content downloads, disable redirects; `unsigned_urls` returns bytes directly.

### 4.2 Translate the Rust request to OR JSON

| Rust field | OR field | Rule |
|---|---|---|
| `model.id` / `model.modelID` | `model` | OR slug, e.g. `google/gemini-omni-1.1-flash`; use `model.model_id` |
| `prompt` | `prompt` | required by both schemas |
| `duration` | `duration` | integer seconds; omit when absent. Gemini supports 3–10; OR returns 400 listing supported values for bad input |
| `aspect` | `aspect_ratio` | omit when absent or `"auto"`; Gemini supports `16:9`, `9:16` |
| `resolution` | `resolution` | map `"4k"` → `"4K"`; other values pass through (`720p`, `1080p`, `360p`) |
| `sound` | `generate_audio` | boolean; omit when absent |
| `start` | `frame_images[0]` | `{"type":"image_url","image_url":{"url":"data:<mime>;base64,<data>"},"frame_type":"first_frame"}` |
| `end` | `frame_images[1]` | same, `"frame_type":"last_frame"` |
| `references` | `input_references` | images: `{"type":"image_url","image_url":{"url":"data:<mime>;base64,<data>"}}`; videos: `{"type":"video_url","video_url":{"url":"data:<mime>;base64,<data>"}}` only where the model supports video data URLs |

Do not send `task` for a plain generate; OR defaults to generate. Do not send `size` when `resolution`/`aspect_ratio` are used.

Example for the probe request:

```json
{
  "model": "google/gemini-omni-1.1-flash",
  "prompt": "a red square"
}
```

For a full request:

```json
{
  "model": "google/gemini-omni-1.1-flash",
  "prompt": "a red square",
  "duration": 4,
  "resolution": "720p",
  "aspect_ratio": "16:9",
  "generate_audio": false,
  "frame_images": [
    {"type":"image_url","image_url":{"url":"data:image/png;base64,...."},"frame_type":"first_frame"}
  ]
}
```

`Generate.File.data` is raw base64 (OpenAPI pattern is base64, not a data URL), so the server must add `data:{mime};base64,` itself.

Validation before submit:

- `duration`: positive integer (the wire schema only says `>0`).
- `aspect`, `resolution`: non-empty strings; `"auto"` is valid only for `aspect`.
- `sound`: boolean.
- `start`/`end`/`references[i]`: object with string `data` and `mime`; `name` optional.
- Reject bad optional field types with 400 `InvalidRequestError`, before creating a job.

### 4.3 Submit and map errors

```rust
let mut req = client.post(format!("{base}/videos"))
    .bearer_auth(&api_key)
    .header("content-type", "application/json");
req = apply_model_headers(req, &model.headers)?;   // HTTP-Referer, X-Title, ...
let resp = req.json(&body).send().await;
```

`apply_model_headers` converts the `BTreeMap<String, String>` into `HeaderName`/`HeaderValue` pairs (invalid names/values fail the submit as a 502, never panic). Use the same helper for poll and content requests.

- OR success is **202** per docs. Accept any 2xx, then parse top-level `id`, `polling_url`, `status`; treat a 2xx without those fields as a provider failure.
- Validate `polling_url` against the allowed-host/path rule in §4.1; otherwise fail the submit.
- Persist a running job **before** spawning the poller; return the Rust `video_...` id (never expose the OR id as the public id).
- Maintain the public response as `200 {"data":{"id":"video_...","status":"running"}}`.
- For OR 400/401/402/403/404/422/429/5xx, network failure or malformed 202 body: return **502** `ProviderRequestError` with `providerID: model.provider_id`, `reason:"provider"`, and `error.message` (fall back to a status/text summary). Do **not** create a job on submit failure.
- Cap the error body read (e.g. 8 KiB) so a large upstream body cannot be reflected into the API.

### 4.4 Durable job record

Add a table modeled on `automations`/`pty_state`:

```sql
CREATE TABLE IF NOT EXISTS video_jobs (
  id TEXT PRIMARY KEY,
  status TEXT NOT NULL,        -- running | completed | error
  data_json TEXT NOT NULL,
  updated INTEGER NOT NULL
);
```

Add `Db` methods: `put_video_job(&Value)`, `get_video_job(&str)`, `list_video_jobs()`, `delete_video_job(&str)`, following `storage.rs:1852-1905` (automations) for locking/upsert/rowid ordering.

Replace the `VIDEO_JOBS` reads/writes in `generate_video_create`/`generate_video_get` with these accessors. The static can remain only as an optional cache; it must not be the source of truth.

`data_json` should contain only non-secret fields:

```json
{
  "id": "video_...",
  "status": "running",
  "providerID": "openrouter",
  "modelID": "google/gemini-omni-1.1-flash",
  "base_url": "https://openrouter.ai/api/v1",
  "polling_url": "https://openrouter.ai/api/v1/videos/...",
  "prompt": "a red square",
  "blobs": [],
  "error": null,
  "reason": null,
  "time": {"created": 0, "updated": 0, "finished": null}
}
```

Never persist the API key. On resume, read the key from the environment again.

Keep the `status` column and `data_json.status` in one write (same `put_video_job` call); the column exists for cheap startup scans, not as a second state machine.

Cleanup: sweep `completed`/`error` rows older than 24 h (on startup and opportunistically in `GET`) so the table cannot grow without bound. Hiding an expired job does not require deleting its blobs; the blob catalog/bytes have their own lifetime and the surviving-blob rule already handles explicit deletion.

Startup resume:

- After `AppState` is built (`src/main.rs:1979`) and before/after router construction, call `routes_misc::resume_video_jobs(state.clone())`.
- For each `status == "running"` row, validate `polling_url` against `base_url`, then spawn a poller.
- Guard against duplicates with `static ACTIVE_VIDEO_POLLS: Mutex<HashSet<String>>`; insert on spawn, remove on terminal state. This also protects against a second resume/GET racing a live poller.
- If the provider key is gone on resume, transition to `error` / `unknown` with a clear message rather than polling unauthenticated.

### 4.5 Poll loop

```text
spawn:
  deadline = now + 30 min
  loop:
    sleep 2 s
    if now > deadline: finish_error("unknown", "video generation timed out")
    GET polling_url with Bearer + model headers, timeout 30 s
    2xx JSON -> status:
      pending | in_progress -> continue
      completed -> require non-empty unsigned_urls; download each; finish_completed(blob_ids)
      failed    -> finish_error("failed", error message)
      cancelled -> finish_error("cancelled", error message)
      expired   -> finish_error("expired", error message)
      other     -> continue (or error unknown after repeated bad bodies)
    404/401/403 -> retry a few times, then finish_error("unknown"/"failed")
    429/5xx/network -> backoff (2 s -> 5 s, cap 10 s), continue until deadline
```

- Poll every 2 s initially. OR's docs recommend 30 s to avoid load, but this server wants fast client feedback; 2 s with a 10 s cap is acceptable for short jobs. Keep the interval as a constant so it can be tuned.
- Use `finished_at` for the 24 h TTL, not the start time.
- Treat an empty/missing `unsigned_urls` on `completed` as an error, not as a zero-blob completed job.
- Preserve output order; usually one output, but store every `unsigned_urls[i]` in array order.
- Download sequentially, not concurrently, to match the rest of this server's provider calls and avoid burst memory/network.

### 4.6 Download into `put_blob` + catalog

For each `unsigned_urls[i]`:

```rust
let req = client.get(url).bearer_auth(&api_key);
let resp = apply_model_headers(req, &model.headers)?.send().await?;
if !resp.status().is_success() { return Err(...); }

let mime = resp.headers().get(reqwest::header::CONTENT_TYPE)
    .and_then(|v| v.to_str().ok())
    .filter(|s| !s.is_empty())
    .unwrap_or("video/mp4")
    .split(';').next().unwrap_or("video/mp4")
    .trim().to_string();
let bytes = resp.bytes().await?;
```

Then:

```rust
let hash = crate::storage::sha256_hex(&bytes);
if db.get_blob(&hash)?.is_none() {
    db.put_blob(&hash, &bytes, &mime)?;          // content-addressed bytes
}
let blob_id = make_blob_id();                    // blob_<12 hex><14 alnum>
db.put_catalog2(
    &blob_id, &hash, &mime, bytes.len() as i64,
    None,                                        // name
    None,                                        // sessionID (route has none)
    Some("video"),                               // Blob.Info.type
    None,                                        // metadata
)?;
```

Then push an in-memory `BlobEntry` so the first content GET does not round-trip SQLite:

```rust
let info = json!({
    "type": "video",
    "id": blob_id,
    "mime": mime,
    "bytes": bytes.len(),
    "time": {"created": now, "updated": now},
});
lock_blobs().push(BlobEntry { info, bytes, hash });
```

`add_ref` note:

- `Db::add_ref(blob_id, session_id, message_id)` requires both a session and a message id. `/api/experimental/generate/video` has no `sessionID` or `messageID` field and no session context.
- Do **not** call `add_ref` with empty strings or a fabricated job id. The blob is intentionally unreferenced; `blob_content` reads it via the catalog row + `blobs` table, and `delete_blob`/`delete_catalog` already handles zero refs.
- If main later adds optional `sessionID`/`messageID` to the video request (or attaches videos when they are used in a message), validate the session like `blob_create` does, then call `add_ref(&blob_id, session_id, message_id)` at that point. Otherwise leave it out.

Failure handling: if `put_blob` succeeds but `put_catalog2` fails, the bytes are unreferenced; attempt `delete_blob(&hash)` when it was newly inserted and no catalog row names the hash. If any output download fails, mark the whole job `error` (reason `unknown` or `failed` as appropriate); do not return a partial `completed` job, because `Generate.VideoCompleted` requires a non-empty `blobs` array in practice.

Size cap: `bytes()` loads the whole video into RAM, and `Db::put_blob` stores a `Vec<u8>`. Add an explicit cap (e.g. 512 MiB) before/while reading; over-cap becomes an error job, not an OOM. If a streaming implementation is chosen, it still has to materialize bytes for `put_blob` unless the blob API is extended.

### 4.7 Complete / error / get shapes

`finish_completed`:

```json
{"data":{"id":"video_...","status":"completed","blobs":[{"type":"video","id":"blob_...","mime":"video/mp4","bytes":12345,"time":{"created":0,"updated":0}}]}}
```

`finish_error`:

```json
{"data":{"id":"video_...","status":"error","error":"provider message or local reason","reason":"failed"}}
```

`reason` mapping: `failed` → `failed`, `cancelled` → `cancelled`, `expired` → `expired`, local timeout/transport/bad-body/no-output → `unknown`.

`generate_video_get`:

1. Validate id (`valid_video_id`) as today.
2. `db.get_video_job(&id)`; absent → 404 `VideoNotFoundError`.
3. If `time.finished` is set and `now - finished >= 24h` → 404.
4. `running` → `{"id","status":"running"}`.
5. `error` → `{"id","status":"error","error","reason"}`.
6. `completed` → for each id in `blobs`, `db.get_catalog_wire(id)`; run the result through `blob_wire_from_db` (or strip `hash` and the legacy integer `size` yourself), keep surviving rows. If stored `blobs` was non-empty but **none** survive → 404 (covers `DELETE /api/experimental/blob/{id}`). Return `{"id","status":"completed","blobs":[survivors]}`.
7. Do not return the raw persisted JSON or the OR job id.

`get_catalog_wire` returns the catalog row plus `hash` and the legacy integer `size` (see `storage.rs:750-794`); `Blob.Info.size` is an optional `{width,height}` object, not a byte count. Always apply `blob_wire_from_db` before returning the row.

### 4.8 Tests to add

- Pure `build_video_request` unit tests: `4k` normalization, `auto` aspect omission, `sound` → `generate_audio`, `start`/`end` data URLs + frame types, references, optional fields absent.
- Mock OpenRouter (axum test server): 202 submit → `pending` → `in_progress` → `completed` with `unsigned_urls` pointing at a 20-byte MP4 fixture; assert create 200/running, eventual completed + one `blob_...`, `GET /blob/{id}/content` 200 `video/mp4` with ETag/Range, and a restart using the same DB returns the completed job.
- Error paths: submit 402 → 502 with no job row; poll `failed`/`cancelled`/`expired` → `error` + correct `reason`; completed with empty `unsigned_urls` → `error/unknown`; deleted blob → job 404; finished >24 h → 404; SSRF-shaped `polling_url`/`unsigned_urls` rejected without sending the key.
- Live smoke test only when credits exist: current key returns 402, so the live lifecycle remains blocked for this account. The live probe should be treated as optional evidence, not the only test.

## 5. Risks / open decisions

- **Credits:** video jobs hold estimated cost up front. A 402 can happen even with a positive balance if the in-flight budget is exhausted. Surface OR's `error.message`; do not retry blindly.
- **Regional base URLs:** `eu.`/`us.` origins are documented. URL validation must use the configured base, not a hardcoded `openrouter.ai`.
- **Job TTL vs blob lifetime:** OR may expire content; the server's own 24 h job TTL and surviving-blob rule are independent. Download before marking completed, and never defer downloads to GET.
- **Restart:** in-memory `VIDEO_JOBS` cannot satisfy the spec. DB persistence + startup resume is mandatory, not an optimization.
- **Concurrency:** one poller per job; guard with `ACTIVE_VIDEO_POLLS`. Multi-process servers sharing a DB are out of scope unless the poller takes a DB lease.
- **Security:** validate returned URLs and disable redirects for content; never log `polling_url`/`unsigned_urls` with credentials or signed `urls` entries.
- **`add_ref`:** the route has no session/message context. Leaving blobs unreferenced is correct for this endpoint; adding refs requires a request-schema extension, not a fabricated id.

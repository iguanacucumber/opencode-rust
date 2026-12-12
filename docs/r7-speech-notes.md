# R7 speech / transcription wiring spec

For: the `src/routes_misc.rs` owner. Round 7 subagent 21/24 owns only
`src/providers/mod.rs` (appended parsers below) + this doc; no route is
registered here. The handlers described in §3–§4 are the route owner's
to add, reusing the existing generate helpers exactly as
`generate_text_handler` does today.

## 1. What landed in `src/providers/mod.rs`

```rust
pub fn parse_transcription_response(v: &Value) -> Result<String, String>
pub fn parse_speech_request_check(body: &Value) -> Result<(String, String), String>
pub fn parse_embedding_response(v: &Value) -> Result<Vec<f64>, String>
```

Semantics (canonical OpenAI-compatible shapes only; no envelope
guessing):

- **`parse_transcription_response`** — extracts the `text` string
  from a transcription JSON response (`{"text": "...", ...}`, e.g.
  Whisper `verbose_json` payloads; `language`/`segments`/`duration`
  ignored). Empty `text` is `Ok` (silent audio). Missing/non-string
  `text` → `Err("transcription response missing string \`text\` field")`.
  A top-level `error` (string or `{message}` object) →
  `Err("transcription response error: {message}")`.
- **`parse_speech_request_check`** — validates a generate/speech
  body, returning `(model_ref, text)`:
  - `model` as a `Model.Ref` object
    (`{"providerID": ..., "id": ...}`, the shape every other
    generate route takes) **or** a `"provider/model"` string ref;
    both normalize to the `"provider/model"` ref string (first-`/`
    split downstream, so slashed model ids survive). A bare model
    id without provider, an empty side, or a blank side → `Err`.
  - `text` required, must be a string, must not be blank after
    trimming; the returned `text` is the original, untrimmed.
  - Extra fields (`voice`, `response_format`, `speed`, …) are
    ignored by this check; forwarding them is the route owner's job.
  - Exact messages: `"speech request must be a JSON object"`,
    `"model is required"`,
    `"model must be a string \`provider/model\` ref or a Model.Ref object"`,
    `"model.providerID and model.id are required"` (same wording as
    `routes_misc::model_ref`),
    `"model must be in \`provider/model\` form"`,
    `"text is required and must be a string"`,
    `"text must not be empty"`.
- **`parse_embedding_response`** — extracts the **first** `data`
  entry's `embedding` array from an embeddings response
  (`{"data": [{"embedding": [...numbers...]}, ...]}`), positionally
  (no re-sorting by `index`), every element a finite JSON number
  (numeric strings rejected). Missing/non-array `data`, empty
  `data`, missing/non-array/empty `embedding`, or a non-numeric
  element → `Err` (messages pinned in the unit tests). A bare
  top-level array or `{"embedding": [...]}` object is **not**
  accepted — the `data[0].embedding` envelope is required. Top-level
  `error` → `Err("embedding response error: {message}")` (message
  truncated to 512 chars, as elsewhere in this file).

Unit tests (`speech_tests` module, fixtures, no network):
`parse_transcription_response_extracts_text_fixture`,
`parse_transcription_response_rejects_missing_non_string_and_errors`,
`parse_speech_request_check_accepts_model_ref_object_and_string_ref`
(pins object + string normalization, slashed ids, untrimmed text),
`parse_speech_request_check_rejects_malformed_model_and_text`
(all 16 malformed shapes above),
`parse_embedding_response_extracts_first_embedding_fixture`
(first-of-two vectors),
`parse_embedding_response_rejects_missing_data_and_bad_values`.

## 2. Upstream status (verified, do not overclaim)

- `docs/spec/openapi.json` has **no** `/generate/speech`,
  `/generate/transcription`, or embeddings path, and no
  `Generate.Speech*` / transcription / embedding request-response
  schemas. `docs/r3-generate-notes.md` §8 already flagged the old
  Rust stub routes at these paths as having **no upstream
  counterpart**; they were removed in R3. **Re-adding them is a
  Rust-local extension decision (main's call), not upstream parity.**
  This spec exists so that, if main keeps them, their error shapes
  match the upstream generate/text union instead of inventing new
  ones.
- `Model.Type` in the spec enum is
  `chat | decision | image | video | realtime | embedding | transcription`.
  Note: there is **transcription** and **embedding**, but no
  `speech` type — see the capability decision in §3.1.
- Everything below reuses the landed text-route machinery in
  `src/routes_misc.rs`: `model_ref` / `resolve_generate_model`
  (404 `ModelNotFoundError`, 422 `UnsupportedModelError`),
  `generate_unavailable` (503), `has_any_credential` (the 9-key env
  list), and the `run_text_generation` result mapping
  (`GenerateError::NoModel` → 503, `ModelNotFound` → 404,
  `Provider` → 502 `ProviderRequestError{providerID, reason:"provider"}`).

## 3. Proposed routes (route owner)

### 3.1 `POST /api/experimental/generate/speech` (text → audio)

Request: JSON `{model, text, ...}` — `model` as `Model.Ref` or
`"provider/model"` string, `text` non-blank string; provider options
(`voice` etc.) pass through untouched by the landed check.

Handler order (mirrors `generate_text_handler`):

1. `parse_speech_request_check(&body)` → on `Err(msg)`: **400**
   `InvalidRequestError` with `message: msg`
   (`crate::types::invalid_request(msg)`; add `"field"` only if the
   owner splits on message prefix — not recommended). This runs
   **before** model resolution, like decisions' duplicate check.
2. Split the returned ref on the first `/` → `(provider_id, model_id)`.
   **Capability decision for main:** `resolve_generate_model(..,
   "speech")` would 422 every catalog model, because no model type
   `speech` exists (§2). Recommended for this slice: resolve with
   `Registry::model(provider_id, model_id)` (any type) and hand-roll
   the helper's exact 404 body (below) on a miss — keeping speech
   usable with existing catalog entries without inventing a catalog
   type here. If main instead adds speech-typed catalog models,
   switch to `resolve_generate_model(.., "speech")` unchanged.
3. **Credential gate (the no-key shape):**
   `if !has_any_credential() { return generate_unavailable("Generation credentials are unavailable") }`
   → **503** (body in §4). This gate is deliberate and differs from
   the explicit-model text path, where a keyless provider fails
   inside the call → 502: speech/transcription have no default-model
   path, so the 503 fires on any well-formed, resolvable request
   with no key — i.e. "503 like text" (G1 in r3-notes §3.1).
4. Provider speech call (route owner; the provider returns binary
   audio, so no response parser is landed for this direction).
   Failure/timeout → **502** `ProviderRequestError` as in §4.
   Success envelope is **undecided** (binary audio does not fit the
   `{"data": {...}}` JSON pattern cleanly) — propose
   `200 {"data": {"audio": "<base64>", "mime": "audio/mpeg"}}` and
   flag for main; do not block the error slices on it.

### 3.2 `POST /api/experimental/generate/transcription` (audio → text)

Request shape is **not** pinned by a landed parser (only the
response parser landed). Recommended JSON mirror of `Generate.File`:
`{model: Model.Ref, audio: {data: <base64>, mime: string, name?: string}}`.
Validation failures → **400** `InvalidRequestError`
(e.g. `"audio is required"` / `"model is required"`, route owner's
wording), before resolution.

Handler order:

1. Validate `model` + `audio` → 400 (above).
2. `resolve_generate_model(&s, &provider_id, &model_id, "transcription")`
   → 404 / 422 as in §4 (capability `transcription` is a real
   `Model.Type`, unlike speech).
3. Credential gate identical to §3.1 step 3 → **503** when no key.
4. Provider transcription call (owner; multipart upload upstream —
   provider layer's problem, not the handler's). On a JSON response,
   `parse_transcription_response(&value)`:
   - `Ok(text)` → **200** `{"data": {"text": text}}` (same envelope
     as `GenerateTextResponse`).
   - `Err(msg)` → treat as provider failure → **502**
     `ProviderRequestError{providerID, reason:"provider", message: msg}`.

### 3.3 Embeddings

No route in this slice. `parse_embedding_response` is for the future
provider-internal caller (e.g. a session-embedding path): its `Err`
is a provider failure and maps to the same **502** shape with the
call's `providerID`. Do not register a `generate/embeddings` route
without a separate main decision (§2 applies equally).

## 4. Error shapes (exact bodies)

All bodies are the bare encoded error object, no `data` wrapper
(`crate::types::err_body(tag, message, fields)`), statuses per the
generate union in r3-notes §3.1:

| Case | Status | Body |
|---|---|---|
| Speech check / transcription request validation fails | **400** | `{"_tag":"InvalidRequestError","message": <msg from §1 (speech) or validation message>}` |
| Model ref resolves nowhere | **404** | `{"_tag":"ModelNotFoundError","providerID":…,"modelID":…,"message":"Model not found: {providerID}/{modelID}"}` |
| Explicit wrong-type model (transcription; speech only if §3.1 step 2 chooses strict resolution) | **422** | `{"_tag":"UnsupportedModelError","providerID":…,"modelID":…,"capability":"transcription","message":"{p}/{id} is a {other-type} model, not a transcription model"}` |
| **No provider credential** (`has_any_credential()` false) after validation + resolution | **503** | `{"_tag":"ServiceUnavailableError","message":"Generation credentials are unavailable"}` (`service` absent — exactly `generate_unavailable` today) |
| Defensive no-model variant (only reachable if a route later allows an absent model + default lookup, like text) | **503** | `{"_tag":"ServiceUnavailableError","message":"No model specified and no supported model is available"}` |
| Provider call fails / times out / response parser rejects | **502** | `{"_tag":"ProviderRequestError","providerID":…,"reason":"provider","message":…}` (add `"status"`/`"retryAfterMs"` only when the provider layer surfaces them) |

Ordering (all three routes): schema/validation 400 → resolution
404/422 → credential 503 → provider call 502. With all provider keys
stripped and a well-formed body naming a resolvable model, the
observable result is the **503 row** — status 503 + `_tag`
`ServiceUnavailableError`, identical to the text route's G1 slice;
an active test should pin exactly that (status + tag, not message
wording beyond the table above).

## 5. Verification

- No cargo run (parallel-subagent memory note): rustfmt
  parse/format check of `src/providers/mod.rs` only (clean for the
  appended region; pre-existing diffs elsewhere in the file are not
  this slice's).
- Main/route owner to run after wiring:
  `cargo test providers::speech_tests` plus, once the routes land,
  new `official_events` slices for §3.1/§3.2 no-key → 503,
  bad-body → 400, unknown model → 404 (transcription capability
  422 needs a typed catalog entry; success paths stay Class C
  until a fake provider can be injected, as with text in r4-notes §3).

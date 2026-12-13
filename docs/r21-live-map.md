# R21 — live-ignored hermetic coverage map

Round 21, subagent 12 (docs only; no test edits, no builds, no live-key
calls). Scope: every `#[ignore = "needs-live-provider: ..."]` in
`tests/official_*.rs`, what upstream behavior it ports, whether equivalent
hermetic coverage already exists elsewhere, and a concrete flip recipe
(mock shape + effort). Line numbers are HEAD at time of writing.

Effort: **S** = test-only, env/mock wiring, existing assertions verbatim;
**M** = new mock server or test split, no `src/` change expected;
**L** = needs `src/` behavior (new provider leg/seam) or external entitlement.

## Inventory (exact grep)

`grep '#\[ignore = "needs-live-provider:' tests/official_*.rs` → **2 hits,
both in `tests/official_events.rs`**:

| # | Test (`official_events.rs`) | Ignore line | Verdict |
|---|---|---:|---|
| 1 | `generate_text_returns_data_text_envelope` | 1876 | Flippable hermetically, **S**, test-only |
| 2 | `voice_session_transports_and_errors` | 2667 | **Split only**: invalid leg **S**, WebRTC leg **S**, grok-WS + `unavailable` legs **L** (needs `src/`) |
| — | `video_generate_lifecycle_and_blob_range` | — (none) | **Already flipped hermetic in R20; no live ignore remains** |

Ranking (do in this order): **1 generate-text (S) → 2 voice split
(invalid + WebRTC, S each; grok/`unavailable` last, L) → 3 video (done;
doc debt only)**.

---

## 1. `generate_text_returns_data_text_envelope` (`official_events.rs:1875-1889`)

Ignore: `needs-live-provider: set OPENROUTER_API_KEY`. Spawn:
`start_server_with_passthrough(&["OPENROUTER_API_KEY"])`. Body: `POST
/api/experimental/generate/text` with model
`{providerID:"openrouter", id:"meta/muse-ember-1.1:free"}` → asserts 200,
`"data":{"text":"` envelope, non-empty text. Client timeout 35s covers the
handler's 30s provider deadline (`run_text_generation_traced`,
`src/routes_misc.rs:4644-4648`).

### Upstream behavior ported

Upstream `packages/server/test/generate.test.ts` text shape, via
`generate_text_handler` → `run_text_generation` (`packages/core/src/generate.ts`)
→ provider `generate_text`: a real provider call returns
`200 {data:{text}}`. The pinned model is the fallback-catalog OpenRouter
free chat model (`src/catalog.rs:80-100`: `provider_id:"openrouter"`,
`model_type:"chat"`, settings only `{"baseURL": …/api/v1}` — no
`supports_responses` hint, so dispatch is chat-completions,
`src/providers/openrouter.rs:616`). Error-shape siblings are already active
hermetic: no-model/no-key → 503 `ServiceUnavailableError`
(`generate_text_no_model_no_key_503_service_unavailable`, :1898), unknown
text model → 404 `ModelNotFoundError` (:1941). Only the success envelope
is live-gated. Hermetic today it fails at `:1885` (`status == 200`): keyless
OpenRouter `stream_chat` errors → 502 `ProviderRequestError` (handler
mapping `src/routes_misc.rs:4662-4669`; r20-pending §5).

### Equivalent hermetic coverage elsewhere — yes, piecewise (all but the needle)

- **Core logic (unit):** `providers::generate_text` tests with canned
  `FakeProvider` (`src/providers/mod.rs:1168`, no network/credentials):
  delta concatenation + last-usage + system/user assembly (:1277), unknown
  model (:1313), empty ref → `NoModel` (:1334), stream error → `Provider`
  (:1346), malformed-args Err-after-`Done` tolerated (:1361) / without
  `Done` propagates (:1390), other Err-after-`Done` propagates (:1406),
  traced forwarding (:1429).
- **Handler success branch, black-box (active):**
  `request_tracing_propagates_traceparent_active`
  (`tests/official_experimental.rs:1861`) already drives
  `POST /api/experimental/generate/text` through a config-defined
  OpenAI-compatible provider (`providers.mockprov`, mock at :1949 answers
  non-stream JSON `choices[0].message.content:"ok"`, :1989) and asserts
  200 ×3 and trace-header forwarding. The config-provider dispatch it
  needed landed in R18 (`src/providers/config_provider.rs`; unit transports
  e.g. `stream_chat_posts_chat_completions_with_bearer_and_parses_sse`
  :3035, non-stream fallback :3301, Anthropic :3096, Google :3705,
  Azure :3772). Same mock pattern serves the **session prompt loop** in
  `tests/official_session_stream.rs` (`MockProvider` :284/:305, config
  `providers.mock` :56-75) — that file proves config-provider SSE chunk
  assembly for sessions, *not* the generate/text route.
- **The one uncovered bit:** no active test asserts the
  `"data":{"text":"…` envelope needle (experimental test asserts status
  only), and none resolves the *pinned OpenRouter* model through the real
  `OpenRouterProvider` over HTTP. Handler success is
  `Json(json!({"data":{"text":text}}))` (`src/routes_misc.rs:4720`) —
  reached by the experimental test, never needle-asserted.

### Flip recipe — S, test-only, assertions unchanged (mirror the R20 video flip)

1. Spawn an in-test `TcpListener` mock (pattern: `spawn_fake_video_server`,
   `official_events.rs:2061`; or experimental `start_mock_provider`,
   `official_experimental.rs:1949`).
2. Spawn the server with the existing hermetic variant:
   `start_server_with_env(&[("OPENROUTER_BASE_URL", mock_base),
   ("OPENROUTER_API_KEY","test-key")])` (:130-132; overrides applied last,
   :189-192, win over the key strips :159-174). No parent-env read, no
   `src/` change: the registry's OpenRouter provider is built from env at
   spawn (`OpenRouterProvider::from_env`, `src/providers/openrouter.rs:68-77`;
   `build_registry` `src/providers/mod.rs:673`) — the same env seam the
   active video test already relies on (:2159).
3. Keep the request/assertions byte-identical (pinned
   `openrouter/meta/muse-ember-1.1:free`, envelope needle, non-empty text).
4. **Mock shape (the only new work):** answer `POST /chat/completions`
   (default dispatch for this catalog model; request carries
   `"stream":true`, `openrouter.rs:128`) with SSE, e.g.
   `data: {"choices":[{"delta":{"content":"Hello "}}]}` +
   `data: {"choices":[{"delta":{"content":"world"}}]}` frames,
   `Content-Type: text/event-stream`, `Connection: close`. Minimal proven
   shape: unit `stream_chat_posts_to_chat_completions_by_default`
   (`openrouter.rs:1346-1376`, single `data: {choices:[{delta:{content}}]}`
   frame, EOF-terminated). Defensive option: also answer
   `POST /responses` with the Responses-SSE shape (:1295-1299) in case a
   future catalog entry adds `supports_responses`. Assert on the mock side
   (optional): `Authorization: Bearer test-key`, body model/prompt.
5. Drop `#[ignore]`, rewrite the LIVE doc comment as in the video flip
   (:2139-2155), update file header (:47-49).

Fallback (also S, but weaker): copy the experimental config-provider mock
into `official_events.rs` and change the model to `mockprov/mock-1`.
Rejected as primary: it re-pins the model and loses OpenRouter resolution +
`OpenRouterProvider` SSE-parse coverage for zero effort saving.

---

## 2. `voice_session_transports_and_errors` (`official_events.rs:2666-2703`)

Ignore: `gpt-live-1 403 workspace entitlement, org header no-op and id
absent from live catalog (docs/r17-voice.md); grok WS + fake unavailable
503 absent`. Spawn: `start_server_with_passthrough(&["OPENCODE_GO_API_KEY"])`.
Four legs in one test: (a) `gpt-live-1` + webrtc `{sdp:"v=0",dcid:4}` →
200 `"sdp":"answer:gpt-live-1:v=0"`; (b) `grok-voice-3.0` + websocket →
200 `"url":"wss://api.x.ai/v1/realtime?model=grok-voice-3.0"`;
(c) `invalid` model → 400; (d) fake `"unavailable"` model → 503.

### Upstream behavior ported

Upstream `packages/server/test/voice.test.ts` session transports + error
mapping (`handlers/voice.ts`: `InvalidRequestError` 400,
`UnavailableError` 503), against upstream's *fake* Voice service: canned
SDP answer, canned wss URL, `invalid` → 400, `unavailable` (a
catalogued-but-unavailable fake model) → 503. Our catalog shim is static
by design (`voice_models`, `src/routes_misc.rs:70-122` — mirrors the
upstream fake catalog `true,true,false,false`, default `gpt-live-1`;
known divergence documented :74-81) and is pinned by the active
`voice_models_exact_catalog_shape` (`official_events.rs:2633`). The
*session* handler is provider-backed (`voice_session_handler`,
`routes_misc.rs:10799-10851`): allowlist exactly
`{gpt-live-1, grok-voice-3.0}` else 400 `unknown voice model` (:10815);
only `gpt-live-1`+webrtc reaches a provider (:10818-10838); everything
else known falls through to a hard-coded 503 `voice transport unavailable`
(:10842-10850) — **no provider call, no env seam**. Live facts
(`docs/r17-voice.md`, r16 probe): with the Go key, leg (a) reaches
`POST /live/sessions` → 403 `permission_error` "Model access is disabled
for gpt-live-1 in this workspace", org header no-op, exact `gpt-live-1`
absent from the live catalog (only `gpt-live-1.1`, which 402s on balance);
handler collapses any provider error to 503. Leg (d) today → 400
`unknown voice model`, not upstream's fake-service 503.

### Equivalent hermetic coverage elsewhere — partial

- **Catalog (active, black-box):** `voice_models_exact_catalog_shape`
  (:2633) pins the static shim. This is the "voice catalog shim upstream"
  leg — done.
- **Provider leg (unit, hermetic):** `GoProvider` voice tests against
  `spawn_fake_server` (`src/providers/go.rs:3763+`):
  `voice_session_posts_sdp_offer_and_returns_answer_passthrough` (:3073 —
  POST `/openai/v1/live/sessions`, Bearer + org header, body via
  `build_voice_session_body` :760, reply returned verbatim);
  `voice_session_403_surfaces_status_without_leaking_key` (:3100);
  `voice_session_rejects_empty_inputs_and_missing_key_before_request`
  (:3125); URL derivation (`voice_live_sessions_url` :747, localhost
  pass-through asserted :3047).
- **Not covered hermetically:** the HTTP handler itself — allowlist 400,
  `sdp is required` 400 (:10820), `located({"transport": …})` success
  wrapping (:10824-10828), provider-error → 503 mapping (:10829-10837).
  The `invalid` → 400 leg is exercisable today with no key (allowlist
  runs before any provider call) but is locked inside the ignored monolith
  (r20-pending §7 notes it is the only passing leg and was not extracted).

### Flip recipe — split the monolith; do not flip as written

**Leg (c) `invalid` → 400: S, extract as-is.** New active test on plain
`start_server()` (key-stripped is fine — handler rejects before provider).
Test-only.

**Leg (a) WebRTC: S, test-only — the lumped ignore reason overstates this
leg.** There *is* an HTTP fake path without any live entitlement, via an
existing env seam: `GoProvider::from_env` reads `OPENCODE_GO_BASE_URL`
(`go.rs:789`; key from `OPENCODE_API_KEY`/`OPENCODE_GO_API_KEY` :785-788),
and `voice_live_sessions_url` derives
`{inference_root(base) minus trailing /go}/openai/v1/live/sessions`
(:747-751) — a `http://127.0.0.1:{port}/openai/v1` fake base passes through
(:3047-3049). Recipe: spawn a one-shot fake HTTP server (pattern:
`spawn_fake_video_server`, or `spawn_fake_server` in `go.rs:3763+`);
spawn server via `start_server_with_env(&[("OPENCODE_GO_BASE_URL",
"http://127.0.0.1:{port}/openai/v1"), ("OPENCODE_GO_API_KEY","test-key")])`
(harness strips the key names :165-170 but overrides are applied last,
:189-192; `OPENCODE_GO_BASE_URL` is not stripped at all); fake answers
`POST /openai/v1/live/sessions` with
`{"transport":{"type":"webrtc","sdp":"answer:gpt-live-1:v=0"}}`.
Handler extracts `v.transport` and returns it located (:10825-10827);
existing `assert_contains "\"sdp\":\"answer:gpt-live-1:v=0\""` passes
verbatim. Mock-side asserts (optional): Bearer header,
body `session.model == "gpt-live-1"` + `session.voice == "marin"` +
`transport.sdp == "v=0"` (the `dcid` field is unused upstream of the
handler). Caveat to state in the test doc: this proves handler
passthrough/mapping, **not** entitlement — the 403/catalog facts in
`docs/r17-voice.md` remain live-only and must stay documented, not
asserted. This is exactly the unit test at `go.rs:3073` lifted to HTTP.

**Legs (b)+(d) grok-WS and `unavailable`: L — no hermetic path today;
needs `src/` first.** No mock can help: the handler never calls a
provider for websocket transport (:10840-10851) and rejects
`unavailable` at the allowlist (:10815). A fake would require:

1. *grok WS minting* — replace the hard-coded 503 fall-through for
   `grok-voice-3.0`+websocket with transport construction returning
   `{transport:{type:"websocket", url:"wss://api.x.ai/v1/realtime?model=grok-voice-3.0"}}`
   (shape the test asserts), gated on xAI credentials/bases via a new env
   seam (e.g. `XAI_API_KEY` — already stripped by the harness :162 — plus
   an overridable realtime base URL for the fake). Decision needed:
   URL-minting when credentialed (upstream fake-service semantics; no dial)
   vs. real WS handshake/broker (full fidelity, tests need a fake `wss`
   server). URL-minting ⇒ **M**; real dial ⇒ **L**. Either way the
   uncredentialed path must stay 503 `voice transport unavailable`
   (current behavior, keep a hermetic assert for it).
2. *`unavailable` leg* — a known-but-unavailable model mapping to 503
   `ServiceUnavailableError{service:"voice"}` instead of 400. Options:
   handler shim for the literal fake model (test-only smell, mirrors the
   catalog shim's static-fake precedent :74-81), or derive from catalog
   availability (`available:false` entries → 503). The current
   `available:false` grok leg already 503s, but with the wrong body for
   leg (b)'s expectation — do not weaken leg (b) into asserting the 503
   (file header, :9-12: ignored bodies "must not be weakened into fake
   passes").

Recommendation: extract (c)+(a) now (S+S, new active tests), keep
(b)+(d) as a narrowed `#[ignore]` on the remainder citing the missing
WS-minting seam, or implement minting (M) and then flip the whole test.
As written (monolith): **L**.

---

## 3. Video — confirmed already flipped; no action

`video_generate_lifecycle_and_blob_range` (`official_events.rs:2157`) is a
plain `#[test]` — **no `needs-live-provider` ignore remains for video**
(exact grep above returns only the two rows in the table). R20 flipped it
(doc :2139-2155): in-test `FakeVideoServer` (:2050, `spawn_fake_video_server`
:2061) serves `POST /videos → {id,polling_url}`, `GET /poll → completed +
unsigned_urls[0]`, `GET /content →` the 20-byte fixture; server spawned
env-only via `start_server_with_env` (`OPENROUTER_BASE_URL` + dummy key,
:2159), model `openrouter/test/video`. Equivalent unit coverage:
`FakeVideoServer` in `src/routes_misc.rs` tests (:13400,
`spawn_video_server` :13427) — completed/blob/catalog
`video_job_completes_and_stores_blob_catalog_and_job` (:13584), provider
failure `video_job_marks_provider_failure` (:13640), submit-402 →
no job `video_start_failure_creates_no_job` (:13672). Upstream port:
`video-generate.test.ts` lifecycle + blob Range/ETag (blob leg seeded via
`blob_create` in the same test). Remaining live-only surface is real
OpenRouter billing/slug reality (402 path is unit-pinned) — manual smoke
only, by design.

**Doc debt (XS, docs only):** stale pre-flip text still claims video is
live-blocked — `official_events.rs:55-56` header ("job-lifecycle leg stays
blocked"), `docs/r20-live.md:57-59`, `README.md:127`, `docs/PORTING.md:288`.
`docs/r20-pending.md` §6 is the pre-flip recipe (now executed). Fix when
next touching those files; do not re-ignore the test.

---

## Summary

| Test | Hermetic equivalent today | Flip | Effort |
|---|---|---|---|
| `generate_text_returns_data_text_envelope` | Core `generate_text` unit tests (`mod.rs:1277+`); config-provider black-box 200s (`official_experimental.rs:1861`); session-stream mocks (different route). Envelope needle + pinned-OpenRouter HTTP path uncovered. | Mock OpenRouter SSE at `OPENROUTER_BASE_URL` + dummy key, assertions verbatim | **S** |
| `voice_session_transports_and_errors` (c) invalid→400 | None active (handler allowlist only) | Extract leg on `start_server()` | **S** |
| ″ (a) gpt-live-1 WebRTC | `GoProvider` unit fake-server tests (`go.rs:3073+`); catalog shim active (:2633) | Fake `POST /openai/v1/live/sessions` via `OPENCODE_GO_BASE_URL` + dummy key | **S** |
| ″ (b) grok WS URL, (d) `unavailable`→503 | None; handler 503s/400s by construction | Needs WS URL-minting seam (+ fake-wss if dialing) and unavailable-model mapping in handler | **L** (M if mint-only) |
| `video_generate_lifecycle_and_blob_range` | Itself (active, R20) + `routes_misc` unit `FakeVideoServer` ×3 | None — fix stale doc mentions | **XS docs** |

# R93 — Dynamic models.dev voice catalog

Date: 2026-12-16. Base commit `0c136e7`.

## Changes

- **Bundled/parsed voice snapshot** (`src/catalog.rs`):
  `VoiceInfo { id, name, api, releaseDate }` + `VoiceCatalog` grouped by
  provider. `bundled_voices()` embeds the 11 v2.5.1 snapshot voices for
  `openai` (gpt-realtime-1.5, gpt-live-1.1, gpt-realtime-2.1,
  gpt-realtime-2.1-mini), `xai` (grok-voice-3.0), `google`
  (gemini-3.8-live, gemini-3.8-live-extended-thinking, gemini-4-live,
  gemini-3.1-flash-live-preview) and `opencode` (gpt-live-1,
  gpt-live-1.1), preserving raw snapshot order for release-date ties.
  The streaming models.dev parser (`parse_models_dev_payload`) collects
  these providers' `type:"realtime"`, non-deprecated, audio-output,
  tools-supported models in the same pass as the two chat providers,
  preserving the first `api` key in document order (no
  `serde_json::Value` key sorting).
- **Persistence/refresh** (`src/catalog.rs`, `src/main.rs`):
  successful live refreshes replace the process-wide voice catalog and
  atomically persist `$XDG_CACHE_HOME/opencode-rust/voices.json`; startup
  loads a valid cached catalog over the bundled default (workerd profile
  keeps the bundled snapshot without cache/network); malformed/missing
  caches fall back to bundled. Non-voice providers and empty voices are
  filtered on load/save.
- **Engine catalog derivation** (`src/routes_misc.rs`):
  `GET /api/experimental/voice/models` now mirrors upstream
  `voice.ts::offered()/models()`: the four `Realtime.engines` order
  (`openai-live` live/webrtc, `openai-realtime` realtime/webrtc+websocket,
  `xai-realtime` realtime/websocket, `gemini-live`
  bidi-generate-content/websocket). Unconnected engines list snapshot
  voices sorted by `releaseDate` desc, all unavailable; connected engines
  list enabled realtime registry/config models matching catalog voice
  ids, sorted newest first, with config overrides (disable/name)
  applied. `openai-live` falls back to the hosted `opencode` connection
  (provider switches to `opencode`, listing both GPT-Live voices).
  `default` is the first available model, omitted when none.

## Tests

- `src/catalog.rs` voice unit tests: bundled snapshot provider/order
  checks (11 voices, deprecated openai gpt-live-1 absent, opencode both),
  streaming payload model+voice extraction/filtering, first `api` key
  document order (raw JSON), non-object payloads, cache roundtrip/path
  and filtering.
- `tests/official_events.rs`: `voice_models_exact_catalog_shape` updated
  to the 9 keyless snapshot entries/order; availability test updated for
  OpenAI (gpt-live-1.1 default, three realtime voices), xAI, Google
  (gemini-4-live default), hosted OpenCode fallback (gpt-live-1.1
  default, both hosted voices provider `opencode`), stored xAI key; new
  `voice_models_connected_config_overrides_snapshot_voices` covers
  config enabled:false and name override while connected; fake override
  native restore needle updated to gpt-live-1.1.

## Remaining

- Voice session dispatch still allowlists `gpt-live-1`/`grok-voice-3.0`
  rather than dispatching every offered engine model (openai-live hosted
  alias/URL, openai-realtime mint/webrtc, Gemini websocket auth token);
  follow-up once endpoint catalog parity settles.

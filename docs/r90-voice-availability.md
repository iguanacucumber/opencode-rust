# R90 — Voice catalog credential-derived availability

Date: 2026-12-16. Base commit `7e37c9e` (+ R89 parallel runner).

Upstream core `voice.ts` `models()` derives each entry's `available`
from whether the engine's provider has a connection — active stored
credential first, then non-empty env vars; `openai-live` additionally
falls back to the hosted OpenCode Console connection (key or OAuth
sign-in), which then becomes the entry's `provider`. `default` is the
first available model and is omitted when none is available. Rust
previously returned the `voice.test.ts` fake-service catalog verbatim
(`true,true,false,false`, default `gpt-live-1`) regardless of
credentials.

## Changes (`src/routes_misc.rs`, `voice_models`)

- `voice_stored_connection`: active stored credential of type `key`
  (OAuth only where allowed) with a usable secret, via
  `active_credential_entry` + `credential_entry_secret`.
- `voice_env_connection`: non-empty env vars per provider —
  `OPENAI_API_KEY`, `XAI_API_KEY`,
  `GOOGLE_API_KEY`/`GOOGLE_GENERATIVE_AI_API_KEY`/`GEMINI_API_KEY`,
  `OPENCODE_API_KEY` (hosted).
- Entries (unchanged four): `gpt-live-1` available on OpenAI or hosted
  connection, with `provider` switching to `opencode` on the hosted
  fallback; `gpt-realtime-2.1` on OpenAI; `grok-voice-3.0` on xAI;
  `gemini-3.8-live` on Google. `default` = first available, omitted
  when none. Fake-service override seam unchanged.

Remaining divergence (documented): the entry list itself is still the
static four-entry pin, not the models.dev snapshot-derived voice list
(upstream lists every non-deprecated realtime model with audio output,
tool support and matching engine API, newest first — e.g.
`gpt-live-1.1`, `gpt-realtime-2.1-mini`, `gemini-4-live`); session
dispatch for models beyond `gpt-live-1`/`grok-voice-3.0` also remains
as before.

## Tests (`tests/official_events.rs`)

- `voice_models_exact_catalog_shape` updated: key-stripped server →
  all four entries present, all unavailable, no `default`.
- `voice_models_availability_from_credentials`: per-provider env cases
  (OpenAI → both OpenAI entries + default `gpt-live-1`, provider
  `openai`; xAI → only grok + default grok; `GEMINI_API_KEY` → only
  gemini + default gemini; `OPENCODE_API_KEY` → gpt-live available
  with provider `opencode`, realtime unavailable) plus a stored `xai`
  key credential case (grok available, secret never in body).

## Verification

- Targeted: `voice_` tests in `official_events` **9 passed / 1 ignored**
  at 8 jobs (first run caught a test-helper segment bug — sorted keys
  put `available` before `model` — fixed and green).
- Full suite (R91 run, `/tmp/opencode/test-parallel.9zSFDQ`): 1872 passed /
  0 failed / 5 ignored; `official_events` 70 passed / 2 ignored. Upstream
  runner fixtures were wiped from `/tmp` by the host restart; not re-run.

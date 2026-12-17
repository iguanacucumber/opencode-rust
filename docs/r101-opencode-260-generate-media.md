# R101 — OpenCode 2.6.0 speech and transcription generate routes

Date: 2026-12-17. Base commit `30eaf12` (R100 + bot docs). Upstream source of
truth: `anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`.

## Changes

- **Generate media endpoints (`src/routes_misc.rs`, `src/routes_misc/media.rs`)**:
  - Added `POST /api/experimental/generate/transcription` and
    `POST /api/experimental/generate/speech`.
  - Transcription validates `audio.data` (strict standard base64), `audio.mime`,
    optional `language`/`prompt`/`timestamps`, resolves the `transcription`
    model type (404 `ModelNotFoundError`, 422 `UnsupportedModelError`), enforces
    model timestamp/diarization capabilities and upload extension mapping, and
    returns `{data:{text,language,duration,segments?,words?,tokens?,native?}}`.
    Timings are emitted only when requested, in upstream `startSeconds` /
    `endSeconds` shape, with language lowercased and integer-valued numbers kept
    as JSON integers.
  - Speech validates non-empty `text`, optional `voice`/`format`/`speed`/
    `language`/`instructions`, resolves the `speech` model type, validates
    provider format support (OpenAI/OpenCode vs xAI sets), calls the provider,
    and returns raw audio with the format's media type (default `audio/mpeg`)
    and `cache-control: no-store`.
- **Provider media dispatch (`src/types.rs`, `src/providers/mod.rs`,
  `src/providers/config_provider.rs`, `src/providers/go.rs`)**:
  - Extended `Provider` with default `transcribe`/`speech` hooks and added
    normalized transcription/speech input/output types.
  - Config providers now POST OpenAI-compatible multipart transcription
    (`/audio/transcriptions`) and JSON speech (`/audio/speech`) using configured
    base URL, auth/headers, timeout, and retry policy; Go providers use their
    rooted `/openai/v1/audio/*` endpoints with the same payload helpers.
  - Shared helpers implement upstream transcription multipart construction
    (`audio.<ext>`, model, language/languages, prompt, verbose timestamps,
    diarized JSON options), response parsing, speech media types, and format
    validation.
- **Tests (`tests/official_events.rs`)**:
  - Added upstream-derived validation/model-error coverage (unknown and
    wrong-type speech/transcription models, malformed audio/base64, empty text,
    invalid speed).
  - Added end-to-end mock-provider tests pinning transcription multipart fields,
    plain vs timestamped response gating/formatting, speech JSON payload, raw
    audio response bytes/content-type/cache-control.

## Verification

- Full local parallel suite after changes:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1934 passed, 0 failed, 5 ignored** across all test binaries.
- Targeted `official_events` generate-media cases: validation/unknown/wrong-type
  (1), transcription multipart/result (1), speech payload/audio response (1) all green.

# R16 voice probe — org header vs `gpt-live-1` entitlement

Round 16, subagent 4/12 (probe + docs only; owns only this file, no code
edited, no secret values printed).

## Method

- Probed **2026-12-12T20:08Z**. Auth: `secrets.env` sourced in-shell;
  `$OPENCODE_GO_API_KEY` used only in the `Authorization: Bearer …`
  header, never echoed or recorded (verified set/non-empty only).
- Endpoint: `POST https://opencode.ai/inference/openai/v1/live/sessions`
- Body (the `build_voice_session_body` shape in `src/providers/go.rs`):

  ```json
  {"session":{"model":"gpt-live-1"},"transport":{"type":"webrtc","sdp":"v=0"}}
  ```

- Org id below is not a secret: it appeared in the Go provider 403
  error URL (`org_01M65Y2NTT9E0VE2KTJ79577DP`).

## Results — `POST /live/sessions` (model `gpt-live-1`, webrtc)

| # | Variant | Status | `error.type` | `error.code` |
|---|---|---:|---|---|
| 1 | Bearer only | **403** | `permission_error` | (none returned) |
| 2 | Bearer + `x-opencode-org-id: org_01M65Y2NTT9E0VE2KTJ79577DP` | **403** | `permission_error` | (none returned) |
| 3 | Bearer + `x-org-id: org_01M65Y2NTT9E0VE2KTJ79577DP` | **403** | `permission_error` | (none returned) |

All three response bodies are **byte-identical** (198 bytes, same
SHA-256 prefix `4cc7726dba8a`). Error message, verbatim:

> Model access is disabled for gpt-live-1 in this workspace. Change
> model access at
> https://opencode.ai/console/org_01M65Y2NTT9E0VE2KTJ79577DP/models.

## Results — `GET /inference/openai/v1/models`

- Status **200**; top-level keys `data`, `object`; `data[]` length **30**.
- Ids containing `live` or `voice` (case-insensitive), in returned order:

  - `gpt-live-1.1`
  - `grok-voice-transcribe-2.0`
  - `grok-voice-tts-1.0`

- Exact id `gpt-live-1` is **not** present in the list; `gpt-live-1.1` is.

## Conclusion

**No — an org header does not unlock voice for this account**, under
either header name. Variants 2 and 3 return the identical 403
`permission_error` as Bearer-only (variant 1): entitlement is a
workspace-level model-access setting (per the console URL in the
message), not a missing/incorrect org header. The failure is also not
auth (no 401) and not body validation (no 400): the request is
understood and refused on workspace entitlement for `gpt-live-1`.

Implications / limits:

- Sending `x-opencode-org-id` (as the Go provider already does) is
  harmless but cannot enable `gpt-live-1`; live voice stays blocked
  until model access is enabled for the workspace in the console.
- The models catalog offers `gpt-live-1.1`, not `gpt-live-1`. Whether
  `gpt-live-1.1` is entitled via `/live/sessions` was **not** probed
  here (outside the assigned variant set); catalog presence alone does
  not imply session entitlement.

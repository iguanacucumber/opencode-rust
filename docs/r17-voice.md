# R17b voice probe — `gpt-live-1.1` vs `gpt-live-1` entitlement

Round 17b, subagent 4/12 (probe + docs only; owns only this file, no
code edited, no secret values printed). Probed
**2026-12-12T20:26Z** (local Dec 13).

## Method

- `secrets.env` sourced in-shell; the Go key was only ever used in the
  `Authorization: Bearer …` header. Verified non-empty, never echoed.
- Upstream endpoint:
  `POST https://opencode.ai/inference/openai/v1/live/sessions`
- Primary body puts the model where upstream reads it
  (`session.model`, the shape `build_voice_session_body` in
  `src/providers/go.rs` emits):

  ```json
  {"session":{"voice":"marin","model":"<id>"},"transport":{"type":"webrtc","sdp":"v=0"}}
  ```

- Extra body shapes probed to locate the model field: the literal brief
  body with **no** model, and `model` at the top level.
- Header variants: Bearer only, and Bearer +
  `x-opencode-org-id: org_01M65Y2NTT9E0VE2KTJ79577DP`. Org id is not a
  secret (it appears verbatim in upstream error URLs).
- Our server: `target/debug/opencode-rust` on `127.0.0.1:15277`, with
  `OPENCODE_API_KEY` set from the Go key in `secrets.env`.

## Results — upstream `POST /live/sessions`

Body `"sdp":"v=0"` everywhere. No request returned a 2xx, so there are
**no success keys or SDP answer to report**.

| # | Body shape / model | Extra header | Status | `error.type` | `error.code` | Bytes |
|---|---|---|---:|---|---|---:|
| 1 | literal brief body, **no model anywhere** | — | **400** | `invalid_request_error` | (none) | 120 |
| 2 | `model` top-level, `gpt-live-1.1`, `session` without `model` | org | **400** | `invalid_request_error` | (none) | 120 |
| 3 | `model` top-level, `gpt-live-1`, `session` without `model` | org | **400** | `invalid_request_error` | (none) | 120 |
| 4 | `session.model` `gpt-live-1.1` | — | **402** | `invalid_request_error` | `insufficient_funds` | 518 |
| 5 | `session.model` `gpt-live-1.1` | org | **402** | `invalid_request_error` | `insufficient_funds` | 518 |
| 6 | `session.model` `gpt-live-1` | — | **403** | `permission_error` | (none) | 198 |
| 7 | `session.model` `gpt-live-1` | org | **403** | `permission_error` | (none) | 198 |

Identical-body checks:

- Rows 1–3 are byte-identical (400). Verbatim message:

  > GPT-Live sessions through OpenCode use gpt-live-1 or gpt-live-1.1

  This is the validation error for a missing/unrecognized
  `session.model`; it means a **top-level `model` is ignored**. It also
  confirms upstream recognizes **both** ids — but the message alone does
  not imply entitlement.
- Rows 4–5 are byte-identical (SHA-256
  `22ca41afcc8a…`), so the org header changes nothing.
- Rows 6–7 are byte-identical (SHA-256
  `4cc7726dba8a…`, same hash as r16), so the org header changes nothing
  there either.

`gpt-live-1.1` error (rows 4–5), verbatim message:

> This model is from OpenCode API, which is billed from your balance,
> not your Go subscription. Your balance is empty. Switch to an OpenCode
> Go model, or add balance:
> https://opencode.ai/console/org_01M65Y2NTT9E0VE2KTJ79577DP/billing?credits=1

with `metadata.workspace = org_01M65Y2NTT9E0VE2KTJ79577DP`,
`metadata.source = balance`, `metadata.action.kind = add_balance`.

`gpt-live-1` error (rows 6–7), verbatim message:

> Model access is disabled for gpt-live-1 in this workspace. Change model
> access at
> https://opencode.ai/console/org_01M65Y2NTT9E0VE2KTJ79577DP/models.

### Reading

- `gpt-live-1.1` passes request validation, then fails on **billing**:
  it is an OpenCode API (balance-billed) model, not a Go-subscription
  model. The failure is not access, auth, or body validation.
- `gpt-live-1` is still blocked by **workspace model access**.
- Neither id yields a session; the two failures have different
  remedies (add balance vs. enable model access), and neither is fixed
  by the org header.

## Results — upstream `GET /inference/openai/v1/models`

- Status **200**, `data[]` length **30** (same as r16).
- Ids matching `live`/`voice` (case-insensitive), in order:
  `gpt-live-1.1`, `grok-voice-transcribe-2.0`, `grok-voice-tts-1.0`.
- Exact `gpt-live-1` is still **absent** from the catalog, while the
  sessions endpoint validates it. Catalog presence and session
  entitlement are independent.

## Results — our server `POST /api/experimental/voice/session`

Body: `{"model":"<id>","transport":{"type":"webrtc","sdp":"v=0"}}`.

| Model | Status | Exact response |
|---|---:|---|
| `gpt-live-1.1` | **400** | `{"_tag":"InvalidRequestError","field":"model","message":"unknown voice model"}` |
| `gpt-live-1` | **503** | `{"_tag":"ServiceUnavailableError","message":"voice session unavailable: opencode-go voice session failed with status 403 Forbidden: {\"error\":{\"type\":\"permission_error\",\"message\":\"Model access is disabled for gpt-live-1 in this workspace. Change model access at https://opencode.ai/console/org_01M65Y2NTT9E0VE2KTJ79577DP/models.\"}}","service":"voice"}` |

- The 400 comes from the handler allowlist
  (`src/routes_misc.rs`, `voice_session_handler`), which accepts only
  `gpt-live-1` and `grok-voice-3.0`; `gpt-live-1.1` never reaches the
  provider. Allowlist rejection produces a bare 400, not the upstream
  400 text.
- The 503 shows our handler collapses the provider's 403 into
  `ServiceUnavailableError` with the upstream body embedded as text.
- Our handler always forces `model` into `session.model` (via
  `voice_session_for`), matching the field upstream actually reads.

## Conclusion / recommendation

**Keep `VOICE_LIVE_MODEL = "gpt-live-1"` and do not add
`gpt-live-1.1` to the handler allowlist.**

- `gpt-live-1.1` does **not** work live with this key: it is recognized
  upstream but is billed from OpenCode API balance, which is empty
  (402 `insufficient_funds`). Switching would trade a 403 entitlement
  error for a 402 billing error and still produce no session; our
  handler would wrap either into a 503, so users gain nothing.
- `gpt-live-1` itself remains blocked in this workspace (403, model
  access disabled). Voice WebRTC is unusable end-to-end regardless of
  which id is selected; the choice does not currently unblock voice.
- The org header is irrelevant to both outcomes; sending it is harmless.
- Revisit only if the workspace adds balance (for `gpt-live-1.1`) or
  enables model access (for `gpt-live-1`). At that point allow both ids
  and consider making the live model configurable, then re-probe — both
  ids already pass upstream validation.

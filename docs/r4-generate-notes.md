# R4 generate-text wiring spec

For: the `src/routes_misc.rs` owner. Round 4 subagent #8 owns only
`src/providers/mod.rs` (+ this doc); no `routes_misc.rs` change is made
here, so error slices from `docs/r3-generate-notes.md` stay exactly as
landed there.

## 1. What landed in `src/providers/mod.rs`

```rust
pub enum GenerateError {
    NoModel,
    ModelNotFound { providerID: String, modelID: String },
    Provider { providerID: String, message: String },
}

pub async fn generate_text(
    registry: &Registry,
    model_ref: &str,               // "provider/model"
    prompt: &str,
    system: Option<&str>,
) -> Result<(String, Value), GenerateError>
```

Semantics:

- **Parse**: split `model_ref` on the **first** `/`; the remainder is
  the model id, slashes intact (OpenRouter ids like
  `anthropic/claude-sonnet-4` survive: `openrouter/anthropic/...` →
  provider `openrouter`, model `anthropic/...`). Both sides trimmed.
  Empty ref, no `/`, or an empty side → `NoModel`.
- **Resolve**: `Registry::model(provider, model)` (matches `id` or
  `model_id`, any type — capability checks stay handler-side, see §2).
  Miss → `ModelNotFound{providerID, modelID}` with the parsed sides.
  Catalog hit whose provider has no registered `Provider` impl →
  `Provider{providerID, "provider not registered: …"}`.
- **Call**: `stream_chat(model, messages, &[], "generate")` where
  `messages` is `[system?]` + `[user prompt]`; `system` is inserted
  only when `Some` and non-empty.
- **Collect**: `TextDelta`s concatenated; `ReasoningDelta` and
  `ToolCallDelta` ignored; last `Usage` wins (`Value::Null` if the
  provider never reports one). Stream-creation error and stream-item
  error both → `Provider{providerID, message}` (`e.to_string()`).
- **End of stream**: drained to completion, **not** stopped at the
  first `Done` — OpenAI-compatible providers emit the
  `finish_reason` chunk before the final usage chunk (see
  `parse_sse_text`), so breaking at `Done` would drop usage.
- **No timeout** inside `generate_text` (see §2.4).
- `GenerateError` derives `Debug + Clone + PartialEq + Eq` and
  implements `Display`/`Error` (`"model not found: {p}/{m}"`, etc.).

Unit tests (fake in-file `Provider`, canned stream, no network):
`generate_text_concatenates_text_deltas_and_returns_last_usage`
(also pins system+user assembly and usage-after-`Done`),
`generate_text_unknown_model_is_model_not_found`,
`generate_text_empty_ref_is_no_model`,
`generate_text_stream_error_is_provider_error`.

## 2. `routes_misc.rs` wiring (owner action)

Current state this builds on: `model_ref` (L3738),
`resolve_generate_model` (L3757), inline `run_text_generation`
(L3796, 30 s timeout on stream creation only, usage discarded),
`generate_text_handler` (L3858), `has_any_credential` (L3723).

1. **Keep handler order and pre-resolution.** Prompt schema → 400;
   explicit `model` → `resolve_generate_model(.., "chat")` (404
   `ModelNotFoundError` / 422 `UnsupportedModelError`); absent model →
   default model + `has_any_credential` gate → 503 (G1). Do **not**
   delegate resolution to `generate_text`: it has no `Unsupported`
   (wrong-capability) variant, so the 422 chat-type check must stay
   handler-side. `generate_text`'s `ModelNotFound` is then defensive.
2. **Replace `run_text_generation`'s body.** Build the ref from the
   already-resolved model —
   `format!("{}/{}", model.provider_id, model.model_id)` (safe with
   slashes: parsing splits on the first `/` only) — and call
   `generate_text(&s.registry, &reference, prompt, None)`. `None` for
   system: the upstream text op has no system field (r3-notes §2);
   pass `Some(..)` only if a body field is ever added.
3. **Map the result** (shapes per r3-notes §3.1):
   - `Ok((text, _usage))` → `200 {"data":{"text": text}}`. Usage is
     discarded: the upstream success payload is text-only. The
     provider-layer return keeps it for other/future callers.
   - `Err(NoModel)` → 503 `ServiceUnavailableError`,
     `"No model specified and no supported model is available"`
     (defensive; handler pre-resolution makes it unreachable).
   - `Err(ModelNotFound{providerID, modelID})` → 404
     `ModelNotFoundError` `{providerID, modelID}`,
     message `"Model not found: {providerID}/{modelID}"`
     (same body `resolve_generate_model` already builds for G2).
   - `Err(Provider{providerID, message})` → 502
     `ProviderRequestError` `{providerID, reason, message}`, reusing
     the existing reason heuristic in `run_text_generation`
     (`auth`/`401`/`api key` in message → `"authentication"`, else
     `"provider"`). Reason classification stays in the HTTP layer.
4. **Timeout decision** (routes owner): `generate_text` has none, and
   the current inline version bounds only stream creation (30 s),
   leaving collection unbounded. Recommended: wrap the whole
   `generate_text` future in `tokio::time::timeout(Duration::from_secs(30), ..)`
   and map elapsed to the existing 502 `"provider request timed out"`
   — one deadline for create+collect, drops a stalled stream instead
   of hanging the handler. Accepting unbounded collection (direct
   call) is the parity option if preferred.
5. **Credential gating unchanged.** Explicit-model requests still do
   not pre-check `has_any_credential`; a keyless provider fails inside
   `stream_chat` (e.g. `"OPENROUTER_API_KEY not set"`) →
   `Provider{..}` → 502. The no-model/default path keeps its 503 gate
   before any provider call. With a real key present and a resolvable
   chat model, the same request now reaches the provider and returns
   its text instead of the old always-error behavior upstream of this
   round (the R3 error slices are unaffected: they all fire before
   the provider call, or in the no-credential gate).

## 3. Verification

- No cargo run (parallel-subagent memory note): `rustfmt --check`
  parse/format check of `src/providers/mod.rs` only.
- Main to run after wiring:
  `cargo test providers::tests::generate_text` plus the active
  `official_events` generate slices (error shapes must stay green).
- Still Class C / ignored: the upstream success-envelope test needs
  an injected fake service or a live key (r3-notes §0); nothing in
  this slice activates it.

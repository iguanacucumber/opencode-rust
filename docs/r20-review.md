# Round 20-9 — code review of `fcaf08a`

Scope: `fcaf08a feat(parity): session streaming, catalog memory, pairing cookies`
(`git show fcaf08a --stat`: 18 files, +4522/-264). Read-only review of
`src/session.rs` (length/tool handling), `src/providers/config_provider.rs`
(`finish_tool_calls` ordering), `src/catalog.rs` (`RawFields`/streaming parse),
`src/pairing.rs` (cookie/session), `src/routes_misc.rs` (HMAC tickets,
`policy_match_effect`), plus direct consumers (`src/providers/mod.rs`
`generate_text`, `src/main.rs` pair handler, `src/config.rs` `policy_documents`).

Method: code reading only. No cargo build/clippy/test was run (per round
instruction); compiler state taken as reported clean in the commit message.
All line numbers are at `fcaf08a` (HEAD when reviewed). Findings introduced
before `fcaf08a` are labelled **pre-existing** explicitly.

## Verdict

No Critical findings. The headline length-finish path is correct: it never
executes tools and never duplicates the assistant message (trace in §1).
Two High findings (one `fcaf08a`-introduced, one pre-existing fail-open in
policy matching), four Medium, remainder Low. The most important structural
issue is the new provider-side tool-call buffering: it withholds fragments
from the session engine until stream end, which degrades interrupt/error
settling and ordering for config-provider transports (§2, M2).

| # | Sev | Finding | Where | Speculative? |
|---|-----|---------|-------|--------------|
| H1 | High | Non-`length` malformed tool args abort the turn instead of settling as `tool.input-json`; behaviour differs by provider | `session.rs:2504-2539`, `config_provider.rs:1784-1802` | No — code-traced; trigger is the provider's own test fixture |
| H2 | High (pre-existing `bd8760d`) | `policy_match_effect`: matching rule without string `effect` erases an earlier deny in the same document (fail-open) | `routes_misc.rs:566` | No — code-traced; trigger needs malformed config |
| M1 | Medium | Err-after-Done breaks `generate_text` for config providers (discards collected text) | `providers/mod.rs:966-972`, `config_provider.rs:1799-1802` | Trigger rarity speculative; regression itself code-verified |
| M2 | Medium | `assemble_tool_calls` hides pending tool fragments from session until EOF: interrupt/transport-error settle with no tool parts; text/tool order flips | `config_provider.rs:1812-1858`, `session.rs:2410-2413,2461-2474` | Mechanism verified; upstream-parity impact speculative |
| M3 | Medium | Length-fallthrough detection is stringly-coupled (substring + exact `"length"`) to one producer in another file | `session.rs:2504-2505` | Partially — no current producer breaks it (see §1) |
| M4 | Medium | Provider overwrites split tool **name** fragments instead of appending (args append, name replaces) | `config_provider.rs:1843-1845` | Yes — trigger (name split across deltas) uncommon |
| L1 | Low (speculative) | Catalog streaming parse ≠ `Value` parse on duplicate JSON keys (provider / `models` / model keys accumulate instead of last-wins) | `catalog.rs:380-389,474-479,562-569` | Yes — needs duplicate keys in trusted models.dev payload |
| L2 | Low | Wasted clones in session hot loop (assistant ×2/step, per-delta event clone, unused `_input` clones) | `session.rs:2422,2673,2678,2703-2704` | No |
| L3 | Low | EOF synthesizes `Done(tool_calls)`; multiple `Done`s: first `Some` wins silently | `config_provider.rs:1791-1798,1850-1852` | Partially speculative impact |
| L4 | Low (pre-existing pattern) | New `cancelled.lock().unwrap()` sites can cascade-panic on poisoned mutex | `session.rs:2410,2461,2659` | Yes — needs a prior panic while holding the lock |
| L5 | Low | Test gaps: session-level non-length malformed, mixed valid+malformed at `length`, split names, `generate_text`+malformed, catalog duplicates by raw bytes, valid-MAC overflow ticket stamp, policy effectless-rule | see §4 | No |
| L6 | Low, out-of-diff note | Byte-slice truncation `&msg[..msg.len().min(512)]` can split a UTF-8 boundary and panic (pre-existing) | `providers/mod.rs:711` | Mechanism verified; not in `fcaf08a` |

---

## Axis 1 — correctness / spec

### §1. Questions posed, answered directly

**Q1. Does the length-finish fallthrough ever execute tools?**
No. Trace (`src/session.rs`):

1. Validation `Err` arrives after `Done{length}`; loop breaks with
   `stream_err` set (`2453-2456`), `finish_raw = Some("length")` (`2448-2452`).
2. `cut_off_by_length` (`2504-2505`) is true, so the error branch (`2506-2539`)
   is skipped entirely — importantly it does **not** consume `calls`
   (`ordered_tool_calls` there is only under `!cut_off_by_length`, `2508`).
3. `call_list` is built once (`2550-2574`); `finish = canonical_finish_reason(..)`
   = `"length"` (`2576`, `2834`); `execute_tools = finish=="stop"||finish=="tool-calls"`
   = `false` (`2593`).
4. Per-call loop: the `finish == "length"` arm is first (`2604-2614`) and
   produces a `tool.input-incomplete` error part; `tools::execute` is only in
   the final `else` (`2671-2674`), unreachable.

Note the corollary: **every** call in a length-finish response is settled
input-incomplete, including an individually complete/valid parallel call
(`2604` precedes the `parse_error` arm at `2637`). Plausible upstream
semantics (whole response truncated), but untested — see L5(b).

Covered by `tests/official_session_stream.rs:540-605`
(`prompt_length_finish_skips_incomplete_tools_and_continues`): asserts no
`cut.txt` created, `finish/rawFinish == "length"`, error type
`tool.input-incomplete`, synthetic continuation present and reaching the
second provider request.

**Q2. Does it duplicate assistant messages?**
No. Exactly one `push_message` on the fallthrough path (`2703`). The error
branch pushes only when it returns `Err` (`2536-2539`, mutually exclusive);
the interrupted branch pushes and returns (`2491-2492`). Continuation uses a
fresh `assistant_id` per step (`2391`) and `add_synthetic` + `continue`
(`2746-2747`). Two edge behaviours, neither a duplicate:

- `add_synthetic(...)?` (`2746`) failing aborts the turn with `Err` after the
  single push — assistant persisted once, turn failed. Pre-existing pattern.
- `length_streak` (`2380`, `2738-2744`): after the 3rd consecutive `length`
  step the function returns `Err` — but that step's assistant was already
  pushed at `2703`, so the client sees the partial response plus a failed
  turn. Message text ("after two … continuations", `2742`) matches: steps
  1–2 continue, step 3 errors. Reset at `2751` on any non-length step is
  correct.

**Q3. Does provider Err-after-Done break other consumers? Are go/openrouter unaffected?**

Ordering itself is sound for the session consumer: `finish_tool_calls`
emits all assembled (raw) calls, then one coalesced `Done`, then the
validation `Err`s (`config_provider.rs:1760-1802`). Session breaks on first
`Err` (`2453-2456`) but has already recorded finish + full raw args by then.

Non-test consumers of `stream_chat` in-tree are exactly two:
`session.rs:2392` and `generate_text_traced` (`providers/mod.rs:959-974`).
Go (`src/providers/go.rs:1095`) and OpenRouter (`src/providers/openrouter.rs:586`)
are independent `Provider` impls; neither references
`assemble_tool_calls`/`finish_tool_calls` (grep: zero hits), and Google
transport is excluded from assembly (`config_provider.rs:1877,1897`).
**Go/OpenRouter stream paths are unaffected — verified.**
`generate_text` is affected → M1. Session handling of non-length finishes
is affected → H1.

**Q4. Streaming catalog parse equivalence** — see §3.

### H1 — Non-length malformed args abort the turn (inconsistent provider behaviour)

- `src/providers/config_provider.rs:1784-1802` emits, per malformed call, the
  raw `ToolCallDelta` plus an `Err` after `Done`, for **any** finish reason.
- `src/session.rs:2504-2505` only falls through when
  `finish_raw == Some("length")`. Otherwise the error branch
  (`2506-2539`) persists tool parts as `"aborted"` with **empty `{}` input**
  (`2512`, raw args lost), records `provider.transport`, and returns `Err`.
  The designed recovery — `parse_error` → `tool.input-json` part
  (`2637-2647`) feeding the error back to the model on the next step — is
  unreachable for config-provider malformed calls with
  `tool_calls`/`stop`/`content_filter`/unknown finishes.
- Same malformed args from Go/OpenRouter/Google (no validation `Err` emitted;
  deltas pass through) settle correctly via `2637`. Outcome depends on
  provider plumbing, not on the response — the definition of an inconsistent
  contract.
- The provider's own test asserts the intent "the session engine settles it
  (parse error / input-incomplete)" (`config_provider.rs:3491-3495`) with a
  `tool_calls`-finish fixture (`3462-3520`), but only the `length` half of
  that claim holds in session. The end-to-end test cited
  (`tests/official_session_stream.rs`) covers only the `length` spelling.

**Fix:** widen the fallthrough: treat a validation `Err` (string contains
`"arguments are not valid JSON"`, non-empty `calls`) as *settle, don't abort*
regardless of finish — canonicalisation downstream already routes it
correctly (`length`→input-incomplete `2604`, `tool-calls`→input-json
`2637`, content-filter/unknown→provider-error `2615`). Keep transport errors
on the current abort path. Add the session-level test: config-provider mock,
finish `tool_calls`, args `{"q":oops}` → tool not executed, part error type
`tool.input-json`, second provider request contains the tool error, turn
returns `Ok`. This fix also resolves M3 and half of M1's session impact.
Non-speculative: fully traceable from the provider test fixture.

### M3 — Fallthrough detection is coupled to one producer's strings

`session.rs:2504-2505` requires both a substring of the provider's error
text and the exact finish spelling `"length"`, while
`canonical_finish_reason` (`2834`) accepts `length|max_tokens|model_context_window_exceeded`.
Currently safe only because the sole `Err` producer normalises Anthropic
`max_tokens → length` (`config_provider.rs:1406`, also `:1530`) and OpenAI
uses `length`. But chat-completions finish reasons pass through verbatim
(`providers/mod.rs:721-724`), so a compatible server sending
`finish_reason:"max_tokens"` with truncated args silently degrades to the
H1 abort path. **Fix:** the H1 widening (drop the finish condition), or
minimum `canonical_finish_reason(finish_raw.as_deref(), true) == "length"`.
Partially speculative trigger; the coupling itself is certain.

### M1 — Err-after-Done regresses `generate_text`

`providers/mod.rs:966-972`: any `Err` event returns
`GenerateError::Provider`, discarding already-collected text. Doc-comment
contract says tool deltas are *ignored* and the stream is drained
(`905-911`). Pre-`fcaf08a`, malformed tool fragments were ignored `Ok` deltas
and generation succeeded; now a malformed tool call from a
ChatCompletions/Anthropic/Azure config provider fails generation after
`Done`. Callers: experimental generate-text route and internal
title/decision generation (`routes_misc.rs:4586,12401`,
`providers/mod.rs:2461`).

**Fix (pick one):** (a) preferred — `finish_tool_calls` stops emitting `Err`
entirely and emits only the raw call; session already validates
(`session.rs:2551`), and no consumer needs the duplicate signal. Update the
provider test (`3462`) accordingly. (b) `generate_text_traced` records
`Done`Seen and ignores post-`Done` validation errors specifically.
Speculative only as to trigger frequency (model emitting tool calls on a
no-tools generate request); mechanism verified.

### M2 — Tool-call buffering hides pending calls from session settle paths

`assemble_tool_calls` (`config_provider.rs:1812-1858`) withholds every
`ToolCallDelta` until the inner stream ends (`1850-1852`); non-tool events
pass through immediately (`1849`), inner `Err` returns immediately
(`1849`) with held calls/`Done` stranded in state — dropped when the
consumer drops the stream.

Consequences, all new in `fcaf08a` for config-provider transports:

1. **Interrupt:** session polls `stream.next().await` (`2409`); buffered
   fragments never reach its accumulator, so the interrupted branch
   (`2461-2474`) writes an aborted assistant with **no tool parts**, whereas
   Go/OpenRouter fragments (emitted immediately) settle as aborted partial
   tool parts. Partially-sent tool attempts vanish from history.
2. **Transport error mid-tool:** same — error branch (`2507-2519`) builds
   parts only from session-visible calls (none, for config providers).
3. **Ordering:** a `TextDelta` arriving after tool fragments is emitted
   before the assembled calls, so `block_order` (`2441-2443`) records
   text-before-tool and `assistant_content` (`2947-2955`) reorders parts
   versus wire order (e.g. Anthropic text block following a `tool_use` block).

**Fix:** emit fragments immediately and keep a shadow copy per index purely
for end-of-stream validation, emitting `Done`+validation `Err`(s) at EOF.
Session already reassembles fragments (`merge_tool_call_delta`, `2785-2808`);
`generate_text` ignores deltas; only provider unit tests expecting a single
assembled delta need updating. Cheaper partial fix: flush pending calls on
Anthropic `content_block_stop` (OpenAI has no per-call stop). Mechanism
verified; whether upstream settles partial tool parts on abort is the
speculative part — the provider-inconsistency is not.

### M4 — Split tool names are overwritten, not appended

`config_provider.rs:1840-1846`: `id` and `name` are replaced on every delta;
only `arguments` append. A provider splitting `function.name` across chunks
(`"get_"` + `"weather"`) yields final name `"weather"`. Session's merger
explicitly handles split names (`session.rs:2800-2806`, unit-tested at
`split_tool_deltas_merge_indexes_and_fragments`) but never sees fragments
from this provider. **Fix:** reuse the session heuristic (cumulative-wins /
fragment-append) in `PendingToolCall` merging, or share one merge fn.
Speculative trigger (OpenAI sends full name once), concrete code divergence.

### §3. Catalog streaming parse (`src/catalog.rs`)

Equivalence with the `Value` parser (`311-329`) holds on every axis checked
except duplicate keys:

- **Non-object payloads:** top-level scalars/`null`/arrays →
  `visit_unit/bool/i64/u64/f64/str/string` empty + `visit_seq` drain
  (`401-437`), matching `as_object()` → empty (`312-314`). Non-object
  provider (`487-524`), non-container `models` (`589-618`), non-object model
  entries (`736-771`) likewise mirror the `Value` arms. Invalid/trailing
  JSON → `Err` from `from_slice` (`350-352`) → curated fallback in
  `refresh()` (`954-963`), same failure class as the old `.json::<Value>()`.
- **Field order:** `ModelVisitor` assigns fields order-independently
  (`708-731`); every field the synthesis helpers read
  (`159-313`: capabilities, `tool_call`, `temperature`, `reasoning`,
  `attachment`, `modalities`, `reasoning_options[Options]`, `efforts`,
  `variants`, `id/name/type/family/cost/limit`) is captured in `RawModel`
  (`625-642`) and exposed via `RawFields` (`644-670`). No missing-field
  divergence found. Nested captured values parse through the same `Value`
  machinery, so nested key order/duplicates behave identically.
- **Ordering:** provider order = `supported_providers()` bucket order,
  object-model keys sorted (`392-397`), arrays in document order — pinned by
  `streaming_parse_preserves_value_model_ordering` (`1100`).
- **Duplicate keys (L1):** the parsers diverge. `Value` (BTreeMap) keeps the
  last provider / `models` / model-map entry. Streaming appends: repeated
  provider key reuses the bucket and appends (`380-389`), repeated `models`
  key appends (`474-479`), repeated model key pushes a second entry
  (`562-569`); if a map-shaped `models` follows an array-shaped one under a
  duplicate provider key, `sort_by_key` stays set (`561`) and `""`-keyed
  array entries sort first — triple divergence. Model-object *field*
  duplicates are fine (assignment, last wins, `710-725`). The equivalence
  test (`1017`) serializes `Value` payloads via `serde_json::to_vec`, so
  duplicates are collapsed before the streaming parser ever sees them — it
  structurally cannot catch this. **Fix if equivalence must be total:**
  clear bucket on repeated provider key; clear entries + reset
  `sort_by_key` on repeated `models`; replace-on-duplicate for model keys.
  Add raw-byte duplicate tests. Ranked Low + speculative: requires duplicate
  keys in the trusted models.dev CDN payload.

### §4 (spec). Pairing cookie / session (`src/pairing.rs`, `src/main.rs`)

- `is_browser_navigation` (`242-244`) is an exact-case substring check,
  matching the claimed upstream `accept.includes("text/html")`; the
  `TEXT/HTML → false` assertion (`1082`) pins the quirk deliberately.
- `session_set_cookie` (`250-255`) reproduces the claimed upstream
  serialization order and is byte-asserted (`1088-1100`), including bare-name
  (no port) and IPv6-bracket hosts. Token alphabet (stamp + base64url mac)
  contains no `;`/`=`/whitespace, so the raw interpolation is safe for all
  internal callers (sole callsite `main.rs:97` passes `issue_session` output).
- Handler (`main.rs:79-104`): browser success → 302 `Location: /` + cookie
  (`131-140`); failure split browser-text/API-JSON 401 (`108-127`) with the
  two pinned message constants (`pairing.rs:138,142`). Browser+no-password
  consumes the code in `redeem` before returning 401 (`84-94`); the comment
  asserts upstream parity — unverifiable from this repo, flagging as
  **speculative parity note, not a finding**.
- Pre-existing, out-of-diff observation: `verify_session` (`171-180`) checks
  format+signature only; the stamped expiry is enforced by cookie `Max-Age`
  client-side, so a captured token presented manually verifies past its
  stamp until password rotation. Comment claims upstream identity
  (`168-170`). Parity goal makes this intentional-by-design; noted for the
  record, not ranked.

### §5 (spec). Machine-file HMAC tickets (`src/routes_misc.rs:11321-11478`)

Verified correct:

- Stateless `<expires>.<mac>` replaces the in-memory map; mint binds the
  exact decoded path text (`11335-11356`), verify requires exactly two
  dot-parts, digit-only stamp, constant-time mac compare (fixed 43-char
  length, early length exit leaks only public length, `11341-11348`), and
  `expires.saturating_mul(1000) > now` (`11377`) — no overflow path.
  Password rotation revokes (key derives from password) — tested.
- Node test vector is pinned verbatim (`13658-13662`), including boundary
  semantics (valid at `expires-1`, invalid at `expires`).
- Handler order: mint after `parse_machine_path` (`11417-11422`); read
  verifies ticket/basic-auth before the machines flag gate (`11438-11459`).
  Minted URL percent-encodes the path (`1093-1107`: `+`, `/`, space all
  escaped), so Axum query decoding round-trips the exact bound string.
- `server_password()` returns `None` for empty env (`10904-10911`), so the
  empty-key HMAC case is unreachable from handlers — closes the empty
  password question for the `expect` at `11328` (RustCrypto `Hmac<Sha256>`
  accepts any key length; the `expect` cannot fire in practice).

Test gap (L5f): the malformed-stamp suite (`13709-13729`) includes an
overflow stamp, but MAC verification (`11370-11373`) rejects it before the
`parse::<i64>()` branch (`11374-11376`) — the overflow-rejection path is
never actually exercised. Add a case: compute a valid MAC over a >`i64::MAX`
digit stamp via `machine_file_sign` (same-module tests can) and assert
`false`.

### H2 — `policy_match_effect` fail-open on effectless matching rule (pre-existing)

`routes_misc.rs:566`:

```rust
found = rule.get("effect").and_then(|v| v.as_str()).map(str::to_owned);
```

A matching rule whose `effect` is missing/non-string assigns `None`,
**erasing** an earlier deciding effect in the same document; scanning then
continues to later documents (`570-572`), so a project `allow` can override
a system/global `deny` that was correctly matched moments earlier.
Sibling implementation `pair_policy_deciding_effect` does this right —
assigns only `if let Some(effect)` (`pairing.rs:840-842`) — and its tests
pin "malformed statements are ignored" (`pairing.rs:927-928`). The function
body is `bd8760d` (pre-existing; `fcaf08a` added the layering tests in
`config.rs:4244-4360`, which cover deny-beats-allow ordering and
last-rule-wins but not malformed effects).

**Fix:** mirror the sibling:
`if let Some(effect) = rule.get("effect").and_then(Value::as_str) { found = Some(effect.to_owned()); }`
Add tests: system deny + later effectless matching rule in same doc +
project allow ⇒ `deny`; earliest-doc `allow` beats later-doc `deny`
(earliest-loaded-wins is currently only tested in the deny direction).

Perf note (Low, pre-existing): each call re-reads and re-parses every policy
document (`config.rs:345-366`); the provider listing calls it twice per
provider (`main.rs:382-383`) ⇒ 2N disk reads per listing. Counts are small
today; fix by threading `&[Value]` docs through list handlers (the
`pair_allowed_by_policy(&Value)` shape at `pairing.rs:887` already accepts
preloaded docs) if listings grow.

Everything else in the policy path verified: earliest document wins
(`551-575`), legacy-before-native within a document (`554`), last match
wins within a section, `glob_match` (`907-932`) is the standard iterative
`*`/`?` matcher and handles the `*` resource cases used throughout.

---

## Axis 2 — Rust quality

**Ownership / clones in hot paths.**
- Positive: `PendingToolCall` moves cleanly into events (`1767-1772`);
  `RawModel` owns only recognised fields (no payload tree); catalog refresh
  now serializes cache + response body from one read guard instead of
  cloning the whole catalog (lock held during serialization — a brief,
  bounded tradeoff vs the removed clone; `catalog.rs` refresh loop).
- L2 details: `assistant.clone()` twice per step (`2703-2704`: push +
  `last_assistant = assistant.clone()`) although `push_message` takes the
  value by move (`2123-2128`) — reorder to `push(assistant.clone()); last =
  assistant;` halves it. Per-delta `data.clone()` (`2422,2432`) inherent to
  the two-sink (bus by-value, recorder by-ref) API. Pure waste:
  `successful_calls`/`failed_calls` clone `call.input` into a tuple field
  consumed as `_input` (`2673,2678` vs `2706,2717`) and clone `result`
  (`2673`); dropping the input field removes three deep clones per tool
  call (relevant for large `write` payloads). Error-path-only clone:
  `arguments.clone()` (`1782`) exists because the `Err` formats from the
  string after the event takes it — format first, then move, removes it.
- `assemble_tool_calls` state is a 5-tuple alias (`1814-1821`); a small
  state struct would be clearer and safer to evolve. No correctness issue.

**Error handling.**
- Cross-layer signalling by substring (`session.rs:2505` matching
  `config_provider.rs:1785`) is the weakest point (M3/H1). A typed marker
  (dedicated `StreamEvent` variant or error kind) would decouple the files.
- The validation `Err` embeds up to 512 chars of raw tool arguments
  (`truncate_body(&arguments, 512)`, `1786`); on the H1 abort path that text
  is persisted into the assistant message (`2534`). Tool args can contain
  file contents/secrets — the valid-call path persists args in tool parts
  anyway, so exposure class is similar, but the H1 fix should drop the
  payload from the error or keep it out of the persisted message. Low.
- Fallthrough H1 drops `stream_err` entirely (`2541-2544` comment) — fine
  once settle semantics cover it, but a `tracing::debug!` would aid triage.

**Panic paths.**
- No new `unwrap`/`expect` on provider data in non-test code except the two
  HMAC sites discussed (`routes_misc.rs:11328` verified non-firing;
  `pairing.rs:148` pre-existing, same reasoning) and L4's lock unwraps.
- `truncate_body` is char-safe (`1905-1912`); `token_usage_from_provider`
  filters non-finite floats and Rust float→int casts saturate (`2864-2869`);
  catalog visitors are `?`-only; `models_body` `unwrap_or_default` (`catalog.rs`
  `:1538`) is guarded by empty checks in the refresh loop so a serialization
  failure cannot clobber cache/body. Session indexing is `Value`-safe
  (`error["type"].as_str().unwrap_or(..)`, `2620-2621`).
- L6 out-of-diff: `providers/mod.rs:711` `&msg[..msg.len().min(512)]` panics
  if byte 512 splits a multibyte char in a >512-byte provider error JSON
  (serde_json emits raw UTF-8). Pre-existing; one-line fix
  `msg.chars().take(512).collect::<String>()` as used at
  `config_provider.rs:1422,1547`.

**Async notes.** No lock is held across `.await` in the new code (cancelled
guards are statement-temporaries, `2410/2461/2659`); `unfold` state moves
the boxed stream by value each poll — sound. `tools::execute` remains a
synchronous call inside the async prompt loop (`2672`, pre-existing, moved
line) — blocks a runtime thread per tool; unchanged by this commit, noted
only because the loop was rewritten around it.

### §4. Test adequacy (L5 index)

Strong: provider assembly suite (split args across 3 chunks, parallel
by-index, Anthropic SSE + non-stream, non-stream fallback, malformed
ordering `3462-3520`); session official suite (5 tests: split+parallel
pairing, length, interrupt, content-filter, stream-error flush — notably
asserting non-execution by absence of files, `581-583,649-652`); catalog
differential + ordering + a /tmp fixture comparison; ticket Node vector +
boundary/tamper/malformed; cookie byte-format + tamper/rotation/origin;
policy layering (system/global deny > project allow, last-rule-wins both
directions, legacy/native order).

Gaps, in priority order:

1. Session-level malformed-at-`tool_calls` via config provider (guards H1) —
   provider test exists, session integration test does not.
2. `generate_text` against a config provider emitting a malformed tool call
   (guards M1).
3. Mixed valid + malformed parallel calls at `length` — pins the
   all-incomplete semantics at `session.rs:2604`.
4. Provider split-**name** fragments (guards M4); tool fragments then
   interrupt (guards M2).
5. Catalog duplicate keys from raw byte strings (guards L1) — current
   differential test cannot express them.
6. Ticket with valid MAC over overflowing stamp (guards §5 branch).
7. Policy: effectless-rule erase (guards H2) and earliest-doc-allow beats
   later-deny.

All tests cited were read, not run (per round instruction); pass state per
commit message ("full cargo test green").

---

## Summary of requested fixes, in order

1. **H1+M3:** widen session validation-`Err` fallthrough to all finishes
   (settle via existing canonical branches); add session integration test.
2. **H2:** assign policy effect only when `Some` (`routes_misc.rs:566`),
   mirror `pairing.rs:840-842`; add malformed-effect + earliest-allow tests.
3. **M1:** stop emitting validation `Err` from `finish_tool_calls` (or teach
   `generate_text_traced` to ignore post-`Done` validation errors).
4. **M2:** stream tool fragments through immediately, validate at EOF from a
   shadow buffer; update provider assembly tests.
5. **M4:** append-merge split tool names in `PendingToolCall`.
6. **L1–L6:** duplicate-key handling or documented scope; clone reductions
   (L2 list); document or restrict EOF `Done` synthesis (L3); poison-tolerant
   cancelled-lock helper (L4); test gaps above; char-safe truncation at
   `providers/mod.rs:711`.

Length-finish tool-safety and single-assistant guarantees, go/openrouter
isolation, catalog non-object/order equivalence, cookie byte-format, and
the HMAC ticket construction are all verified correct as shipped.

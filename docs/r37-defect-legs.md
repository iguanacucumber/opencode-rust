# Round 37-2 — defect-response wire legs completion

Scope owned here: `tests/official_security.rs` (harness log-capture
seam + defect legs), `src/main.rs` / `src/routes_misc.rs` only where a
leg exposed a real mapping divergence (minimal, §3), and this file.
Builds waited for the upstream matrix to clear, then ran under
`flock` with `CARGO_BUILD_JOBS=2 nice` (§5). Upstream file stays
`NOT-RUN` in the shim harness (r27 §2) — this round completes the
honest black-box remainder, it does not make the TS file runnable.

Upstream subject, read fully:
`/tmp/opencode/upstream/packages/server/test/defect-response.test.ts`
(105 lines, 3 legs). Rust seams it needs were landed in r27/r28/r33:
storage-full text mapping (`types::db_error_message`), propagation at
HTTP-synchronous sites, `err_<8hex>` refs (`types::error_ref`), and
the outermost defect middleware (`main.rs::defect_response_middleware`).

## 1. Leg-by-leg mapping

| Upstream leg | Seeding / request | Rust evidence | Status |
|---|---|---|---|
| Boot `:14-47` | in-process `serveRoutes`, `Context.get(server.context, Database.Service).db` (`:25`), session via in-process client | No black-box equivalent: the shim context has no `Database.Service` (r27 §2), and a spawned server's DB handle is unreachable from the test. Black-box tests spawn `CARGO_BIN_EXE_opencode-rust` with a temp FILE db (`start_server*`, `tests/official_security.rs`). | Blocked by construction (in-process only) |
| Leg 1 `:49-65` "full disk" | `db.run("PRAGMA max_page_count = 1")` (`:55`) on the server's own connection; `POST /api/session/{id}/prompt` 60k text → 500 exactly `{UnknownError, "Storage is full", ref:/^err_[0-9a-f]{8}$/}` | Wire analogue: `defect_500_unknown_error_shape` (fs-write defect → 500 `UnknownError`, bare body, **strict 8-hex ref since this round**). Exact-message storage-full chain pinned in-crate: `types::db_error_body_storage_full_shape` + `db_error_message_maps_sqlite_full_only`; `session.rs` PRAGMA-capped tests via `cap_db_at_current_size` (`storage_full_create_propagates`, `storage_full_enqueue_checked_propagates`, `storage_full_patch_propagates_not_notfound`, `storage_full_push_message_annotates_async_copy`) — same `PRAGMA max_page_count` trick, legal in-crate because the test owns the connection. | Wire-exact leg blocked (§2); shape + mapping covered |
| Leg 2 `:67-84` "other defects" | `CREATE TEMP TABLE session_v2 (shadow)` (`:72`); `GET /api/session/{id}` → 500 exactly `{UnknownError, "Server failed to handle the request…", ref}`; then `GET /api/does-not-exist` → 404 (`:82`) | 404 tail: `unknown_api_route_404` (active, exact `NotFoundError` body). Generic-message 500: pinned in-crate only — `main.rs::defect_middleware_tests::empty_500_rewritten_mapped_500_and_ok_preserved` + `caught_panic_becomes_generic_unknown_error` assert the exact generic message + ref shape. No wire route produces a bare empty 500 or a catchable panic black-box (r33 §1.3 sites are builder-failure fallbacks with static valid headers). | 404 tail wire ✓; generic 500 in-crate only |
| Leg 3 `:86-105` "log redacts credentials" | TEMP shadow (`:94`) + in-process `Logger.make` capturing `CurrentLogAnnotations.route` (`:91-93`); `GET /api/session/{id}?ticket=1.secret&auth_token=b3BlbmNvZGU6c2VjcmV0` → 500 + captured route exactly `GET /api/session/{id}?ticket=REDACTED&auth_token=REDACTED` (`:102-103`) | Absence leg: `defect_query_secrets_absent_from_body_and_captured_log` (new). Same shaped requests (healthy session read 200; fs-write defect 500; raw `;ticket=` smuggle 404) assert neither secret value in any body, and — via the new harness log capture (§3) — neither value anywhere in captured stdout+stderr (startup line asserted first so absence is meaningful). Positive redacted-route line: `defect_redacted_route` unit-pinned in-crate (`redacted_route_scrubs_credential_query_values`, incl. `ticket`/`auth_token`/`TOKEN`). | Absence wire ✓; positive log line blocked (§2) |
| Adjacent decode contract (`schema-error.test.ts:50-52`, task leg-1 extension) | Request decoding failures → 400 `InvalidRequestError{kind:"Payload"}` (upstream subject: `POST /api/experimental/generate {prompt:1}`) | `defect_malformed_json_post_routes_400_payload_shape` (new): generate malformed `{bad` and typed `{prompt:1}` (verbatim), prompt malformed, session-create malformed → all 400 `InvalidRequestError` + `kind:"Payload"`, no plain-text leakage, server survives. Permission route already had this shape (`permission_malformed_and_typed_payload_400`). Two divergences found by probing were fixed minimally (§3). | Wire ✓ after §3 fixes |

## 2. What stays blocked, precisely

- **Per-connection seeding (legs 1–3 injection).** `PRAGMA
  max_page_count` and `CREATE TEMP TABLE` live on the connection that
  issues them. Options considered and rejected:
  - (a) rusqlite dev-dependency + a second test connection: same
    problem — the server's own connection never inherits the pragma
    or the temp schema. (Also unnecessary: in-crate tests own the
    connection and already run the exact trick.)
  - (b) `ulimit -f`/`prlimit` on the server: r27 §4 probe — the
    process dies by `SIGXFSZ` with no HTTP response (and ignoring the
    signal did not help). RLIMIT_FSIZE ≠ ENOSPC.
  - (c) LD_PRELOAD fault injection: r27 §4 Leg B proved it can force
    real `SQLITE_FULL`, but it is preload-fragile (per-binary symbol
    surface, flag-file plumbing) and outside a std-only harness.
    Skipped per task direction; the r27 probe stands as the recipe
    if a future round wants a wire leg-1.
- **Leg 2 generic-message 500 over the wire.** Only two code paths
  mint it: caught panics (no input-reachable panic found, r33 §1.1;
  release `panic="abort"` makes the catch inert anyway) and the
  empty-500 rewrite (bare-500 sites unreachable black-box, above).
  Mapped 500s like the fs-write defect carry their own message —
  upstream's middleware likewise only replaces *empty* 500s, passing
  declared/mapped errors through.
- **Leg 3 positive log line.** `request failed` + redacted route is
  logged only on the panic / empty-500 paths above. Mapped defect
  paths (fs-write 500) emit no route log at all, and healthy/rejected
  requests emit none either (pre-round-37 probe: captured log held
  only the startup line after all leg-3-shaped requests). So the
  wire-observable claim is absence of the secret values; presence of
  `…?ticket=REDACTED&auth_token=REDACTED` is pinned at the function
  that would produce it, not over the wire.
- **Typed-field tolerance on `Json<Value>` routes (residual).**
  Syntactic malformed JSON now maps to Payload (§3), but valid JSON
  with wrong field types is tolerated per-handler (probe:
  `POST …/prompt {"text":1}` → 200 with empty text). Upstream schema
  decoding would 400. Fixing that is per-handler schema validation
  across dozens of routes — not minimal, not done here.
- **Storage codes beyond FULL (pre-existing, r33 §6).** Only code 13
  (text-matched) maps to its upstream message; 5/6/8/10/11/26/14
  pass rusqlite text through. Unit-pinned as-is
  (`db_error_message_maps_sqlite_full_only`). Untouched this round.
- **Generate sibling handlers (residual).** The `kind:"Payload"` fix
  (§3) covers `generate_text_handler` only (the schema-error subject
  route). Image/video prompt checks keep the bare
  `InvalidRequestError` without `kind` — no upstream test pins those
  shapes, left minimal.

## 3. Changes landed

1. **`tests/official_security.rs` — harness log capture.** The
   harness previously spawned every server with
   `stdout/stderr = Stdio::null()`, so no log assertion was possible.
   New opt-in `start_server_with_log_capture()`: child stdout+stderr
   redirect to one temp file (`Server::log_path`, removed on drop;
   all existing spawns unchanged). `Server::captured_log()` reads it
   live. Tracing (`tracing_subscriber::fmt`, default `info`) writes
   synchronously, so by response time the file holds every line the
   request caused.
2. **`tests/official_security.rs` — legs.** `assert_err_ref_shape`
   helper (strict `^err_[0-9a-f]{8}$`); `defect_500_unknown_error_shape`
   strengthened (strict ref + no `data` envelope);
   `defect_malformed_json_post_routes_400_payload_shape` and
   `defect_query_secrets_absent_from_body_and_captured_log` appended
   after `unknown_api_route_404`. Probe evidence behind them
   (pre-fix binary, temp DB): prompt/session-create malformed →
   400 plain-text axum rejection; generate malformed/typed → 400
   `InvalidRequestError` *without* `kind`; fs-write defect → 500
   `UnknownError` ref `err_<8hex>`; session read with secret query →
   200; captured log = startup line only.
3. **`src/main.rs` — Json-rejection rewrite (divergence fix).**
   `rewrite_json_rejection` in the defect middleware: 400 +
   `text/plain` + axum's `Failed to parse the request body as JSON`
   prefix → 400 `{_tag:"InvalidRequestError", kind:"Payload", message:"request body must be a JSON object"}`
   (message matches the existing manual-decode permission handler).
   Bodies advertising >8 KiB pass through untouched; unknown-length
   bodies (axum stamps no content-length at middleware stage — the
   first cut gated on a known length and never fired, caught by the
   new tests) are buffered to the 8 KiB cap. Other 400s are
   reconstructed byte-identical, mirroring `rewrite_empty_500`'s
   buffering discipline. Unit-pinned in
   `defect_middleware_tests::json_rejection_becomes_invalid_request_payload`.
4. **`src/routes_misc.rs` — generate kind (divergence fix).**
   `generate_text_handler` prompt decode failure now carries
   `kind:"Payload"` via `types::err_body` (message unchanged). This
   is the exact `schema-error.test.ts:50-52` subject; malformed JSON
   reaches the same branch (`body_json` fallback), matching upstream's
   decode-catch → Payload behavior on that route.

No other `src/` changes. In particular no rusqlite dev-dependency
(option (a) §2), no new routes, no behaviour change on any non-400
path: the middleware rewrite only fires on the axum extractor's own
plain-text rejection signature.

## 4. Upstream file disposition

`defect-response.test.ts` stays `NOT-RUN` in
`scripts/official-full.sh` — it needs in-process `Database.Service`
plus connection-affine injection against a TS handler (r27 §2), and
that remains true after this round. The honest evidence vehicle is
the black-box legs above plus the in-crate pins for the parts a
spawned server cannot reach (exact storage-full body, generic
empty-500 body, redacted-route formatting).

## 5. Verification record

All runs: upstream matrix polled clear first, then
`flock /tmp/opencode/cargo-bench.lock` wrapping
`CARGO_BUILD_JOBS=2 nice -n 10 cargo …`. First run failed 2 new legs
(the §3.3 length-gate bug — axum stamps no content-length at
middleware stage, so the rewrite never fired — and one wrong test
expectation: the raw `;ticket=` segment routes as the sessionID,
`SessionNotFoundError`, not `NotFoundError`); both fixed in the
hunks above, second run green:

- `cargo test --test official_security defect` — 3 passed
  (`defect_500_unknown_error_shape` strengthened,
  `defect_malformed_json_post_routes_400_payload_shape`,
  `defect_query_secrets_absent_from_body_and_captured_log`).
- `cargo test --test official_security unknown_api_route_404` — 1 passed.
- `cargo test --bin opencode-rust defect_middleware_tests` — 4 passed
  (redaction table, caught-panic, empty-500, Json-rejection Payload).
- `cargo test --test official_security malformed` — 3 passed
  (new leg + pre-existing prompt/permission 400 legs).
- Full regression: `cargo test --test official_security` — **28 passed**.
- `cargo test --test official_events generate` — 7 passed
  (routes_misc Payload-kind hunk breaks no generate pin).
- `rustfmt --edition 2024 --check src/main.rs tests/official_security.rs`
  — clean. (`src/routes_misc.rs` carries other rounds' uncommitted
  WIP; only the one hunk in §3.4 is this round's, formatted to match
  the surrounding `err_body` call style.)

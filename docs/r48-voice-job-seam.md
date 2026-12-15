# R48 — Voice + job service seams in Rust

Date: 2026-12-15. Base commit `b3237b2`.

## Voice

Upstream `voice.test.ts` injects a fake `Voice` service (catalog +
session transports) and asserts exact bare `{data}` bodies. Previously
the Bun shim intercepted both routes and synthesized responses/errors.

Now the shim probes the fake once at boot — `models()` plus one
`session()` per catalogued model/advertised transport (webrtc probe
`sdp:"v=0"`) — and reports outcomes via
`POST /__rust_shim/voice_override`. Rust owns wire shapes:

- `voice_models`: override -> bare `{"data":models}` (protocol shape,
  no `location` sibling, matching upstream exact-body assertion) or
  mapped `modelsError`; native static catalog unchanged otherwise.
- `voice_session_handler`: table hit by
  `(model, transport.type, sdp-if-webrtc)` -> bare
  `{data:{transport}}` or mapped failure (`*Unavailable*` -> 503
  `ServiceUnavailableError{service}`, else 400
  `InvalidRequestError`); misses fall through to native legs
  (invalid/unavailable models keep native shapes).
- Shim `handleVoiceRequest`/`voiceFailureResponse` deleted;
  `testSeams` spawn gate now includes `voiceReplacement`.

Known seam limits: probe keyed by the canonical probe sdp (a different
request sdp misses to native); stateful/counting fakes see boot probes
(same accepted precedent as video). Native static catalog divergence
(dynamic credential-derived availability) unchanged — see
`docs/r17-voice.md`.

## Job

Upstream `job.test.ts` drives an injected TS `Job.Service` directly
(Deferred gates) and asserts `GET /api/experimental/job` filtering.
Jobs live only in the TS process, so a build-time snapshot cannot work.
Per-request seam instead: on each `GET /api/experimental/job` the shim
queries `backgroundJobs`, POSTs the verbatim outcome
(`{mode:"snapshot",jobs:[...]}` or `{mode:"failure"}`) to
`POST /__rust_shim/job_override`, awaits it, then forwards the original
request untouched. Rust consumes the snapshot once
(`take_job_override`), validates query params, session-checks (404
`SessionNotFoundError`), filters via the shared
`job::filter_jobs` (kind/status/direct/descendants, order preserved),
and responds `{data:[...]}`; failure maps to 500 `Failed to list jobs`.
Cleared jobs vanish naturally (absent from the next snapshot); stale
snapshots are impossible (consume-once). Native `job_list` behavior is
byte-identical when no snapshot is pending (`JobStore::list` now
delegates to `filter_jobs`). Shim `handleJobRequest` deleted;
`testSeams` gate includes `jobReplacement`.

Known gap: HTTP `POST /api/experimental/job/{id}/cancel` against a
TS-injected job is a Rust no-op 204 (test does not exercise it).

## Tests

- `tests/official_events.rs::voice_override_seam_fake_service_bare_data`
- `tests/job_api.rs::job_override_seam_snapshot_filters_and_consumes_once`
  (direct/descendants/kind/status filters, consume-once vs native store,
  unknown-session 404, failure 500)
- `JobInfo::from_json` inverse of `to_json` (`src/job.rs`).

## Verification (targeted)

- `scripts/upstream-c.sh voice`: **1 pass / 0 fail** (8 expect calls).
- `scripts/upstream-c.sh job`: **1 pass / 0 fail** (10 expect calls).
- `cargo test --test official_events voice_`: **8 passed / 1 ignored**.
- `cargo test --test job_api job_override_seam`: **1 passed**.
- `cargo test --locked --tests`: **1793 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48g-cargo-tests.log`, includes the session-diff seam
  test that landed in the same verification cycle).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48g-a.log`, `r48g-b.log`, `r48g-c.log`).

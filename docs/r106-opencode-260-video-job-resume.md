# R106 — OpenCode 2.6 video job restart, output and session notice

Date: 2026-12-17. Base commit `fc5ea65` (R105). Upstream source of truth:
`anomalyco/opencode` `v2.6.0` (`9399e28`) in `/tmp/opencode/upstream260`
(`packages/server/test/video-restart.test.ts`,
`packages/core/src/video-generation.ts`,
`packages/core/src/session/execution/restart.ts`,
`packages/core/src/tool/plugin/video-generate.ts`).

This closes the last new v2.6 server test file not previously ported
(`video-restart.test.ts`: the server resumes a running video job after restart,
saves the finished video into its requested output file, and notifies the
owning session inbox).

## Changes

- **Durable video jobs (`src/routes_misc/media.rs`, `src/storage.rs`)**:
  - Production OpenRouter video jobs are now persisted in `video_jobs` from
    creation (`pollingURL`, provider/model/prompt, provider base URL, session,
    output path, notification ID), updated on completion/failure/cancel, and
    listed oldest-first via `Db::list_video_jobs`.
  - Jobs carry a stable synthetic notification message ID; route-created jobs
    still accept the existing optional `sessionID`/`path` fields.
- **Completion output + notices (`src/routes_misc/media.rs`)**:
  - Completed jobs with a session/path write each video blob from durable
    catalog bytes to its output file (`videoOutputPath` multi-file naming,
    creating missing parent directories) and deliver a synthetic message +
    inbox item to the owning session:
    `<background-result kind="video" id="<id>" state="completed">\nVideo request finished. Saved video: <file>.\n</background-result>`,
    description `Video generation`, metadata
    `{source:"generate_video", jobID, state, path}`.
  - Notices are admitted without waking (`resume: false`, matching restart
    recovery) and marked delivered in the persisted record. Failed/cancelled
    jobs emit the corresponding error/cancelled notice; missing sessions are
    acknowledged without retry loops.
- **Restart recovery (`src/routes_misc/media.rs`, `src/main.rs`)**:
  - Server startup calls `resume_video_jobs` (skipped in the workerd profile):
    persisted running jobs reload into memory and resume polling with their
    stored base URL (never resubmitting the provider job), completed jobs
    deliver any missing output/notice, and failed jobs deliver pending failure
    notices. Resumed running jobs are registered with the background job store
    with cancel hooks.
  - `load_persisted_video_job` now reads all persisted video jobs, not only
    the env-gated fake-provider seam jobs.

## Tests

- `tests/official_events.rs::video_restart_resumes_job_saves_output_and_notifies_session`:
  creates a video job with session/path against the fake OpenRouter server,
  kills the server before its first poll, starts a fresh server over the same
  SQLite DB, and asserts the output file bytes, exact background-result inbox
  text/description/metadata, completed `GET /generate/video/{id}`, and exactly
  one submit (`POST /videos`), then `GET /poll` + `GET /content` after restart.
- Existing video suites remain green: `routes_misc::tests::video_generation_tests`
  3/3, `official_events video_` 5/5, `storage::tests::video_job_record_roundtrip`.

## Verification

- Full local parallel suite:
  `CARGO_BUILD_JOBS=4 TEST_LANES=4 TEST_THREADS=2 scripts/test-parallel.sh`
  -> **1958 passed, 0 failed, 5 ignored** across all test binaries.

## Remaining v2.6 / upstream gaps

- Offline TS-seeded `job`/`kv` recovery records (`video-restart.test.ts` uses
  Bun core services to seed a target-authorized recovery row) are not read
  directly; Rust's black-box route/persistence restoration is covered above.
- Workspace-confined automation pause rules, closed Code Mode worker target
  checks, and native video-generation tool file-permission authorization remain
  follow-ups. The 7 upstream file-level NOT-RUN waivers and 3 ignored ported
  tests are unchanged structural entries.

# R48 — Fake-provider video seam in Rust

Date: 2026-12-15. Base commit `a66e4a1`.

## Change

Upstream `video-generate.test.ts` injects a fake `Generate.video`
provider (start/status/result) and asserts the full job/blob lifecycle:
create -> running, first status read -> completed with blob, blob
Range/ETag/304 serving, restart read-back of the finished job, blob
delete removing job+content, unknown/malformed ids.

Previously the Bun shim synthesized all of this in `fetch.ts`
(`handleVideoRoutes`, in-process `videoJobs`/`videoBlobs` maps, fixed
`VIDEO_BYTES`, hand-rolled Range handling). Now:

- The shim probes the injected fake once at boot
  (start -> status -> result, collecting the first file's stream) and
  reports `{mode:"fake_provider", bytesBase64, mime}` via
  `POST /__rust_shim/video_override` (env-gated seam, dedicated spawns
  only). Fakes whose video ops die (generate/schema-error fixtures)
  post nothing. `handleVideoRoutes` and all video state were deleted
  from `fetch.ts`.
- Rust owns the lifecycle (`src/routes_misc/media.rs`):
  `generate_video_create` registers a durable fake job
  (`start_fake_video_job`); first `generate_video_get` completes it
  (`complete_fake_video_job`) by storing the reported bytes through the
  normal blob catalog (`put_catalog2_with_blob`), so Range/ETag/304
  content serving is the existing Rust `blob_content` path. Job records
  persist in the new `video_jobs` DB table (`src/storage.rs`
  `put/get/delete_video_job`; production OpenRouter jobs remain
  in-memory), so a restart over the same DB reads the finished job
  back. A completed fake job whose blob row was deleted reads 404
  (upstream delete-removes-job semantics).
- Tests: `official_events.rs::video_override_seam_fake_provider_lifecycle`
  (create/complete/Range/304/delete/unknown legs) and
  `storage::tests::video_job_record_roundtrip`.

## Verification

- `scripts/upstream-c.sh video-generate`: **2 pass / 0 fail** (34 expect
  calls), including restart read-back and blob-delete legs.
- `cargo test --locked --tests`: **1790 passed / 0 failed / 9 ignored**
  (`/tmp/opencode/r48e-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **36/36**
  (`/tmp/opencode/r48e-a.log`, `r48e-b.log`, `r48e-c.log`).
- `scripts/official-full.sh --check`: OK (69 embedded = 69 on disk).
- Shim snapshot regenerated in `docs/r48-shim.diff` (no
  `handleVideoRoutes`/`VIDEO_BYTES` remains).

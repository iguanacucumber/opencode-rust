# CI

Workflow: `.github/workflows/official-tests.yml` ("Official test suite").

## Triggers and jobs

- Runs on pushes to `main`, pull requests, and manual `workflow_dispatch`.
- `official` job: installs stable Rust, builds the official-derived test binaries, and runs `scripts/official-pass-rate.sh` with `CARGO_BUILD_JOBS=2`.
- `cargo-test` job: installs Rust 1.91.0 (the Cargo MSRV), checks `cargo fmt --all -- --check`, and runs `cargo test --locked` with `CARGO_BUILD_JOBS=2` and `RUST_TEST_THREADS=2`.
- Permissions are read-only; the workflow does not commit back to the repository.
- Concurrency is grouped per ref with `cancel-in-progress: true`.

## Official-derived suites

`tests/official_*.rs` are black-box suites ported from upstream `packages/server/test` (v2.7.0). They spawn isolated Rust servers on distinct fixed ports with temporary databases and directories, and are safe to run concurrently.

`scripts/official-pass-rate.sh` runs each suite separately, parses the final `test result:` line, and reports passed / failed / pending counts. It exits non-zero if any active test fails. When `README.md` contains the `OFFICIAL-TESTS` markers, the script also replaces only that section in the working copy.

## Local checks

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked
cargo test --locked
scripts/official-pass-rate.sh
python3 scripts/route-coverage.py --check
```

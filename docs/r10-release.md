# R10 — release-readiness checklist

Round 10, subagent 32/32 (docs only). Mechanical gate list from repo state
at write time. Run top to bottom; record exit code + artifact per row.
Do not edit code to pass a row without a separate task.

Repo-state snapshot (re-check before gating — it moves):

- HEAD `ac26806` (`feat(official): round-9 media/blob, real PTY, shim env, B 23/42`).
- Worktree **dirty at write time**: 8 modified `src/*.rs`
  (`events`, `location_tracker`, `oauth_callback`, `pairing`,
  `providers/go`, `providers/openrouter`, `session`, `storage`) +
  untracked `tests/official_r10.rs`. Every result below is void until
  the tree is committed or reverted.
- `Cargo.toml`: version `0.1.0`, edition 2024, `rust-version = "1.85"`,
  release profile opt-3 / fat LTO / `panic=abort` / strip.
- `README.md` pass-rate section at write time: **100.0% (148/148 active,
  97 pending)**, 9 suites listed. `tests/official_*.rs` on disk: **10**
  files (`official_r10.rs` not yet in the README table — see §3).
- Route coverage re-verified at write time: 212/212 registered (§5).

Verified scripts (all exist, executable — `ls -l scripts/`):

| Script | Purpose |
|---|---|
| `scripts/official-pass-rate.sh` | run `tests/official_*.rs`, rewrite README section |
| `scripts/upstream-a.sh` | real upstream A-class `bun test` via shim (port 14301) |
| `scripts/upstream-b.sh` | real upstream B-run `bun test` via shim (port 14311) |
| `scripts/route-coverage.py` | OpenAPI spec vs axum `.route(...)` registrations |
| `scripts/bench-release.sh` | release binary RSS / startup / latency TSV |
| `scripts/bench.sh` | debug binary variant (not the release gate) |

Do not reference `scripts/conformance.sh` (named in
`docs/PARITY-CONTRACT.md`): it does **not** exist in this repo.

## 0. Tree + toolchain gate

- [ ] `git status --porcelain` → **empty** (commit or revert the dirty
      `src/*` + untracked `tests/official_r10.rs` first).
- [ ] `rustc --version` → ≥ 1.85 (edition 2024 requirement).
- [ ] `cargo --version` recorded in release notes.

## 1. `cargo test` gate (not covered by CI)

CI (`.github/workflows/official-tests.yml`) runs only the official
suites via `scripts/official-pass-rate.sh` — it never runs a bare
`cargo test` (`docs/CI.md` §Known limits). Non-official tests
(unit tests in `src/`, `tests/conformance.rs`) gate only here.

```sh
CARGO_BUILD_JOBS=2 cargo test 2>&1 | tee /tmp/opencode/r10-cargo-test.log
echo "exit:$?"   # must be 0; every suite line "test result: ok"
```

- [ ] Exit 0, zero failures across unit + `conformance` + `official_*`.
- [ ] Non-blocking (lints are `warn`, `Cargo.toml` `[lints.clippy]`
      pedantic=warn): `cargo fmt --check`, `cargo clippy --all-targets`.
      Record output; fix only if release policy says `-D warnings`.

## 2. Official pass-rate script

```sh
./scripts/official-pass-rate.sh
echo "exit:$?"              # 0 iff every active test passed
git diff -- README.md       # section between OFFICIAL-TESTS markers
```

Expectations (script behaviour, `docs/CI.md` §Pass-rate definition):

- Runs **each** `tests/official_*.rs` separately (`cargo test --test <name>`):
  at write time that glob is 10 files incl. `official_r10.rs`.
  **Known trap:** `official_r10.rs` header states some tests are
  expected-red until r10-1 targets land (notably session-diff
  `field:"from"`). Exit ≠ 0 there is a schedule decision, not a
  script bug — resolve before release, do not waive silently.
- Pass rate = `passed / (passed + failed)`; `ignored` = pending,
  excluded from denominator. "100%" with pending remaining is the
  normal shape (97 pending at write time). Quote both numbers.
- Unparseable/missing `test result:` line counts as 1 failure
  (compile failure fails the run).
- Script **mutates `README.md`** between the markers (and writes
  `/tmp/official-section.md` + a `mktemp` log). Commit the diff as
  part of the release, or discard: `git checkout -- README.md`.

## 3. Upstream A/B scripts (real `bun test`, local only — not in CI)

Prerequisites (script preflight exits 2 if missing): `bun`, `curl`,
`awk`, upstream checkout at `/tmp/opencode/upstream/packages/server`
(default `UPSTREAM_SERVER_DIR`; 69 `*.test.ts` files present at write
time), debug binary `target/debug/opencode-rust` or `--build`.

```sh
scripts/upstream-a.sh --build            # 19 files, port 14301
echo "exit:$?"                           # 0 all pass / 1 any fail / 2 harness error
scripts/upstream-b.sh --build            # 13 files, port 14311
echo "exit:$?"                           # same codes; JSONL in printed tmp/results.json
# single file:  scripts/upstream-a.sh --build config session-update
```

Recorded baselines to compare against — **re-run, do not quote stale**:

- A-class last full run: **42/44 pass** (17/19 files), 2 fails
  shim-structural, not Rust HTTP parity: `automation.test.ts` test 3,
  `heap-dump.test.ts` test 2 (`docs/upstream-shim.md`,
  `docs/PORTING.md`). Expect exit 1 with exactly those 2 fails if
  unchanged; any *new* fail is a release blocker.
- B-run last recorded runs disagree across docs (r7-end 19/42 in
  `docs/UPSTREAM-TESTS.md`; round-8 20/42 in `docs/PORTING.md`;
  round-9 commit message "B 23/42"). The B denominator is 42 tests /
  13 files. Fresh run output (Markdown table + `results.json`) is the
  only quotable number; paste it into release notes.
- `model.test.ts` runs in **both** A and B — do not sum A+B.
- Fresh DB per file; stale listener on the port is `fuser -k`'d by the
  script. Per-file logs stay in the printed temp dir.

## 4. Route coverage

```sh
python3 scripts/route-coverage.py --check   # exit 1 iff any spec op MISSING
echo "exit:$?"
python3 scripts/route-coverage.py           # regenerates docs/route-coverage.md
git diff -- docs/route-coverage.md
```

- [ ] Exit 0. Expectation at write time (re-verified):
      **212 ops / 171 paths spec, 212 registered (100.0%), 0 missing**,
      172 `.route(...)` registrations / 216 method bindings in
      `src/main.rs` + `src/routes_misc.rs` (`docs/spec/openapi.json`).
- [ ] Regenerated `docs/route-coverage.md` committed if it changed.
- [ ] Honesty: registration = normalized path + method present.
      It is **not** behavioural parity (PORTING.md round-8 caveat;
      B-class residuals sit behind registered routes).

## 5. `bench-release.sh` expectations

```sh
scripts/bench-release.sh            # builds release first (CARGO_BUILD_JOBS default 2)
scripts/bench-release.sh --skip-build   # only with a just-built binary
```

Behaviour (`scripts/bench-release.sh` header): requires `curl awk ps
sha256sum nice date`; default binary `target/release/opencode-rust`
(`OPENCODE_RUST_BIN` overrides), port 14201 (`BENCH_PORT`); polls
`/api/info` up to 30 s for startup; prints one TSV header + one data
row: `idle_rss_kb startup_ms model_n=100 model_avg/p95/min/max_ms
info_n=100 info_avg/p95/min/max_ms binary_size_bytes binary_sha256
binary port build_jobs skip_build`.

- [ ] Exit 0, binary sha256 recorded in release notes + `docs/PERF.md`.
- [ ] Compare order-of-magnitude against last published release row
      (round-4, `docs/PERF.md`): idle RSS 88,652 KiB, startup 591 ms,
      `/api/model` avg 2.72 ms / p95 3.35 ms, `/api/info` avg 0.15 ms,
      binary 7,679,320 B. Those describe an older binary — a fresh
      row from the current tree is required, not a copy.
- [ ] RSS caveat (round-8 probe): idle RSS is sampled 0.2 s after
      ready, mid-background-catalog-refresh under the lazy design,
      so it can under-read steady state (~101–116 MiB post-refresh
      in the round-8 debug probe). If the row looks anomalously
      low, say so; do not quote it as steady idle without a
      post-refresh sample.
- [ ] Lazy bind-first startup is measured only warm-debug
      (~39 ms, round 8); release startup from this run is the
      first release figure for it. Machine load noise applies —
      no exact-ms claims.

## 6. CI bot README race — resolution procedure

Sole workflow: `.github/workflows/official-tests.yml` ("Official test
suite", `docs/CI.md`). Mechanisms already in place:

- `concurrency: official-tests-${{ github.ref }}`, `cancel-in-progress: true`
  — a newer run on the same ref cancels the older one (race dampener).
- Bot commit step (`contents: write`) runs **only** on push to `main`;
  `git diff --quiet -- README.md` guard skips no-op commits; commit
  message `docs: update official test suite pass rate [skip ci]`
  breaks the push→run→bot-push loop. PR / `workflow_dispatch` runs
  never commit (README rewritten in ephemeral runner only).

Race resolution (workflow has **no retry** — plain `git push`):

- [ ] Before pushing `main`: `git fetch origin && git pull --rebase`
      — picks up any bot `[skip ci]` commit that landed meanwhile.
- [ ] If the bot step fails with non-fast-forward (rejected push):
      re-run the workflow (`gh run rerun <id>` or Actions →
      Re-run jobs), or pull --rebase, re-run §2 locally, and push
      the README section in your own commit. Do not force-push.
- [ ] **Red-run caveat (as written in YAML):** under Actions' `bash -e`,
      `echo "exit_code=$?" >> "$GITHUB_OUTPUT"` is unreachable when
      `official-pass-rate.sh` exits non-zero → `exit_code` empty →
      bot README commit skipped on a red `main` push, job still
      fails. On a red run do **not** expect the README update;
      fixing needs a workflow edit (capture via `||`), out of scope
      for this checklist.
- [ ] Verify: `gh run list --workflow official-tests.yml --limit 5`
      → latest `main` run `success`, README section date/numbers
      match the local §2 run.

## 7. Live Go key blocker

- [ ] `OPENCODE_API_KEY` present in the release environment.
      Verified **unset** in this environment at write time
      (`OPENROUTER_API_KEY` also unset) — live Go smoke is blocked,
      per `docs/PORTING.md` ("OAuth credential not reused").
      The key is never committed and CI does not set it
      (workflow env: only `CARGO_BUILD_JOBS=2`).

```sh
export OPENCODE_API_KEY=...   # personal/service key, shell-only
cargo build --release
OPENCODE_RUST_PORT=4096 target/release/opencode-rust &
curl -fsS localhost:4096/api/info
curl -fsS localhost:4096/api/model
# then: one opencode-go session create -> prompt -> assistant reply
# persisted (message list) — record pass/fail + model id, no key logged
```

- [ ] Release notes state Go live smoke as PASS (with date) or
      explicitly **pending — blocked on `OPENCODE_API_KEY`**.
      Never claim live Go verified without this run.

## 8. Known honesty caveats (carry into release notes verbatim)

- **Persistent-PTY snapshot/read report honest empties.** Handlers are
  backed by `PtyHub` + static `PERSISTENT_PTYS` metadata; hub children
  spawn with null output, so snapshot/read return empties.
  `PersistentPtyHub` exists in `AppState` but is not yet the backing
  store for the routes (`docs/PORTING.md` PTY rows). PTY WS resize is
  recorded without ioctl; stdio shell only.
- **No plugin JS runtime.** Plugin routes exist with parity shapes,
  but no plugin JavaScript is executed (plugin list is a stub);
  artifact/plugin-provider upstream cases are not runnable
  (`docs/PARITY-CONTRACT.md` "Deliberately not ported (yet)",
  `docs/PORTING.md` Follow-ups, `docs/r4-bc-feasibility.md`).
- Adjacent, same honesty class: route registration ≠ behavioural
  parity (§4); official "100%" excludes pending/ignored (§2);
  upstream B residuals remain behind registered routes (§3);
  space sync is in-memory only, no persistence (`docs/PORTING.md`).

## 9. Sign-off

| Gate | Command (§) | Exit must be | Artifact to commit / record |
|---|---|---|---|
| Tree clean | `git status --porcelain` (§0) | empty | — |
| Rust tests | `cargo test` (§1) | 0 | log summary in notes |
| Official pass rate | `scripts/official-pass-rate.sh` (§2) | 0 | `README.md` section diff |
| Upstream A | `scripts/upstream-a.sh --build` (§3) | 0, or 1 = only the 2 known shim-structural fails | results table in notes |
| Upstream B | `scripts/upstream-b.sh --build` (§3) | record fresh pass/fail of 42 | table + `results.json` path |
| Route coverage | `python3 scripts/route-coverage.py --check` (§4) | 0 (212/212) | `docs/route-coverage.md` if changed |
| Release bench | `scripts/bench-release.sh` (§5) | 0 | TSV row + sha256 in `docs/PERF.md` |
| CI | `gh run list --workflow official-tests.yml` (§6) | latest main run success | run id in notes |
| Live Go smoke | §7 curls + session prompt | pass, or declared blocked | date + model id, never the key |
| Caveats | §8 | — | PTY-snapshot + plugin-runtime lines in notes |

No tag/publish script exists in `scripts/` (verified listing above);
versioning/tagging from `Cargo.toml` `0.1.0` is a manual step outside
this checklist.

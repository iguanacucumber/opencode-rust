# Round24-5 — Packaging Verification

Date: 2026-12-13 (UTC times below)
Result: **PASS** — release rebuild, packaging (`--skip-build`, plus one
`--tar` run to a temp dir), checksum verification, packaged-binary boot,
`/api/info`, and packaged-client `models` all succeeded. No script bug
found; no script edits made.

## HEAD vs dirty-tree caveat (read first)

- HEAD at verification: `9d032f25f62d27e82b540a32ed8ab722db68ed86` (`main`)
- Pre-build `git status --porcelain`: clean (0 entries)
- Post-build tree: **dirty** — parallel agents edited the tree during the
  build window:
  - `src/types.rs` modified 13:32:29 +0400, `src/session.rs` modified
    13:32:52 +0400 (build ran 09:32:01Z–09:33:27Z = 13:32:01–13:33:27 +0400)
  - `docs/PORTING.md` modified later, 13:34:03 +0400 (after the build)
- Therefore the binary **represents the working tree as read during the
  build, not a commit**. It cannot be asserted byte-identical to a clean
  build of HEAD `9d032f2`, nor necessarily to the final dirty tree (the
  `src/*` edits landed mid-build). What *is* guaranteed: the packaged
  binary is byte-identical to `target/release/opencode-rust` (same
  sha256, below), and all boot/client checks ran against that packaged
  copy. A reproducible HEAD-only artifact would require a clean-tree
  rebuild.

## Commands run

```sh
# Inspect state
git rev-parse HEAD
git status --porcelain

# Rebuild release under flock (only permitted build path; ~85s)
flock -w 900 /tmp/opencode/cargo-bench.lock \
  bash -c 'CARGO_BUILD_JOBS=2 nice cargo build --release --locked'
# -> Finished release profile in 1m 25s, exit 0
# -> 2 pre-existing dead_code warnings (split_wait_flag, event_matches_filter)

# Package (no build; prebuilt binary from the flock build above)
BIN=target/release/opencode-rust DIST_DIR=/tmp/opencode/r24-dist \
  scripts/package-release.sh --skip-build
# -> exit 0; package dir opencode-rust-0.1.0-x86_64-unknown-linux-gnu/

# Verify checksums in the package dir
(cd /tmp/opencode/r24-dist/opencode-rust-0.1.0-x86_64-unknown-linux-gnu \
  && sha256sum -c SHA256SUMS)
# -> opencode-rust: OK / README.txt: OK

# Run once with --tar to the same temp dist dir
BIN=target/release/opencode-rust DIST_DIR=/tmp/opencode/r24-dist \
  scripts/package-release.sh --skip-build --tar
# -> exit 0; created opencode-rust-0.1.0-x86_64-unknown-linux-gnu.tar.gz
# -> sha256sum -c SHA256SUMS re-run in package dir: OK / OK

# Extra: verify the tarball itself end-to-end
tar -xzf /tmp/opencode/r24-dist/opencode-rust-0.1.0-x86_64-unknown-linux-gnu.tar.gz \
  -C /tmp/opencode/r24-tar-verify
(cd /tmp/opencode/r24-tar-verify/opencode-rust-0.1.0-x86_64-unknown-linux-gnu \
  && sha256sum -c SHA256SUMS)
# -> opencode-rust: OK / README.txt: OK

# Boot packaged binary (temp DB, port 14390; password/API-key env unset)
OPENCODE_RUST_PORT=14390 OPENCODE_RUST_HOST=127.0.0.1 \
OPENCODE_RUST_DB=/tmp/opencode/r24-packaging-test/opencode-rust.db \
OPENCODE_RUST_DIRECTORY="$PWD" \
  /tmp/opencode/r24-dist/opencode-rust-0.1.0-x86_64-unknown-linux-gnu/opencode-rust \
  >/tmp/opencode/r24-packaging-test/server.log 2>&1 &

# Server API check
curl -s -o info.json -w '%{http_code}' http://127.0.0.1:14390/api/info
# -> 200

# Packaged client against the live packaged server
/tmp/opencode/r24-dist/opencode-rust-0.1.0-x86_64-unknown-linux-gnu/opencode-rust \
  --server http://127.0.0.1:14390 models
# -> exit 0

# Clean shutdown
kill <server-pid>   # SIGTERM; process stopped, port 14390 free afterwards
```

## Sizes and hashes

| Artifact | Bytes | Human | sha256 |
|---|---|---|---|
| `target/release/opencode-rust` (= packaged `opencode-rust`) | 10,627,192 | 10.13 MiB (10.63 MB) | `312fbff294c1be3fea77a23dec017d2e9a4623b72974eb621378553a1d2c924f` |
| `opencode-rust-0.1.0-x86_64-unknown-linux-gnu.tar.gz` | 4,862,503 | 4.64 MiB (4.86 MB) | `ecf8a22ea3816123b4a892f37d148f53b55bca213871e73a16747502b06caf9a` |
| packaged `README.txt` | 3,615 | 3.5 KiB | `d1cb1179b65a0ce016e7d382bf64ac9fdcfcdbb08728f83586d029186ba52677` |
| packaged `SHA256SUMS` | 157 | 157 B | — |

Package dir contents (exactly as scripted): `opencode-rust` (755),
`README.txt`, `SHA256SUMS`. Tarball lists the same three files under
`opencode-rust-0.1.0-x86_64-unknown-linux-gnu/`. Package version `0.1.0`,
triple `x86_64-unknown-linux-gnu` (from `rustc -vV` host).

## Boot / client results

- Port 14390 confirmed free before boot.
- Server log: `opencode-rust listening on http://127.0.0.1:14390
  db=/tmp/opencode/r24-packaging-test/opencode-rust.db`
- `GET /api/info` → HTTP **200**, body:
  `{"capabilities":{"persistentPty":true},"hostname":"localhost","paths":{"tmp":"/tmp/opencode"},"pid":1009106,"urls":["http://127.0.0.1:14390"],"version":"0.1.0"}`
- Packaged client `models` → **exit 0**, 415 lines / 14,232 bytes on
  stdout (first entries `opencode-go/beam-contributor`, …), empty stderr.
- Shutdown: SIGTERM sent; wait exit 143 (128+SIGTERM, expected); process
  confirmed stopped and port 14390 free after kill.
- No secrets were needed or printed (no API keys / passwords set).

## Notes

- Builds used only the flock + `CARGO_BUILD_JOBS=2 nice` path; packaging
  used `--skip-build` against that binary as instructed, both without
  and (once) with `--tar`, always into temp `DIST_DIR=/tmp/opencode/r24-dist`
  (repo `dist/` untouched).
- No `scripts/package-release.sh` bug found; script unmodified.
- Only new file owned by this round: this document
  (`docs/r24-packaging.md`). Parallel agents' dirty edits
  (`src/session.rs`, `src/types.rs`, `docs/PORTING.md`) are theirs and
  were not touched.

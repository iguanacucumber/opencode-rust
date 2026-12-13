# R21-10 — release packaging

Round 21, task 10 (script + this doc only; no `src/` changes, no
`cargo build` performed during validation). The script packages the
existing single multi-call `opencode-rust` binary — server by default,
bundled CLI client for `info`/`models`/`sessions`/`new`/`chat`/`run` —
into a versioned directory with a quickstart README and checksums.

Files owned by this task: `scripts/package-release.sh`,
`docs/r21-packaging.md`.

## Usage

```sh
# Build (under flock) and package into dist/ (default):
scripts/package-release.sh

# Package an existing release binary without building (dry-run form):
BIN=target/release/opencode-rust DIST_DIR=/tmp/opencode/r21-dist \
  scripts/package-release.sh --skip-build

# Also create dist/<package>.tar.gz (otherwise only the tar command is printed):
scripts/package-release.sh --tar
```

| Flag / env | Meaning |
|---|---|
| `--skip-build` | Do not run cargo; package the binary at `$BIN` as-is. |
| `--tar` | Create `<package>.tar.gz` next to the package dir. Without it, no tarball is created and the exact `tar -czf …` command is printed as a hint. |
| `-h` / `--help` | Print script usage (exit 0). Unknown arguments exit 2. |
| `BIN` (fallback `OPENCODE_RUST_BIN`) | Source binary. Default `target/release/opencode-rust`. Relative paths resolve against the repo root. This is the dry-run override. |
| `DIST_DIR` | Parent directory for the package dir. Default `<repo>/dist`. Relative paths resolve against the repo root. |
| `TARGET_TRIPLE` | Triple used in the package dir name. Default: `rustc -vV` host triple. Labels the directory only — cross-packaging means pointing `BIN` at a binary built for that triple (see Notes). |

## What the script does

1. Resolves the repo root from `BASH_SOURCE` (works from any cwd),
   parses flags/env, and preflights `awk`/`sha256sum` always, `flock`
   when building, `tar` when `--tar` is given.
2. Reads the version from the `[package]` `version` key in
   `Cargo.toml` (currently `0.1.0`).
3. Unless `--skip-build`, builds under flock, exactly:

   ```sh
   flock /tmp/opencode/cargo-bench.lock bash -c 'CARGO_BUILD_JOBS=2 cargo build --release --locked'
   ```

   run from the repo root (`/tmp/opencode` is created if missing).
4. Recreates `dist/opencode-rust-<version>-<target-triple>/` from
   scratch (only that derived package dir is removed), copies the
   binary in as `opencode-rust` (mode `0755`, canonical name regardless
   of the source file name), and generates `README.txt`.
5. Writes `SHA256SUMS` inside the package dir with bare filenames
   (`opencode-rust`, then `README.txt`), so it verifies after the dir
   is moved or extracted anywhere:

   ```sh
   (cd <package-dir> && sha256sum -c SHA256SUMS)
   ```

6. Prints the package path, contents, verify command, and the tar
   command. With `--tar` it runs that command:
   `tar -czf <DIST_DIR>/<package>.tar.gz -C <DIST_DIR> <package>`.

Output layout:

```text
dist/opencode-rust-<version>-<target-triple>/
├── opencode-rust   # server + CLI client, one multi-call binary
├── README.txt      # quickstart: serve + client examples, OPENCODE_RUST_* env vars
└── SHA256SUMS      # sha256 of opencode-rust and README.txt
```

`README.txt` covers: checksum verification; serving (`./opencode-rust`,
`./opencode-rust serve`, `./opencode-rust --port 4096`, plus
`curl /api/info` / `curl /api/model` checks); provider keys
(`OPENCODE_API_KEY`, `OPENROUTER_API_KEY`); client examples
(`info`, `models`, `sessions`, `new`, `chat`, `run`, the `client`
keyword form, `--server`, `--password`); and the `OPENCODE_RUST_*`
variables — server (`OPENCODE_RUST_PORT`/`HOST`/`DIRECTORY`/`DB`/
`PASSWORD`/`VERSION`/`CHANNEL`/`MAX_STEPS`, noting the
`OPENCODE_SERVER_PASSWORD`/`OPENCODE_PASSWORD` server fallbacks) and
client (`OPENCODE_RUST_URL`, `OPENCODE_RUST_PASSWORD`,
`OPENCODE_RUST_CLIENT_TIMEOUT_SECS`) — with defaults. It also warns
there is no server `--help`: any non-client argument (including
`--help`, and no arguments) boots the server; client usage is
`./opencode-rust client --help`.

## Verification (dry run, 2026-12-13)

Validation reused the prebuilt `target/release/opencode-rust`; no
cargo build was run. Temp root: `/tmp/opencode/r21-packaging-test`
(`DIST_DIR` override — no repo `dist/` was created by this task).

Reproduction sketch:

```sh
bash -n scripts/package-release.sh
BIN=$PWD/target/release/opencode-rust \
DIST_DIR=/tmp/opencode/r21-packaging-test/dist \
  scripts/package-release.sh --skip-build
(cd /tmp/opencode/r21-packaging-test/dist/opencode-rust-0.1.0-x86_64-unknown-linux-gnu \
  && sha256sum -c SHA256SUMS)
```

Results:

| Check | Result |
|---|---|
| `bash -n scripts/package-release.sh` | OK (exit 0) |
| Unknown flag `--nope` | usage to stderr, exit 2 |
| `--skip-build` dry run with `BIN` + temp `DIST_DIR` | exit 0; package `opencode-rust-0.1.0-x86_64-unknown-linux-gnu/` (version from `Cargo.toml`, triple from `rustc -vV` host) |
| Contents | exactly 3 files: `opencode-rust` (executable, 10,515,832 B), `README.txt`, `SHA256SUMS`; no tarball after the default run (hint only) |
| `sha256sum -c SHA256SUMS` (inside package dir) | `opencode-rust: OK`, `README.txt: OK` |
| Packaged vs source binary sha256 | identical: `00f0a47e9b4070acc8846c41ba025e5f200986475ba81fdf164882d030b8606a` |
| `README.txt` spot checks | contains serve/client examples, `sha256sum -c`, version/triple, and `OPENCODE_RUST_PORT`/`DB`/`PASSWORD`/`URL`/`CLIENT_TIMEOUT_SECS` |
| Packaged `info` against a dead server (`--server http://127.0.0.1:1 info`) | exit 1, clean one-liner `error: request to http://127.0.0.1:1/api/info failed: …`; no panic/backtrace |
| Packaged binary, no args (temp `OPENCODE_RUST_DB`/`DIRECTORY`, port 17421) | boots; `curl /api/info` → `{"version":"0.1.0",…}`; packaged `info` client vs live server exit 0; killed cleanly (wait exit 143 = SIGTERM) |
| Packaged binary with `--help` (port 17422) | boots the server (same `/api/info`); i.e. `--help`-as-server, not help text — as warned in `README.txt`. Also confirmed under `timeout 2` (port 17423): exit 124 with `opencode-rust listening on http://127.0.0.1:17423` in the log |
| `--tar` re-run into the temp dist | exit 0; `<package>.tar.gz` (4,810,619 B) created next to the package dir; `tar -tzf` lists the package dir + the 3 files; extracted copy passes `sha256sum -c SHA256SUMS` |

## Notes / limits

- **No cross-compile logic.** The triple defaults to the build host
  (here `x86_64-unknown-linux-gnu`; the prebuilt binary is ELF x86-64,
  dynamically linked). `TARGET_TRIPLE` only relabels the package dir;
  for a non-host package, build that binary yourself and point `BIN`
  at it (with `--skip-build`).
- **Stale tarballs are left alone.** A non-`--tar` run recreates only
  the package dir; a `<package>.tar.gz` from an earlier `--tar` run in
  the same `DIST_DIR` remains until overwritten by `--tar` or removed
  manually.
- **`SHA256SUMS` does not cover the tarball** (created afterwards,
  outside the package dir). Checksum the `.tar.gz` separately if
  publishing it.
- `dist/` is not in `.gitignore` (out of scope for this task — only
  the two owned files were added): with the default `DIST_DIR`, do
  not commit the generated `dist/` tree inadvertently.

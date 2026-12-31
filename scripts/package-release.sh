#!/usr/bin/env bash
# Package a release tree for opencode-rust: the single multi-call binary
# (server + bundled CLI client), a README.txt quickstart, and SHA256SUMS.
# Builds the release binary under flock unless --skip-build.
# Prints the tar command to run; creates the tarball only with --tar.
#
# Usage: scripts/package-release.sh [--skip-build] [--tar]
# Env: BIN / OPENCODE_RUST_BIN  source binary (default
#        target/release/opencode-rust; relative paths resolve against
#        the repo root; with --skip-build this is the dry-run hook)
#      DIST_DIR      parent dir for the package dir (default
#        <repo>/dist; relative paths resolve against the repo root)
#      RELEASE_VERSION package label override (default Cargo.toml version)
#      TARGET_TRIPLE target triple for the package dir name (default:
#        rustc host triple; labels the dir only, it does not select a
#        different build/target directory -- point BIN at the binary
#        for that triple when cross-packaging)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKIP_BUILD=0
CREATE_TAR=0

usage() {
	printf 'usage: %s [--skip-build] [--tar]\n' "$0" >&2
	printf '  --skip-build  do not cargo build; package the existing binary at $BIN\n' >&2
	printf '  --tar         also create <package>.tar.gz next to the package dir\n' >&2
	printf '                (without --tar the tar command is only printed as a hint)\n' >&2
	printf 'env: BIN (or OPENCODE_RUST_BIN; default target/release/opencode-rust)\n' >&2
	printf '     DIST_DIR (default <repo>/dist)\n' >&2
	printf '     TARGET_TRIPLE (default rustc host triple)\n' >&2
}

for arg in "$@"; do
	case "$arg" in
	--skip-build)
		SKIP_BUILD=1
		;;
	--tar)
		CREATE_TAR=1
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		printf 'package-release: unknown argument: %s\n' "$arg" >&2
		usage
		exit 2
		;;
	esac
done

# BIN (preferred) or OPENCODE_RUST_BIN override; relative paths are
# resolved against the repo root so the script works from any cwd.
BIN_RAW="${BIN:-${OPENCODE_RUST_BIN:-target/release/opencode-rust}}"
case "$BIN_RAW" in
/*) BIN="$BIN_RAW" ;;
*) BIN="$ROOT/$BIN_RAW" ;;
esac

DIST_RAW="${DIST_DIR:-dist}"
case "$DIST_RAW" in
/*) DIST_DIR="$DIST_RAW" ;;
*) DIST_DIR="$ROOT/$DIST_RAW" ;;
esac

for cmd in awk sha256sum; do
	command -v "$cmd" >/dev/null 2>&1 || {
		printf 'package-release: %s not found\n' "$cmd" >&2
		exit 1
	}
done
if [ "$SKIP_BUILD" != 1 ]; then
	command -v flock >/dev/null 2>&1 || {
		printf 'package-release: flock not found (needed to build under lock)\n' >&2
		exit 1
	}
fi
if [ "$CREATE_TAR" = 1 ]; then
	command -v tar >/dev/null 2>&1 || {
		printf 'package-release: tar not found (needed for --tar)\n' >&2
		exit 1
	}
fi

# Version from Cargo.toml: the [package] version key (first match there).
CARGO_VERSION="$(awk '
	/^\[package\]/ { inpkg=1; next }
	/^\[/ { inpkg=0 }
	inpkg && /^version[ \t]*=/ {
		line=$0
		sub(/^version[ \t]*=[ \t]*/, "", line)
		gsub(/[" \t\r]/, "", line)
		print line
		exit
	}
' "$ROOT/Cargo.toml")"
if [ -z "$CARGO_VERSION" ]; then
	printf 'package-release: could not parse [package] version from %s/Cargo.toml\n' "$ROOT" >&2
	exit 1
fi
VERSION="${RELEASE_VERSION:-$CARGO_VERSION}"

# Target triple: TARGET_TRIPLE override, else rustc host (`rustc -vV`).
TRIPLE="${TARGET_TRIPLE:-}"
if [ -z "$TRIPLE" ]; then
	command -v rustc >/dev/null 2>&1 || {
		printf 'package-release: rustc not found and TARGET_TRIPLE unset\n' >&2
		exit 1
	}
	TRIPLE="$(rustc -vV | awk '/^host:/ { print $2; exit }')"
fi
case "$VERSION" in
'' | *[!A-Za-z0-9._-]*)
	printf 'package-release: implausible version: %s\n' "$VERSION" >&2
	exit 1
	;;
esac
case "$TRIPLE" in
'' | *[!A-Za-z0-9._-]*)
	printf 'package-release: implausible target triple: %s\n' "$TRIPLE" >&2
	exit 1
	;;
esac

if [ "$SKIP_BUILD" != 1 ]; then
	printf 'package-release: building release under flock (/tmp/opencode/cargo-bench.lock)...\n' >&2
	mkdir -p /tmp/opencode
	(cd "$ROOT" && flock /tmp/opencode/cargo-bench.lock bash -c 'CARGO_BUILD_JOBS=2 cargo build --release --locked')
fi

if [ ! -x "$BIN" ]; then
	printf 'package-release: binary not found or not executable: %s\n' "$BIN" >&2
	printf 'package-release: build first (cargo build --release --locked) or set BIN / pass --skip-build with a prebuilt binary\n' >&2
	exit 1
fi

PKG_NAME="opencode-rust-$VERSION-$TRIPLE"
PKG_DIR="$DIST_DIR/$PKG_NAME"
case "$PKG_DIR" in
"$DIST_DIR"/opencode-rust-*)
	;;
*)
	printf 'package-release: refusing unexpected package dir: %s\n' "$PKG_DIR" >&2
	exit 1
	;;
esac

# Recreate the package dir cleanly so stale files never leak into a release.
mkdir -p "$DIST_DIR"
rm -rf "$PKG_DIR"
mkdir -p "$PKG_DIR"

# One bundled multi-call binary: server by default, CLI client for
# info/models/sessions/new/chat/run (see README.txt). Always installed
# under the canonical name regardless of the source file name.
cp "$BIN" "$PKG_DIR/opencode-rust"
chmod 0755 "$PKG_DIR/opencode-rust"

cat >"$PKG_DIR/README.txt" <<EOF
opencode-rust $VERSION ($TRIPLE)
================================

Unofficial Rust rewrite of the OpenCode server (V2 HTTP API). Not
affiliated with Anomaly / OpenCode. MIT licence.

This package contains a single multi-call binary:

  opencode-rust   server + bundled CLI client (nothing else to install)
  README.txt      this file
  SHA256SUMS      checksums of opencode-rust and README.txt

Verify the download first (from inside this directory):

  sha256sum -c SHA256SUMS

Server (quickstart)
-------------------
No arguments boots the server on 127.0.0.1:4096:

  ./opencode-rust
  ./opencode-rust serve
  ./opencode-rust --port 4096

Note: there is no server --help; "--help" (any non-client argument)
also boots the server. For client usage run: ./opencode-rust client --help

Check it is up, in another terminal:

  curl -s http://127.0.0.1:4096/api/info
  curl -s http://127.0.0.1:4096/api/model | head -c 200

Provider keys come from the environment (or the credential API):

  export OPENCODE_API_KEY=...       # OpenCode Go
  export OPENROUTER_API_KEY=...     # OpenRouter
  export AI_GATEWAY_API_KEY=...     # Vercel AI Gateway / Token Pass
  export REFUSELESS_API_KEY=...     # Refuseless AI

CLI client (same binary, talks to a running server)
---------------------------------------------------
  ./opencode-rust info                                   # GET /api/info
  ./opencode-rust models                                 # GET /api/model
  ./opencode-rust sessions                               # GET /api/session
  ./opencode-rust new [title]                            # create session, print id
  ./opencode-rust chat <sessionID> <text...>             # prompt, wait for reply
  ./opencode-rust run <text...>                          # new session + prompt, wait
  ./opencode-rust client info                            # "client" keyword form
  ./opencode-rust --server http://127.0.0.1:4096 info    # explicit server URL
  ./opencode-rust --password <pw> info                   # basic-auth password

Environment variables: server (OPENCODE_RUST_*)
-------------------------------------------------
  OPENCODE_RUST_PORT        bind port (default 4096; env wins over --port)
  OPENCODE_RUST_HOST        bind host (default 127.0.0.1)
  OPENCODE_RUST_DIRECTORY   served project directory (default current directory)
  OPENCODE_RUST_DB          SQLite DB path (default \$XDG_DATA_HOME/opencode-rust/opencode-rust.db, else ~/.local/share/opencode-rust/opencode-rust.db)
  OPENCODE_RUST_PASSWORD    require Basic opencode:<password> on /api/*
                            (server also accepts OPENCODE_SERVER_PASSWORD,
                            OPENCODE_PASSWORD as fallbacks)
  OPENCODE_RUST_VERSION     /api/info version override (default $CARGO_VERSION)
  OPENCODE_RUST_CHANNEL     dev/latest flag-default channel (unset by default)
  OPENCODE_RUST_MAX_STEPS   max provider/tool-loop iterations (default 50)

Environment variables: client (OPENCODE_RUST_*)
-------------------------------------------------
  OPENCODE_RUST_URL                 server base URL (--server wins;
                                    default http://127.0.0.1:4096)
  OPENCODE_RUST_PASSWORD            basic-auth password (user "opencode")
  OPENCODE_RUST_CLIENT_TIMEOUT_SECS max seconds chat/run wait (default 120)

Additional OPENCODE_RUST_* knobs exist for harness/test parity
(OPENCODE_RUST_REGISTER_CWD, OPENCODE_RUST_MEDIA_BLOB,
OPENCODE_RUST_NO_EXECUTION_PLANE, OPENCODE_RUST_GLOBAL_CONFIG_DIR,
OPENCODE_RUST_SYSTEM_CONFIG_DIR, OPENCODE_RUST_RETRY_MAX,
OPENCODE_RUST_TRUST_PEER_HEADER); they are not needed for normal use.

Requires Rust 1.91+ only if rebuilding from source; this prebuilt
binary needs no Bun/Node runtime.
EOF

# Bare filenames, so `sha256sum -c SHA256SUMS` verifies after the
# directory is moved or extracted from a tarball anywhere.
(cd "$PKG_DIR" && sha256sum opencode-rust README.txt >SHA256SUMS)

TAR_NAME="$PKG_NAME.tar.gz"
if [ "$CREATE_TAR" = 1 ]; then
	tar -czf "$DIST_DIR/$TAR_NAME" -C "$DIST_DIR" "$PKG_NAME"
	printf 'package-release: created tarball: %s/%s\n' "$DIST_DIR" "$TAR_NAME"
fi

printf 'package-release: %s %s (%s)\n' "$PKG_NAME" "$VERSION" "$TRIPLE"
printf 'package-release: package dir: %s\n' "$PKG_DIR"
printf 'package-release: contents: opencode-rust README.txt SHA256SUMS\n'
printf 'package-release: verify: (cd %s && sha256sum -c SHA256SUMS)\n' "$PKG_DIR"
if [ "$CREATE_TAR" = 1 ]; then
	printf 'package-release: tar command used: tar -czf %s/%s -C %s %s\n' "$DIST_DIR" "$TAR_NAME" "$DIST_DIR" "$PKG_NAME"
else
	printf 'package-release: tarball not created (pass --tar to create it); tar command:\n'
	printf '  tar -czf %s/%s -C %s %s\n' "$DIST_DIR" "$TAR_NAME" "$DIST_DIR" "$PKG_NAME"
fi

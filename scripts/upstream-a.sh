#!/usr/bin/env bash
# Run upstream A-class server tests against the Rust server via the shim.
# Bash + curl + awk + fuser only. Sequential, nice -n 10 everywhere.
#
# Assumes target/debug/opencode-rust already exists (build nothing by
# default). Pass --build to run `cargo build` first with CARGO_BUILD_JOBS=2.
#
# Usage:
#   scripts/upstream-a.sh [--build] [file ...]
#   file   optional test basenames without .test.ts (e.g. config session-update);
#          default runs every file in FILES
# Env:
#   RUST_TEST_PORT   port for Rust server + RUST_TEST_URL (default 14301)
#   OPENCODE_RUST_BIN  binary path (default <repo>/target/debug/opencode-rust)
#   UPSTREAM_SERVER_DIR  upstream packages/server dir
#                        (default /tmp/opencode/upstream/packages/server)
#
# The shared Rust server on RUST_TEST_PORT is the RUST_TEST_URL fallback for
# shim paths without a per-config-directory dedicated spawn. The bun runs
# also get RUST_BIN=$BIN, so shim dedicated spawns (per make/serveRoutes
# with config.directory) use the same binary as the shared server.
#
# Prints a Markdown results table on stdout; per-file logs + server log
# are kept under the printed temp dir. Exit 1 if any test fails/errors,
# 2 on harness/setup errors, 0 only if every file passes.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
export RUST_BIN="$BIN"
PORT="${RUST_TEST_PORT:-14301}"
BASE="http://127.0.0.1:$PORT"
SERVER_DIR="${UPSTREAM_SERVER_DIR:-/tmp/opencode/upstream/packages/server}"
RUN_DATE="$(date '+%Y-%m-%d %H:%M %Z')"

FILES=(
	automation
	config
	env-secret
	heap-dump
	mcp-route
	message
	permission-duplicate-id
	permission-saved
	push-routes
	session-create
	session-delete-interactions
	session-form
	session-import
	session-move-interactions
	session-unarchive
	session-update
	shell-machine-cwd
	skill
	model
)

BUILD=0
REQUESTED=()
for arg in "$@"; do
	case "$arg" in
	--build) BUILD=1 ;;
	-h | --help)
		printf 'usage: %s [--build] [file ...]\n' "$0" >&2
		printf 'file: test basename without .test.ts (e.g. config session-update); default: all files\n' >&2
		printf 'files: %s\n' "${FILES[*]}" >&2
		printf 'env: RUST_TEST_PORT (default 14301), OPENCODE_RUST_BIN, UPSTREAM_SERVER_DIR\n' >&2
		exit 2
		;;
	-*)
		printf 'upstream-a: unknown argument: %s\n' "$arg" >&2
		exit 2
		;;
	*)
		req="$arg"
		req="${req#./test/}"
		req="${req#test/}"
		req="${req%.test.ts}"
		req="${req%.ts}"
		REQUESTED+=("$req")
		;;
	esac
done

# Optional positional file filter: keep only requested files (in the order
# given, duplicates dropped); unknown names are a setup error (2).
if [ "${#REQUESTED[@]}" -gt 0 ]; then
	FILTERED=()
	for req in "${REQUESTED[@]}"; do
		found=0
		for f in "${FILES[@]}"; do
			if [ "$f" = "$req" ]; then
				found=1
				break
			fi
		done
		if [ "$found" != 1 ]; then
			printf 'upstream-a: unknown test file: %s (choose from: %s)\n' "$req" "${FILES[*]}" >&2
			exit 2
		fi
		dup=0
		for ((i = 0; i < ${#FILTERED[@]}; i++)); do
			if [ "${FILTERED[i]}" = "$req" ]; then
				dup=1
				break
			fi
		done
		if [ "$dup" = 0 ]; then
			FILTERED+=("$req")
		fi
	done
	FILES=("${FILTERED[@]}")
fi

case "$PORT" in
'' | *[!0-9]*)
	printf 'upstream-a: RUST_TEST_PORT must be numeric, got: %s\n' "$PORT" >&2
	exit 2
	;;
esac

if [ "$BUILD" = 1 ]; then
	printf 'upstream-a: building (CARGO_BUILD_JOBS=2, nice -n 10 cargo build)...\n' >&2
	if ! (cd "$ROOT" && CARGO_BUILD_JOBS=2 nice -n 10 cargo build); then
		printf 'upstream-a: cargo build failed\n' >&2
		exit 2
	fi
fi

# --- preflight -------------------------------------------------------------
err() { printf 'upstream-a: %s\n' "$*" >&2; }

if [ ! -x "$BIN" ]; then
	err "binary not found or not executable: $BIN"
	err "build first (cargo build, or run this script with --build)"
	exit 2
fi
command -v curl >/dev/null 2>&1 || {
	err "curl not found"; exit 2
}
command -v bun >/dev/null 2>&1 || {
	err "bun not found"; exit 2
}
command -v awk >/dev/null 2>&1 || {
	err "awk not found"; exit 2
}
if ! command -v fuser >/dev/null 2>&1; then
	err "warning: fuser not found; cleanup will kill by PID only"
fi
if [ ! -d "$SERVER_DIR" ]; then
	err "upstream server dir not found: $SERVER_DIR"
	exit 2
fi
if [ ! -f "$SERVER_DIR/../core/script/test.ts" ]; then
	err "upstream runner not found: $SERVER_DIR/../core/script/test.ts"
	exit 2
fi
for f in "${FILES[@]}"; do
	if [ ! -f "$SERVER_DIR/test/$f.test.ts" ]; then
		err "missing upstream test file: $SERVER_DIR/test/$f.test.ts"
		exit 2
	fi
done

TMP="$(mktemp -d)"
LOGDIR="$TMP/logs"
mkdir -p "$LOGDIR"
RESULTS="$TMP/results.tsv"
: >"$RESULTS"
PID=""

kill_server() {
	if [ -n "$PID" ]; then
		kill "$PID" 2>/dev/null || true
		wait "$PID" 2>/dev/null || true
		PID=""
	fi
	# Sweep anything still holding the test port (children, stale server).
	if command -v fuser >/dev/null 2>&1; then
		fuser -k "${PORT}/tcp" 2>/dev/null || true
	fi
}
cleanup() {
	kill_server
	# TMP (server log, per-file logs, temp DB) intentionally retained
	# for inspection; remove manually when no longer needed.
}
trap cleanup EXIT INT TERM

# Free the test port from any stale server of a previous run.
if curl -fsS -o /dev/null --max-time 2 "$BASE/api/info" 2>/dev/null; then
	err "port $PORT already answering $BASE/api/info; killing stale listener via fuser"
	if command -v fuser >/dev/null 2>&1; then
		fuser -k "${PORT}/tcp" 2>/dev/null || true
	fi
	for _ in $(seq 1 20); do
		curl -fsS -o /dev/null --max-time 1 "$BASE/api/info" 2>/dev/null || break
		sleep 0.1
	done
	if curl -fsS -o /dev/null --max-time 2 "$BASE/api/info" 2>/dev/null; then
		err "port $PORT still answering after fuser -k; refusing to share it"
		exit 2
	fi
fi

# --- start Rust server (fresh temp DB per file: upstream tests assume isolation) ---
export OPENCODE_RUST_PORT="$PORT"
export OPENCODE_RUST_HOST="127.0.0.1"
export OPENCODE_RUST_DIRECTORY="$TMP"

printf 'upstream-a: date=%s port=%s bin=%s server_dir=%s tmp=%s\n' \
	"$RUN_DATE" "$PORT" "$BIN" "$SERVER_DIR" "$TMP"

start_server() {
	export OPENCODE_RUST_DB="$TMP/opencode-rust.db"
	nice -n 10 "$BIN" >"$TMP/server.log" 2>&1 &
	PID=$!
	local ready=0 attempt
	for attempt in $(seq 1 100); do
		if ! kill -0 "$PID" 2>/dev/null; then
			err "server exited early; log:"
			cat "$TMP/server.log" >&2 2>/dev/null || true
			exit 2
		fi
		if curl -fsS -o /dev/null --max-time 2 "$BASE/api/info" 2>/dev/null; then
			ready=1
			break
		fi
		sleep 0.1
	done
	if [ "$ready" != 1 ]; then
		err "server did not answer $BASE/api/info within 10s; log:"
		cat "$TMP/server.log" >&2 2>/dev/null || true
		exit 2
	fi
	printf 'upstream-a: server ready at %s (pid %s)\n' "$BASE" "$PID"
}

start_server

cd "$SERVER_DIR" || {
	err "cannot cd to $SERVER_DIR"; exit 2
}

# --- parse one bun log: prints "<pass> <fail> <ran>" (empty = not found) ---
parse_counts() {
	awk '
		function num(re,    s) { s = substr($0, RSTART, RLENGTH); gsub(/[^0-9]/, "", s); return s }
		match($0, /[0-9]+[[:space:]]+pass([[:space:]]|$)/) { pass = num() }
		match($0, /[0-9]+[[:space:]]+fail([[:space:]]|$)/) { fail = num() }
		match($0, /Ran[[:space:]]+[0-9]+[[:space:]]+tests?/) { ran = num() }
		END { printf "%s %s %s", pass, fail, ran }
	' "$1"
}

# --- run files sequentially --------------------------------------------------
total_pass=0
total_fail=0
total_err=0
aborted=0

for f in "${FILES[@]}"; do
	if [ "$aborted" = 1 ]; then
		printf '%s\t0\t0\tERR\taborted (server died earlier)\n' "$f" >>"$RESULTS"
		total_err=$((total_err + 1))
		continue
	fi
	if ! kill -0 "$PID" 2>/dev/null; then
		err "server died before $f; aborting remaining files; log tail:"
		tail -n 30 "$TMP/server.log" >&2 2>/dev/null || true
		aborted=1
		printf '%s\t0\t0\tERR\tserver died before test\n' "$f" >>"$RESULTS"
		total_err=$((total_err + 1))
		continue
	fi

	# fresh DB per file (upstream tests assume per-file isolation; shared DB
	# causes cross-file id conflicts, e.g. message msg_compaction vs import)
	kill_server
	rm -f "$TMP/opencode-rust.db" "$TMP/opencode-rust.db-wal" "$TMP/opencode-rust.db-shm"
	sleep 0.3
	start_server

	log="$LOGDIR/$f.log"
	printf '==> %s ... ' "$f"
	if RUST_TEST_URL="$BASE" RUST_BIN="$BIN" nice -n 10 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1; then
		rc=0
	else
		rc=$?
	fi
	printf 'rc=%s log=%s\n' "$rc" "$log"
	cat "$log"

	# shellcheck disable=SC2086
	set -- $(parse_counts "$log")
	pass="${1:-}"
	fail="${2:-}"
	ran="${3:-}"
	status=""
	if [ -z "$pass" ] && [ -z "$fail" ] && [ -n "$ran" ]; then
		if [ "$rc" = 0 ]; then
			pass="$ran"
			fail=0
		else
			pass=0
			fail="$ran"
		fi
	fi
	if [ -z "$pass" ] || [ -z "$fail" ]; then
		status="ERR"
		pass="${pass:-0}"
		fail="${fail:-0}"
		total_err=$((total_err + 1))
	elif [ "$fail" = 0 ]; then
		status="PASS"
	else
		status="FAIL"
	fi
	total_pass=$((total_pass + pass))
	total_fail=$((total_fail + fail))
	printf '%s\t%s\t%s\t%s\trc=%s\n' "$f" "$pass" "$fail" "$status" "$rc" >>"$RESULTS"
done

# --- results table -----------------------------------------------------------
printf '\n'
printf 'date: %s\n' "$RUN_DATE"
printf 'port: %s  RUST_TEST_URL: %s\n' "$PORT" "$BASE"
printf 'binary: %s\n' "$BIN"
printf 'upstream server dir: %s\n' "$SERVER_DIR"
printf 'logs: %s (server.log: %s/server.log)\n' "$LOGDIR" "$TMP"
printf '\n'
printf '| File | Pass | Fail | Result |\n'
printf '|---|---:|---:|---|\n'
awk -F '\t' '{printf "| %s.test.ts | %s | %s | %s |\n", $1, $2, $3, $4}' "$RESULTS"
printf '| **Total** | **%s** | **%s** | %s |\n' \
	"$total_pass" "$total_fail" "$(if [ "$total_err" = 0 ]; then printf 'no harness errors'; else printf '%s ERR (unparsed/aborted)' "$total_err"; fi)"

kill_server
trap - EXIT INT TERM

if [ "$total_fail" != 0 ] || [ "$total_err" != 0 ] || [ "$aborted" = 1 ]; then
	exit 1
fi
exit 0

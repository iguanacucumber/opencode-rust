#!/usr/bin/env bash
# Run upstream C-partial server tests against the Rust server via the shim.
# Bash + curl + awk + fuser only. Sequential, nice -n 10 everywhere.
# Adapted from scripts/upstream-b.sh with this class's file list + port.
# The upstream harness is local-only; rebuild it per
# docs/r19-harness-restore.md before relying on these results.
#
# Assumes target/debug/opencode-rust already exists (build nothing by
# default). Pass --build to run `cargo build` first with CARGO_BUILD_JOBS=2.
#
# Usage:
#   scripts/upstream-c.sh [--build] [file ...]
#   file   optional test basenames without .test.ts (e.g. vcs worktree);
#          default runs every file in FILES
# Env:
#   RUST_TEST_PORT   port for Rust server + RUST_TEST_URL (default 14321)
#   OPENCODE_RUST_BIN  binary path (default <repo>/target/debug/opencode-rust)
#   UPSTREAM_DIR     upstream checkout root (default /tmp/opencode/upstream)
#   UPSTREAM_SERVER_DIR  upstream packages/server dir override
#                        (default $UPSTREAM_DIR/packages/server)
#   OPENCODE_FLAGS   comma-separated flag overrides (e.g. -full_codemode);
#                    exported unchanged to the Rust server and the bun/shim
#                    test process (shim dedicated spawns inherit it via
#                    their ...process.env spread). Passthrough only: this
#                    script never sets or defaults it.
#   RUST_SHIM_CHANNEL  shim channel passthrough (e.g. dev): exported
#                    unchanged. The shim maps `dev` to
#                    OPENCODE_RUST_CHANNEL=dev on dedicated spawns, and the
#                    shared Rust server falls back to it for flag defaults.
#                    Passthrough only: never set/defaulted by this script.
#   RUST_SHIM_PROCESS  never set here (A-only): an inherited gate is cleared
#                    so the real TS implementation stays in use.
#   RUST_SHIM_OAUTH  not defaulted here (B-only fetch OAuth stub); an
#                    inherited value still passes through.
#
# The shared Rust server on RUST_TEST_PORT is the RUST_TEST_URL fallback for
# shim paths without a per-config-directory dedicated spawn. The bun runs
# also get RUST_BIN=$BIN, so shim dedicated spawns (per make/serveRoutes
# with config.directory) use the same binary as the shared server.
#
# remote-access: the shim forwards HttpServerRequest.remoteAddress as a
# test-only peer header (RUST_SHIM_TRUST_PEER=1 below; the Rust child trusts
# it only with OPENCODE_RUST_TRUST_PEER_HEADER=1). Cookie/session signing is
# native Rust parity (ServerAuth.issueSession/verifySession).
#
# createRoutes forwarder (RUST_SHIM_ROUTES, default on under bun test): Rust-serves
# integration-policy/codemode-api/remote-access/provider in upstream-b/c.
# client-mcp forwards to Rust like the other files (WS bridge + MCP seams,
# r48); client-mcp/remote-access ServerProcess tests need
# RUST_SHIM_PROCESS=1 per-file.
#
# session-shell: Rust owns the 503s; the shim only translates the
# unavailable-plane replacement into OPENCODE_RUST_NO_EXECUTION_PLANE=1
# on the dedicated spawn (no intercept). voice/job/generate/usage/video/
# session-diff outcomes are Rust-owned via env-gated seams (r48 docs);
# the shim only reports injected-service outcomes. If shim
# detection/reporting misses, those files may fail; that is a shim gap,
# not a script/baseline change.
#
# Prints a Markdown results table on stdout, followed by one JSON object
# per file plus a summary object; the same JSON lines are appended as
# each file finishes (summary at the end) to results.json in the printed
# temp dir, whose full path is printed with the table. Per-file logs +
# server log are kept under the printed temp dir. Exit 1 if any test
# fails/errors, 2 on harness/setup errors, 0 only if every file passes.
#
# Baseline-delta: the last completed run's summary JSON is saved to
# ~/.cache/opencode-rust/upstream-c.json. On the next run, a pass/fail
# delta vs that baseline (totals + per-file status changes) is printed
# after the results table and before the JSONL block, then the baseline
# is replaced with the current run (every completed run, including
# filtered ones). The JSONL lines and exit codes are
# unchanged; baseline I/O or parse failures only warn on stderr.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
export RUST_BIN="$BIN"
# Process shim is A-only; clear any inherited gate so the real TS
# implementation stays in use.
unset RUST_SHIM_PROCESS
# Passthrough only (see header): keep caller-set values exported to the
# Rust server and bun/shim children; export of an unset name is a no-op
# and this script assigns neither variable a default.
export OPENCODE_FLAGS
export RUST_SHIM_CHANNEL
PORT="${RUST_TEST_PORT:-14321}"
BASE="http://127.0.0.1:$PORT"
export RUST_TEST_URL="$BASE"
# Test-only peer spoof for remote-access.test.ts (see note above).
export RUST_SHIM_TRUST_PEER=1
UPSTREAM_DIR="${UPSTREAM_DIR:-/tmp/opencode/upstream}"
SERVER_DIR="${UPSTREAM_SERVER_DIR:-$UPSTREAM_DIR/packages/server}"
RUN_DATE="$(date '+%Y-%m-%d %H:%M %Z')"
# Baseline-delta file (see header); empty when HOME is unset.
BASELINE_FILE=""
if [ -n "${HOME:-}" ]; then
	BASELINE_FILE="$HOME/.cache/opencode-rust/upstream-c.json"
fi

# Alphabetical. session-shell/voice: see shim-intercept note in header.
FILES=(
	auth
	artifact
	client-mcp
	codemode-api
	defect-response
	fetch-option
	flag-channel
	handler-policy
	job
	machine-iroh
	machine-workspace-routes
	persistent-pty-handoff
	pty-socket
	pty-socket.property
	provider
	remote-access
	request-tracing
	rpc-handler-errors
	schema-error
	service-status
	session-admit-location
	session-instances
	session-shell
	vcs
	video-generate
	voice
	worktree
)

BUILD=0
REQUESTED=()
for arg in "$@"; do
	case "$arg" in
	--build) BUILD=1 ;;
	-h | --help)
		printf 'usage: %s [--build] [file ...]\n' "$0" >&2
		printf 'file: test basename without .test.ts (e.g. vcs worktree); default: all files\n' >&2
		printf 'files: %s\n' "${FILES[*]}" >&2
		printf 'env: RUST_TEST_PORT (default 14321), OPENCODE_RUST_BIN, UPSTREAM_DIR, UPSTREAM_SERVER_DIR\n' >&2
		printf 'env passthrough (exported unchanged, never defaulted): OPENCODE_FLAGS, RUST_SHIM_CHANNEL\n' >&2
		printf 'env cleared: RUST_SHIM_PROCESS (A-only); RUST_SHIM_OAUTH is not defaulted here (B-only)\n' >&2
		printf 'baseline: ~/.cache/opencode-rust/upstream-c.json (last run summary; next run prints pass/fail delta vs it, then saves current run)\n' >&2
		exit 2
		;;
	-*)
		printf 'upstream-c: unknown argument: %s\n' "$arg" >&2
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
			printf 'upstream-c: unknown test file: %s (choose from: %s)\n' "$req" "${FILES[*]}" >&2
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
	printf 'upstream-c: RUST_TEST_PORT must be numeric, got: %s\n' "$PORT" >&2
	exit 2
	;;
esac

if [ "$BUILD" = 1 ]; then
	printf 'upstream-c: building (CARGO_BUILD_JOBS=2, nice -n 10 cargo build)...\n' >&2
	if ! (cd "$ROOT" && CARGO_BUILD_JOBS=2 nice -n 10 cargo build); then
		printf 'upstream-c: cargo build failed\n' >&2
		exit 2
	fi
fi

# --- preflight -------------------------------------------------------------
err() { printf 'upstream-c: %s\n' "$*" >&2; }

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
	err "the harness is local-only: restore it per docs/r19-harness-restore.md,"
	err "or set UPSTREAM_DIR (currently $UPSTREAM_DIR) or UPSTREAM_SERVER_DIR"
	exit 2
fi
if [ ! -f "$SERVER_DIR/../core/script/test.ts" ]; then
	err "upstream runner not found: $SERVER_DIR/../core/script/test.ts"
	err "the restored checkout must contain packages/core/script/test.ts next to packages/server"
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
RESULTS_JSON="$TMP/results.json"
: >"$RESULTS"
: >"$RESULTS_JSON"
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

printf 'upstream-c: date=%s port=%s bin=%s server_dir=%s tmp=%s\n' \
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
	printf 'upstream-c: server ready at %s (pid %s)\n' "$BASE" "$PID"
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

# --- baseline-delta ----------------------------------------------------------
# Summary JSON format (one line, fixed field order, built from $RESULTS;
# file names come from the fixed FILES list, so no JSON escaping needed):
#   {"summary":true,"pass":P,"fail":F,"errors":E,"files":N,"results":[
#     {"file":"x.test.ts","pass":p,"fail":f,"status":"PASS"},...]}
# It is persisted at $BASELINE_FILE, never printed to stdout or appended
# to $RESULTS_JSON, so the JSONL output is unchanged.
baseline_summary_totals() {
	awk '
		match($0, /"summary":true,"pass":[0-9]+,"fail":[0-9]+,"errors":[0-9]+,"files":[0-9]+/) {
			s = substr($0, RSTART, RLENGTH)
			n = 1
			while (match(s, /[0-9]+/)) {
				v[n++] = substr(s, RSTART, RLENGTH)
				s = substr(s, RSTART + RLENGTH)
			}
			printf "%s %s %s %s", v[1], v[2], v[3], v[4]
			exit
		}
	' "$1"
}

baseline_summary_files() {
	awk '
	{
		rest = $0
		while (match(rest, /"file":"[^"]+","pass":[0-9]+,"fail":[0-9]+,"status":"[^"]+"/)) {
			entry = substr(rest, RSTART, RLENGTH)
			rest = substr(rest, RSTART + RLENGTH)
			match(entry, /"file":"[^"]+"/)
			f = substr(entry, RSTART, RLENGTH)
			sub(/"file":"/, "", f)
			sub(/"$/, "", f)
			match(entry, /"pass":[0-9]+/)
			p = substr(entry, RSTART, RLENGTH)
			sub(/"pass":/, "", p)
			match(entry, /"fail":[0-9]+/)
			fl = substr(entry, RSTART, RLENGTH)
			sub(/"fail":/, "", fl)
			match(entry, /"status":"[^"]+"/)
			st = substr(entry, RSTART, RLENGTH)
			sub(/"status":"/, "", st)
			sub(/"$/, "", st)
			printf "%s\t%s\t%s\t%s\n", f, p, fl, st
		}
	}
	' "$1"
}

join_by_comma() {
	local out="" item
	for item in "$@"; do
		if [ -n "$out" ]; then
			out="$out, $item"
		else
			out="$item"
		fi
	done
	printf '%s' "$out"
}

# Print the pass/fail delta vs the previous baseline (when one exists and
# parses), then save the current summary as the new baseline. Always
# returns 0: baseline problems warn on stderr and never affect exit code.
print_baseline_delta() {
	local cur_summary="$TMP/baseline-summary.json"
	local prev_tsv="$TMP/baseline-prev.tsv" cur_tsv="$TMP/baseline-cur.tsv"
	local prev_totals="" prev_pass="" prev_fail="" prev_errors="" prev_files=""
	local unchanged=0 valid_prev=1 v pf pp pfl pst cf cp cfl cst i found
	local -a prev_names=() prev_passes=() prev_fails=() prev_statuses=()
	local -a improved_list=() regressed_list=() changed_list=() new_list=() missing_list=()

	if [ -z "$BASELINE_FILE" ]; then
		err "baseline: HOME unset; skipping baseline-delta"
		return 0
	fi

	awk -F '\t' -v pass="$total_pass" -v fail="$total_fail" -v errors="$total_err" -v files="${#FILES[@]}" '
		BEGIN {
			printf "{\"summary\":true,\"pass\":%s,\"fail\":%s,\"errors\":%s,\"files\":%s,\"results\":[", pass, fail, errors, files
			first = 1
		}
		{
			if (!first) printf ","
			first = 0
			printf "{\"file\":\"%s.test.ts\",\"pass\":%s,\"fail\":%s,\"status\":\"%s\"}", $1, $2, $3, $4
		}
		END { print "]}" }
	' "$RESULTS" >"$cur_summary" || {
		err "baseline: could not build summary JSON; skipping baseline-delta"
		return 0
	}
	baseline_summary_files "$cur_summary" >"$cur_tsv" || : >"$cur_tsv"

	if [ -f "$BASELINE_FILE" ]; then
		prev_totals="$(baseline_summary_totals "$BASELINE_FILE")"
		read -r prev_pass prev_fail prev_errors prev_files <<<"$prev_totals"
		for v in "$prev_pass" "$prev_fail" "$prev_errors" "$prev_files"; do
			case "$v" in
			'' | *[!0-9]*) valid_prev=0 ;;
			esac
		done
		if [ "$valid_prev" != 1 ]; then
			err "baseline: previous baseline $BASELINE_FILE could not be parsed; overwriting it"
			prev_pass=""
		fi
	else
		printf 'baseline: no previous baseline at %s\n' "$BASELINE_FILE"
	fi

	if [ -n "$prev_pass" ]; then
		baseline_summary_files "$BASELINE_FILE" >"$prev_tsv" || : >"$prev_tsv"
		while IFS=$'\t' read -r pf pp pfl pst; do
			[ -n "$pf" ] || continue
			prev_names+=("$pf")
			prev_passes+=("$pp")
			prev_fails+=("$pfl")
			prev_statuses+=("$pst")
		done <"$prev_tsv"

		while IFS=$'\t' read -r cf cp cfl cst; do
			[ -n "$cf" ] || continue
			found=""
			for ((i = 0; i < ${#prev_names[@]}; i++)); do
				if [ "${prev_names[i]}" = "$cf" ]; then
					found="$i"
					break
				fi
			done
			if [ -z "$found" ]; then
				new_list+=("$cf")
			elif [ "${prev_statuses[found]}" != "$cst" ]; then
				if [ "$cst" = "PASS" ]; then
					improved_list+=("$cf (${prev_statuses[found]} -> $cst)")
				elif [ "${prev_statuses[found]}" = "PASS" ]; then
					regressed_list+=("$cf (${prev_statuses[found]} -> $cst)")
				else
					changed_list+=("$cf (${prev_statuses[found]} -> $cst)")
				fi
			elif [ "${prev_passes[found]}" != "$cp" ] || [ "${prev_fails[found]}" != "$cfl" ]; then
				changed_list+=("$cf (pass ${prev_passes[found]} -> $cp, fail ${prev_fails[found]} -> $cfl)")
			else
				unchanged=$((unchanged + 1))
			fi
		done <"$cur_tsv"

		for ((i = 0; i < ${#prev_names[@]}; i++)); do
			found=0
			while IFS=$'\t' read -r cf cp cfl cst; do
				if [ "$cf" = "${prev_names[i]}" ]; then
					found=1
					break
				fi
			done <"$cur_tsv"
			if [ "$found" != 1 ]; then
				missing_list+=("${prev_names[i]}")
			fi
		done

		printf '\n'
		printf 'baseline delta vs previous run (%s):\n' "$BASELINE_FILE"
		printf '  totals: pass %s -> %s (%+d), fail %s -> %s (%+d), errors %s -> %s (%+d), files %s -> %s (%+d)\n' \
			"$prev_pass" "$total_pass" "$((total_pass - prev_pass))" \
			"$prev_fail" "$total_fail" "$((total_fail - prev_fail))" \
			"$prev_errors" "$total_err" "$((total_err - prev_errors))" \
			"$prev_files" "${#FILES[@]}" "$((${#FILES[@]} - prev_files))"
		if [ "${#improved_list[@]}" -gt 0 ]; then
			printf '  improved: %s\n' "$(join_by_comma "${improved_list[@]}")"
		fi
		if [ "${#regressed_list[@]}" -gt 0 ]; then
			printf '  regressed: %s\n' "$(join_by_comma "${regressed_list[@]}")"
		fi
		if [ "${#changed_list[@]}" -gt 0 ]; then
			printf '  changed: %s\n' "$(join_by_comma "${changed_list[@]}")"
		fi
		if [ "${#new_list[@]}" -gt 0 ]; then
			printf '  new in this run: %s\n' "$(join_by_comma "${new_list[@]}")"
		fi
		if [ "${#missing_list[@]}" -gt 0 ]; then
			printf '  only in previous baseline (not run now): %s\n' "$(join_by_comma "${missing_list[@]}")"
		fi
		printf '  unchanged: %s file(s)\n' "$unchanged"
	fi

	if ! mkdir -p "${BASELINE_FILE%/*}" 2>/dev/null; then
		err "baseline: could not create baseline directory for $BASELINE_FILE"
		return 0
	fi
	if ! cp "$cur_summary" "$BASELINE_FILE" 2>/dev/null; then
		err "baseline: could not save current summary to $BASELINE_FILE"
		return 0
	fi
	printf 'baseline: saved current summary to %s\n' "$BASELINE_FILE"
	return 0
}
# --- end baseline-delta ---

# Append one per-file JSON object to $RESULTS_JSON (echoed at the end).
# File names come from the fixed FILES list and pass/fail are numeric by
# construction in the run loop, so no JSON escaping is needed.
append_result_json() {
	printf '{"file":"%s.test.ts","pass":%s,"fail":%s,"status":"%s"}\n' "$1" "$2" "$3" "$4" >>"$RESULTS_JSON"
}

# --- run files sequentially --------------------------------------------------
total_pass=0
total_fail=0
total_err=0
aborted=0

for f in "${FILES[@]}"; do
	if [ "$aborted" = 1 ]; then
		printf '%s\t0\t0\tERR\taborted (server died earlier)\n' "$f" >>"$RESULTS"
		append_result_json "$f" 0 0 ERR
		total_err=$((total_err + 1))
		continue
	fi
	if ! kill -0 "$PID" 2>/dev/null; then
		err "server died before $f; aborting remaining files; log tail:"
		tail -n 30 "$TMP/server.log" >&2 2>/dev/null || true
		aborted=1
		printf '%s\t0\t0\tERR\tserver died before test\n' "$f" >>"$RESULTS"
		append_result_json "$f" 0 0 ERR
		total_err=$((total_err + 1))
		continue
	fi

	# fresh DB per file (upstream tests assume per-file isolation; shared DB
	# causes cross-file id conflicts, e.g. message msg_compaction vs import)
	kill_server
	rm -f "$TMP/opencode-rust.db" "$TMP/opencode-rust.db-wal" "$TMP/opencode-rust.db-shm"
	sleep 0.3
	if [ "$f" = "service-status" ] || [ "$f" = "handler-policy" ] || [ "$f" = "auth" ] || [ "$f" = "request-tracing" ] || [ "$f" = "persistent-pty-handoff" ] || [ "$f" = "pty-socket" ] || [ "$f" = "pty-socket.property" ]; then
		export OPENCODE_RUST_TEST_SEAMS=1
	else
		unset OPENCODE_RUST_TEST_SEAMS
	fi
	start_server

	log="$LOGDIR/$f.log"
	printf '==> %s ... ' "$f"
	# client-mcp is Rust-served through the createRoutes forwarder (r48):
	# the shim bridges the WebSocket upgrade to Rust and its in-location
	# Mcp/Tool/McpTool/LocationLifecycle fakes read Rust state via seams.
	# Their ServerProcess tests additionally need the process shim gate.
	if [ "$f" = "client-mcp" ] || [ "$f" = "remote-access" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_PROCESS=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "service-status" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_SERVICE_STATUS=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "handler-policy" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_HANDLER_POLICY=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "auth" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_AUTH=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "defect-response" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_DEFECT_RESPONSE=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "request-tracing" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_REQUEST_TRACING=1 RUST_SHIM_PROCESS=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "persistent-pty-handoff" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_PTY_HANDOFF=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "fetch-option" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_FETCH_OPTION=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "pty-socket" ] || [ "$f" = "pty-socket.property" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_PTY_SOCKET=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	elif [ "$f" = "machine-iroh" ]; then
		run_rc=0
		nice -n 10 env RUST_SHIM_IROH=1 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	else
		run_rc=0
		nice -n 10 bun run ../core/script/test.ts "test/$f.test.ts" >"$log" 2>&1 || run_rc=$?
	fi
	rc=$run_rc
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
	append_result_json "$f" "$pass" "$fail" "$status"
done

# --- results table -----------------------------------------------------------
printf '\n'
printf 'date: %s\n' "$RUN_DATE"
printf 'port: %s  RUST_TEST_URL: %s\n' "$PORT" "$BASE"
printf 'binary: %s\n' "$BIN"
printf 'upstream server dir: %s\n' "$SERVER_DIR"
printf 'logs: %s (server.log: %s/server.log)\n' "$LOGDIR" "$TMP"
printf 'results.json: %s\n' "$RESULTS_JSON"
if [ -n "$BASELINE_FILE" ]; then
	printf 'baseline: %s\n' "$BASELINE_FILE"
fi
printf '\n'
printf '| File | Pass | Fail | Result |\n'
printf '|---|---:|---:|---|\n'
awk -F '\t' '{printf "| %s.test.ts | %s | %s | %s |\n", $1, $2, $3, $4}' "$RESULTS"
printf '| **Total** | **%s** | **%s** | %s |\n' \
	"$total_pass" "$total_fail" "$(if [ "$total_err" = 0 ]; then printf 'no harness errors'; else printf '%s ERR (unparsed/aborted)' "$total_err"; fi)"

# Baseline-delta after the table, before the JSONL block below so the
# JSONL stays the final stdout lines, unchanged; never alters exit code.
print_baseline_delta || true

# Summary JSON line last in the file, then echo the whole JSONL as the
# final stdout lines (per-file objects were appended as each file ran).
printf '{"summary":true,"pass":%s,"fail":%s,"errors":%s,"files":%s}\n' \
	"$total_pass" "$total_fail" "$total_err" "${#FILES[@]}" >>"$RESULTS_JSON"
cat "$RESULTS_JSON"

kill_server
trap - EXIT INT TERM

if [ "$total_fail" != 0 ] || [ "$total_err" != 0 ] || [ "$aborted" = 1 ]; then
	exit 1
fi
exit 0

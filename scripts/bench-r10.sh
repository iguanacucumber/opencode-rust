#!/usr/bin/env bash
# Round-10 bench: startup time, idle RSS (VmRSS), /api/info + /api/model
# latency over 50 requests each, against the debug binary by default.
# Starts its own server on port 15228 with a temporary DB; no cargo build
# unless --full/--build is passed.
#
# Usage: scripts/bench-r10.sh [--full|--build]
# Env: BENCH_PORT (default 15228), BENCH_N (default 50),
#      BENCH_SETTLE_SEC (default 1), OPENCODE_RUST_BIN
#      (default target/debug/opencode-rust)
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
PORT="${BENCH_PORT:-15228}"
N="${BENCH_N:-50}"
SETTLE_SEC="${BENCH_SETTLE_SEC:-1}"
BASE="http://127.0.0.1:$PORT"
FULL=0

usage() {
	printf 'usage: %s [--full|--build]\n' "$0" >&2
	printf '  --full, --build  run cargo build (debug) before benching (off by default)\n' >&2
	printf 'env: BENCH_PORT (default 15228), BENCH_N (default 50),\n' >&2
	printf '     BENCH_SETTLE_SEC (default 1), OPENCODE_RUST_BIN\n' >&2
}

for arg in "$@"; do
	case "$arg" in
	--full | --build)
		FULL=1
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		printf 'bench-r10: unknown argument: %s\n' "$arg" >&2
		usage
		exit 2
		;;
	esac
done

case "$N" in
'' | *[!0-9]*)
	printf 'bench-r10: BENCH_N must be a positive integer: %s\n' "$N" >&2
	exit 2
	;;
esac
if [ "$N" -lt 1 ]; then
	printf 'bench-r10: BENCH_N must be >= 1\n' >&2
	exit 2
fi
case "$SETTLE_SEC" in
'' | *[!0-9.]*)
	printf 'bench-r10: BENCH_SETTLE_SEC must be numeric: %s\n' "$SETTLE_SEC" >&2
	exit 2
	;;
esac

for cmd in curl awk date; do
	command -v "$cmd" >/dev/null 2>&1 || {
		printf 'bench-r10: %s not found\n' "$cmd" >&2
		exit 1
	}
done
if [ ! -r "/proc/self/status" ]; then
	printf 'bench-r10: /proc not available (Linux required for VmRSS)\n' >&2
	exit 1
fi

# Build only in full mode; default path uses the existing binary as-is.
if [ "$FULL" = 1 ]; then
	printf 'bench-r10: --full: building debug binary...\n' >&2
	(cd "$ROOT" && cargo build) || {
		printf 'bench-r10: cargo build failed\n' >&2
		exit 1
	}
fi

if [ ! -x "$BIN" ]; then
	printf 'bench-r10: binary not found or not executable: %s\n' "$BIN" >&2
	printf 'bench-r10: build first (cargo build), run with --full, or set OPENCODE_RUST_BIN\n' >&2
	exit 1
fi

TMP="$(mktemp -d)" || exit 1
PID=""
cleanup() {
	if [ -n "$PID" ]; then
		kill "$PID" 2>/dev/null || true
		wait "$PID" 2>/dev/null || true
		PID=""
	fi
	rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

export OPENCODE_RUST_PORT="$PORT"
export OPENCODE_RUST_HOST="127.0.0.1"
export OPENCODE_RUST_DB="$TMP/opencode-rust.db"
export OPENCODE_RUST_DIRECTORY="$TMP"

START_NS="$(date +%s%N)"
# Password intentionally not forwarded to the bench instance (never printed).
env -u OPENCODE_RUST_PASSWORD "$BIN" >"$TMP/server.log" 2>&1 &
PID=$!

# Startup: poll until first HTTP 200 from /api/info (up to ~30s).
ready=0
for _ in $(seq 1 600); do
	if ! kill -0 "$PID" 2>/dev/null; then
		printf 'bench-r10: server exited early; log:\n' >&2
		cat "$TMP/server.log" >&2 2>/dev/null || true
		exit 1
	fi
	code="$(curl -s -o /dev/null --max-time 2 -w '%{http_code}' "$BASE/api/info" 2>/dev/null || printf '000')"
	if [ "$code" = "200" ]; then
		ready=1
		break
	fi
	sleep 0.05
done
END_NS="$(date +%s%N)"
if [ "$ready" != 1 ]; then
	printf 'bench-r10: server did not answer %s/api/info with 200 within 30s; log:\n' "$BASE" >&2
	cat "$TMP/server.log" >&2 2>/dev/null || true
	exit 1
fi
STARTUP_MS="$(awk -v s="$START_NS" -v e="$END_NS" 'BEGIN { printf "%.3f", (e - s) / 1000000 }')"

# Idle RSS from /proc/<pid>/status VmRSS (KiB) after settle, before load.
sleep "$SETTLE_SEC"
if ! kill -0 "$PID" 2>/dev/null; then
	printf 'bench-r10: server exited during settle; log:\n' >&2
	cat "$TMP/server.log" >&2 2>/dev/null || true
	exit 1
fi
IDLE_RSS_KB="$(awk '/^VmRSS:/ {print $2; exit}' "/proc/$PID/status" 2>/dev/null)"
case "$IDLE_RSS_KB" in
'' | *[!0-9]*)
	printf 'bench-r10: could not read VmRSS for pid %s\n' "$PID" >&2
	exit 1
	;;
esac
IDLE_RSS_MB="$(awk -v kb="$IDLE_RSS_KB" 'BEGIN { printf "%.2f", kb / 1024 }')"

measure() {
	# $1=path $2=n $3=outfile ; one %{time_total} (s) per 200 response
	local path="$1" n="$2" out="$3" i line code t
	: >"$out"
	for ((i = 0; i < n; i++)); do
		line="$(curl -s -o /dev/null --max-time 10 -w '%{http_code} %{time_total}' "$BASE$path" 2>/dev/null || printf '000 0')"
		code="${line%% *}"
		t="${line##* }"
		if [ "$code" != "200" ]; then
			printf 'bench-r10: %s request %d returned HTTP %s\n' "$path" "$((i + 1))" "$code" >&2
			return 1
		fi
		printf '%s\n' "$t" >>"$out"
	done
}

measure "/api/info" "$N" "$TMP/info.times" || exit 1
measure "/api/model" "$N" "$TMP/model.times" || exit 1

# awk (insertion sort, no sort(1)): seconds -> ms.
# Prints "avg_ms p95_ms min_ms max_ms count"; p95 nearest-rank ceil(0.95*n).
stats() {
	awk '
        NF { v=$1*1000; a[++n]=v; sum+=v }
        END {
            if (n==0) { print "0 0 0 0 0"; exit }
            for (i=2; i<=n; i++) {
                key=a[i]; j=i-1
                while (j>=1 && a[j]>key) { a[j+1]=a[j]; j-- }
                a[j+1]=key
            }
            p95=int((95*n+99)/100)
            if (p95<1) p95=1
            if (p95>n) p95=n
            printf "%.3f %.3f %.3f %.3f %d", sum/n, a[p95], a[1], a[n], n
        }
    ' "$1"
}

read -r INFO_AVG INFO_P95 INFO_MIN INFO_MAX INFO_COUNT <<EOF
$(stats "$TMP/info.times")
EOF
read -r MODEL_AVG MODEL_P95 MODEL_MIN MODEL_MAX MODEL_COUNT <<EOF
$(stats "$TMP/model.times")
EOF

printf 'bench-r10 results (binary: %s, port: %s)\n' "$BIN" "$PORT"
printf '%-22s %14s %14s\n' 'metric' '/api/info' '/api/model'
printf '%-22s %14s %14s\n' '----------------------' '--------------' '--------------'
printf '%-22s %14s %14s\n' 'requests' "$INFO_COUNT" "$MODEL_COUNT"
printf '%-22s %14s %14s\n' 'avg_ms' "$INFO_AVG" "$MODEL_AVG"
printf '%-22s %14s %14s\n' 'p95_ms' "$INFO_P95" "$MODEL_P95"
printf '%-22s %14s %14s\n' 'min_ms' "$INFO_MIN" "$MODEL_MIN"
printf '%-22s %14s %14s\n' 'max_ms' "$INFO_MAX" "$MODEL_MAX"
printf '%-22s %14s %14s\n' 'startup_ms' "$STARTUP_MS" '-'
printf '%-22s %14s %14s\n' 'idle_rss_kb (VmRSS)' "$IDLE_RSS_KB" '-'
printf '%-22s %14s %14s\n' 'idle_rss_mib (VmRSS)' "$IDLE_RSS_MB" '-'

cleanup
trap - EXIT INT TERM

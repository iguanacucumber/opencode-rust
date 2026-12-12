#!/usr/bin/env bash
# Bench release binary: idle RSS, startup time, /api/model + /api/info
# latency (mean/p95/min/max over 100 requests each), binary size + sha256.
# Bash + awk for stats (no jq/python/sort); curl + ps + coreutils for I/O.
# Prints one TSV header row + one data row to stdout; progress to stderr.
#
# Usage: scripts/bench-release.sh [--skip-build]
# Env: BENCH_PORT (default 14201), OPENCODE_RUST_BIN (default
#      target/release/opencode-rust), CARGO_BUILD_JOBS (default 2).
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/release/opencode-rust}"
PORT="${BENCH_PORT:-14201}"
MODEL_N=100
INFO_N=100
BASE="http://127.0.0.1:$PORT"
SKIP_BUILD=0

usage() {
	printf 'usage: %s [--skip-build]\n' "$0" >&2
	printf '  --skip-build  do not run cargo build --release; use existing $BIN\n' >&2
	printf 'env: BENCH_PORT (default 14201), OPENCODE_RUST_BIN, CARGO_BUILD_JOBS (default 2)\n' >&2
}

for arg in "$@"; do
	case "$arg" in
	--skip-build)
		SKIP_BUILD=1
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		printf 'bench-release: unknown argument: %s\n' "$arg" >&2
		usage
		exit 2
		;;
	esac
done

for cmd in curl awk ps sha256sum nice date; do
	command -v "$cmd" >/dev/null 2>&1 || {
		printf 'bench-release: %s not found\n' "$cmd" >&2
		exit 1
	}
done

if [ "$SKIP_BUILD" != 1 ]; then
	printf 'bench-release: building release (CARGO_BUILD_JOBS=%s)...\n' "${CARGO_BUILD_JOBS:-2}" >&2
	(cd "$ROOT" && CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" nice -n 10 cargo build --release) || {
		printf 'bench-release: cargo build --release failed\n' >&2
		exit 1
	}
fi

if [ ! -x "$BIN" ]; then
	printf 'bench-release: binary not found or not executable: %s\n' "$BIN" >&2
	printf 'bench-release: build first (e.g. cargo build --release) or set OPENCODE_RUST_BIN / pass --skip-build with a prebuilt binary\n' >&2
	exit 1
fi

# Binary size (bytes) + sha256, taken before launch (file is static while running).
BINARY_SIZE="$(stat -c %s "$BIN" 2>/dev/null || wc -c <"$BIN" | awk '{print $1}')"
BINARY_SHA256="$(sha256sum "$BIN" | awk '{print $1}')"
if [ -z "$BINARY_SIZE" ] || [ -z "$BINARY_SHA256" ]; then
	printf 'bench-release: could not stat/sha256 binary: %s\n' "$BIN" >&2
	exit 1
fi

TMP="$(mktemp -d)"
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
"$BIN" >"$TMP/server.log" 2>&1 &
PID=$!

# Wait for /api/info (up to ~30s); startup_ms = launch -> first OK response.
ready=0
for _ in $(seq 1 600); do
	if ! kill -0 "$PID" 2>/dev/null; then
		printf 'bench-release: server exited early; log:\n' >&2
		cat "$TMP/server.log" >&2 2>/dev/null || true
		exit 1
	fi
	if curl -fsS -o /dev/null --max-time 2 "$BASE/api/info" 2>/dev/null; then
		ready=1
		break
	fi
	sleep 0.05
done
END_NS="$(date +%s%N)"
if [ "$ready" != 1 ]; then
	printf 'bench-release: server did not answer %s/api/info within 30s; log:\n' "$BASE" >&2
	cat "$TMP/server.log" >&2 2>/dev/null || true
	exit 1
fi
STARTUP_MS="$(awk -v s="$START_NS" -v e="$END_NS" 'BEGIN { printf "%.3f", (e - s) / 1000000 }')"

# Idle RSS (KiB, Linux ps rss) before load.
sleep 0.2
IDLE_RSS_KB="$(ps -o rss= -p "$PID" 2>/dev/null | awk '{print $1}')"
if [ -z "$IDLE_RSS_KB" ]; then
	printf 'bench-release: could not read RSS for pid %s\n' "$PID" >&2
	exit 1
fi

measure() {
	# $1=path $2=n $3=outfile ; appends one %{time_total} (s) per request
	local path="$1" n="$2" out="$3" i t
	: >"$out"
	for ((i = 0; i < n; i++)); do
		t="$(curl -s -o /dev/null --max-time 10 -w '%{time_total}' "$BASE$path" 2>/dev/null || printf '0')"
		printf '%s\n' "$t" >>"$out"
	done
}

measure "/api/model" "$MODEL_N" "$TMP/model.times"
measure "/api/info" "$INFO_N" "$TMP/info.times"

# awk (insertion sort, no sort(1)): seconds -> ms.
# Prints "avg_ms p95_ms min_ms max_ms count"; p95 is nearest-rank ceil(0.95*n).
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

read -r MODEL_AVG MODEL_P95 MODEL_MIN MODEL_MAX MODEL_COUNT <<EOF
$(stats "$TMP/model.times")
EOF
read -r INFO_AVG INFO_P95 INFO_MIN INFO_MAX INFO_COUNT <<EOF
$(stats "$TMP/info.times")
EOF

printf 'idle_rss_kb\tstartup_ms\tmodel_n\tmodel_avg_ms\tmodel_p95_ms\tmodel_min_ms\tmodel_max_ms\tinfo_n\tinfo_avg_ms\tinfo_p95_ms\tinfo_min_ms\tinfo_max_ms\tbinary_size_bytes\tbinary_sha256\tbinary\tport\tbuild_jobs\tskip_build\n'
printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
	"$IDLE_RSS_KB" "$STARTUP_MS" "$MODEL_COUNT" "$MODEL_AVG" "$MODEL_P95" "$MODEL_MIN" "$MODEL_MAX" \
	"$INFO_COUNT" "$INFO_AVG" "$INFO_P95" "$INFO_MIN" "$INFO_MAX" \
	"$BINARY_SIZE" "$BINARY_SHA256" "$BIN" "$PORT" "${CARGO_BUILD_JOBS:-2}" "$SKIP_BUILD"

cleanup
trap - EXIT INT TERM

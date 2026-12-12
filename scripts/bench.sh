#!/usr/bin/env bash
# Bench idle RSS + /api/info and /api/model latency for opencode-rust.
# Bash + awk + curl + ps only. Prints one TSV header row + one data row.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
PORT="${BENCH_PORT:-14201}"
MODEL_N=50
INFO_N=50
BASE="http://127.0.0.1:$PORT"

if [ ! -x "$BIN" ]; then
	printf 'bench: binary not found or not executable: %s\n' "$BIN" >&2
	printf 'bench: build first (e.g. cargo build) or set OPENCODE_RUST_BIN\n' >&2
	exit 1
fi
command -v curl >/dev/null 2>&1 || {
	printf 'bench: curl not found\n' >&2; exit 1
}

TMP="$(mktemp -d)"
PID=""
cleanup() {
	if [ -n "$PID" ]; then
		kill "$PID" 2>/dev/null || true
		wait "$PID" 2>/dev/null || true
	fi
	rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

export OPENCODE_RUST_PORT="$PORT"
export OPENCODE_RUST_HOST="127.0.0.1"
export OPENCODE_RUST_DB="$TMP/opencode-rust.db"
export OPENCODE_RUST_DIRECTORY="$TMP"

"$BIN" >"$TMP/server.log" 2>&1 &
PID=$!

# Wait for /api/info (up to ~10s).
ready=0
for _ in $(seq 1 100); do
	if ! kill -0 "$PID" 2>/dev/null; then
		printf 'bench: server exited early; log:\n' >&2
		cat "$TMP/server.log" >&2 2>/dev/null || true
		exit 1
	fi
	if curl -fsS -o /dev/null --max-time 2 "$BASE/api/info" 2>/dev/null; then
		ready=1
		break
	fi
	sleep 0.1
done
if [ "$ready" != 1 ]; then
	printf 'bench: server did not answer %s/api/info within 10s; log:\n' "$BASE" >&2
	cat "$TMP/server.log" >&2 2>/dev/null || true
	exit 1
fi

# Idle RSS (KiB, Linux ps rss) before load.
sleep 0.2
IDLE_RSS_KB="$(ps -o rss= -p "$PID" 2>/dev/null | awk '{print $1}')"
if [ -z "$IDLE_RSS_KB" ]; then
	printf 'bench: could not read RSS for pid %s\n' "$PID" >&2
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

# awk: seconds -> ms avg/min/max ; prints "avg_ms min_ms max_ms count"
stats() {
	awk '
        NF { v=$1*1000; sum+=v; n++; if (n==1||v<min) min=v; if (n==1||v>max) max=v }
        END { if (n==0) print "0 0 0 0"; else printf "%.3f %.3f %.3f %d", sum/n, min, max, n }
    ' "$1"
}

read -r MODEL_AVG MODEL_MIN MODEL_MAX MODEL_COUNT <<EOF
$(stats "$TMP/model.times")
EOF
read -r INFO_AVG INFO_MIN INFO_MAX INFO_COUNT <<EOF
$(stats "$TMP/info.times")
EOF

printf 'idle_rss_kb\tmodel_n\tmodel_avg_ms\tmodel_min_ms\tmodel_max_ms\tinfo_n\tinfo_avg_ms\tinfo_min_ms\tinfo_max_ms\tbinary\tport\n'
printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
	"$IDLE_RSS_KB" "$MODEL_COUNT" "$MODEL_AVG" "$MODEL_MIN" "$MODEL_MAX" \
	"$INFO_COUNT" "$INFO_AVG" "$INFO_MIN" "$INFO_MAX" "$BIN" "$PORT"

cleanup
trap - EXIT INT TERM

#!/usr/bin/env bash
# Parallel cargo-test runner: build once, then run each test binary in
# parallel lanes (cargo test itself runs binaries sequentially).
#
# Isolation: every binary gets private XDG_CACHE_HOME and XDG_DATA_HOME
# (spawned test servers inherit them), so host model-cache/global-data
# state never leaks into tests and parallel servers cannot poison each
# other's catalog. Suites that
# share a fixed port (14226: automation_scheduler, job_api,
# reference_api) run sequentially after the parallel phase.
#
# Usage:
#   scripts/test-parallel.sh [test-binary-name-prefix ...]
# Env:
#   CARGO_BUILD_JOBS  build parallelism (default 8)
#   TEST_LANES        parallel test binaries (default 4)
#   TEST_THREADS      --test-threads per binary (default 2)
# Exit 0 only if every binary passes. Logs kept in the printed work dir.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}"
LANES="${TEST_LANES:-4}"
THREADS="${TEST_THREADS:-2}"
WORK="$(mktemp -d /tmp/opencode/test-parallel.XXXXXX)"
mkdir -p "$WORK/logs" "$WORK/cache"
echo "test-parallel: work dir $WORK (lanes=$LANES threads/binary=$THREADS build_jobs=$CARGO_BUILD_JOBS)"

# Build all test binaries once, collect executable paths.
cargo test --locked --tests --no-run --message-format=json > "$WORK/build.json" 2> "$WORK/build.err"
if [ $? -ne 0 ]; then
    echo "test-parallel: build failed; see $WORK/build.err" >&2
    tail -30 "$WORK/build.err" >&2
    exit 2
fi
python3 - "$WORK/build.json" "$WORK/executables.txt" <<'PY'
import json, os, sys
out = open(sys.argv[2], "w")
seen = set()
for line in open(sys.argv[1]):
    line = line.strip()
    if not line.startswith("{"):
        continue
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    exe = msg.get("executable")
    # The plain `opencode-rust` artifact is the non-test binary (it would
    # start a server, not run tests); test binaries carry a hash suffix.
    if exe and os.path.basename(exe) == "opencode-rust":
        continue
    if exe and msg.get("target", {}).get("test"):
        if exe not in seen:
            seen.add(exe)
            out.write(exe + "\n")
PY
if [ ! -s "$WORK/executables.txt" ]; then
    echo "test-parallel: no test executables found" >&2
    exit 2
fi

# Optional filters: name prefixes matched against the binary base name.
if [ $# -gt 0 ]; then
    filtered="$WORK/filtered.txt"
    : > "$filtered"
    for exe in $(cat "$WORK/executables.txt"); do
        base="$(basename "$exe")"
        for pat in "$@"; do
            case "$base" in "$pat"*) echo "$exe" >> "$filtered";; esac
        done
    done
    mv "$filtered" "$WORK/executables.txt"
fi

seq_names="automation_scheduler job_api reference_api"
is_sequential() {
    base="$(basename "$1")"
    for n in $seq_names; do
        case "$base" in "$n"*) return 0;; esac
    done
    return 1
}

run_one() {
    exe="$1"
    base="$(basename "$exe")"
    cache="$WORK/cache/$base"
    mkdir -p "$cache/data"
    log="$WORK/logs/$base.log"
    start=$(date +%s)
    XDG_CACHE_HOME="$cache" XDG_DATA_HOME="$cache/data" nice -n 10 "$exe" --test-threads="$THREADS" > "$log" 2>&1
    code=$?
    end=$(date +%s)
    echo "$base exit=$code $((end - start))s" >> "$WORK/results.txt"
    if [ $code -ne 0 ]; then
        echo "FAIL $base (log $log)" >&2
        tail -25 "$log" >&2
    fi
    return $code
}
export -f run_one
export WORK THREADS
: > "$WORK/results.txt"

# Parallel phase.
par="$WORK/parallel.txt"; seq="$WORK/sequential.txt"
: > "$par"; : > "$seq"
while IFS= read -r exe; do
    if is_sequential "$exe"; then echo "$exe" >> "$seq"; else echo "$exe" >> "$par"; fi
done < "$WORK/executables.txt"

par_failed=0
if [ -s "$par" ]; then
    # xargs -P runs lanes; each lane is a bash subshell with run_one.
    xargs -P "$LANES" -I{} bash -c 'run_one "$@"' _ {} < "$par" || par_failed=1
fi

# Sequential phase (shared fixed port 14226).
seq_failed=0
while IFS= read -r exe; do
    run_one "$exe" || seq_failed=1
done < "$seq"

echo "--- per-binary results ---"
sort -t' ' -k3 -rn "$WORK/results.txt" 2>/dev/null || cat "$WORK/results.txt"
grep -h '^test result:' "$WORK"/logs/*.log 2>/dev/null | awk '{p+=$4; f+=$6; i+=$8} END {print "passed="p+0" failed="f+0" ignored="i+0}'
echo "logs: $WORK/logs"

if [ $par_failed -ne 0 ] || [ $seq_failed -ne 0 ]; then
    exit 1
fi
echo "test-parallel: OK"

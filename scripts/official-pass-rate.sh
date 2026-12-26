#!/usr/bin/env bash
# Run the official-test suites (tests/official_*.rs, upstream-derived) and
# update the pass-rate section in README.md between markers.
#
# Each suite is a self-contained black-box test binary: it spawns its own
# server on a fixed port (all distinct: 14211..14222) and uses unique temp
# dirs/dbs, so suites are independent and safe to run concurrently. Builds
# run first, then suites run on two workers (background jobs + wait); each
# suite writes its own output file, and output/table rows are emitted in
# sorted suite order so runs are deterministic.
#
# Memory protection: every cargo invocation is serialized with flock(1) on
# /tmp/opencode/cargo-bench.lock. Phase 1 builds all test binaries with
# `cargo test --no-run` while holding that lock; phase 2 only execs the
# already-built test binaries (no cargo, so no concurrent compilation).
# CARGO_BUILD_JOBS defaults to 2.
#
# If a new suite reuses another suite's fixed PORT, keep those suites
# serialized (OFFICIAL_SEQUENTIAL=1) or give the new suite its own port.
#
# Env:
#   OFFICIAL_SEQUENTIAL=1  run suites one at a time instead of two workers
#   OFFICIAL_KEEP_LOGS=1   keep the per-suite temp logs and print their dir
#   CARGO_BUILD_JOBS       forwarded to cargo (default 2)
# Exit code: 0 iff every active test passed.
set -u
cd "$(dirname "$0")/.."

case "${1:-}" in
-h | --help)
	awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"
	exit 0
	;;
"") ;;
*)
	echo "usage: $0 [-h|--help]  (configure via OFFICIAL_* env vars)" >&2
	exit 2
	;;
esac

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

BASE_DIR=/tmp/opencode
if ! mkdir -p "$BASE_DIR" 2>/dev/null; then
	BASE_DIR="${TMPDIR:-/tmp}"
fi
WORK="$(mktemp -d "$BASE_DIR/official-pass-rate.XXXXXX")" || {
	echo "error: could not create work directory under $BASE_DIR" >&2
	exit 2
}
LOCK="$BASE_DIR/cargo-bench.lock"

cleanup() {
	if [ "${OFFICIAL_KEEP_LOGS:-0}" = "1" ]; then
		echo "suite logs kept in $WORK" >&2
	else
		rm -rf "$WORK"
	fi
}
trap cleanup EXIT

shopt -s nullglob
SUITES=()
for f in tests/official_*.rs; do
	SUITES+=("${f##*/}")
done
if [ "${#SUITES[@]}" -eq 0 ]; then
	echo "error: no tests/official_*.rs found" >&2
	exit 2
fi
mapfile -t SUITES < <(printf '%s\n' "${SUITES[@]}" | sed 's/\.rs$//' | LC_ALL=C sort)

# Build one test binary. cargo's JSON goes to a file; the executable path is
# extracted for the run phase and compile diagnostics are kept for failures.
build_suite() {
	local name="$1"
	local json="$WORK/$name.build.json"
	local log="$WORK/$name.build.log"
	local bin="$WORK/$name.bin"
	cargo test --test "$name" --no-run --message-format=json >"$json" 2>"$log" || true
	python3 - "$name" "$json" "$bin" "$log" <<'PY'
import json
import pathlib
import sys

name, json_path, bin_path, log_path = sys.argv[1:5]
executable = None
rendered = []
for line in pathlib.Path(json_path).read_text(errors="replace").splitlines():
    try:
        message = json.loads(line)
    except ValueError:
        continue
    reason = message.get("reason")
    if reason == "compiler-artifact" and message.get("executable"):
        target = message.get("target") or {}
        if target.get("name") == name and "test" in (target.get("kind") or []):
            executable = message["executable"]
    elif reason == "compiler-message":
        text = (message.get("message") or {}).get("rendered")
        if text:
            rendered.append(text)
if executable:
    pathlib.Path(bin_path).write_text(executable + "\n")
    sys.exit(0)
with open(log_path, "a", encoding="utf-8") as handle:
    handle.writelines(rendered)
sys.exit(1)
PY
}

build_all() {
	local name
	for name in "${SUITES[@]}"; do
		build_suite "$name"
	done
}

if command -v flock >/dev/null 2>&1; then
	exec 9>"$LOCK"
	if flock 9; then
		build_all
		flock -u 9
	else
		echo "warning: could not lock $LOCK; building without flock" >&2
		build_all
	fi
	exec 9>&-
else
	echo "warning: flock not found; cargo builds are not serialized" >&2
	build_all
fi

run_suite() {
	local name="$1"
	local bin_file="$WORK/$name.bin"
	local out="$WORK/$name.out"
	if [ ! -s "$bin_file" ]; then
		{
			echo "error: cargo test --no-run failed for $name"
			if [ -f "$WORK/$name.build.log" ]; then
				cat "$WORK/$name.build.log"
			fi
		} >"$out"
		return 1
	fi
	local bin
	bin="$(cat "$bin_file")"
	if [ ! -x "$bin" ]; then
		echo "error: test binary not executable: $bin" >"$out"
		return 1
	fi
	"$bin" >"$out" 2>&1
}

run_worker() {
	local name
	for name in "$@"; do
		run_suite "$name"
	done
}

WORKER0=()
WORKER1=()
if [ "${OFFICIAL_SEQUENTIAL:-0}" = "1" ]; then
	run_worker "${SUITES[@]}"
else
	# Longest-processing-time partition by test source size: largest suite
	# first onto the currently lighter worker. Ties keep sorted-name order.
	ORDER=()
	mapfile -t ORDER < <(
		for name in "${SUITES[@]}"; do
			printf '%s:%s\n' "$(wc -l <"tests/$name.rs")" "$name"
		done | LC_ALL=C sort -t: -k1,1nr -k2,2
	)
	load0=0
	load1=0
	for entry in "${ORDER[@]}"; do
		size="${entry%%:*}"
		name="${entry#*:}"
		if [ "$load0" -le "$load1" ]; then
			WORKER0+=("$name")
			load0=$((load0 + size))
		else
			WORKER1+=("$name")
			load1=$((load1 + size))
		fi
	done
	run_worker "${WORKER0[@]}" &
	pid0=$!
	if [ "${#WORKER1[@]}" -gt 0 ]; then
		run_worker "${WORKER1[@]}" &
		pid1=$!
		wait "$pid0" || true
		wait "$pid1" || true
	else
		wait "$pid0" || true
	fi
fi

for name in "${SUITES[@]}"; do
	printf '===== %s =====\n' "$name"
	if [ -f "$WORK/$name.out" ]; then
		cat "$WORK/$name.out"
	else
		echo "error: no output recorded for $name"
	fi
done

ROWS=""
total_pass=0
total_fail=0
total_ignored=0
status_all=0

for name in "${SUITES[@]}"; do
	out="$WORK/$name.out"
	line=""
	if [ -f "$out" ]; then
		line="$(grep -E '^test result:' "$out" | tail -1)"
	fi
	passed="$(printf '%s' "$line" | sed -E 's/.* ([0-9]+) passed.*/\1/')"
	failed="$(printf '%s' "$line" | sed -E 's/.* ([0-9]+) failed.*/\1/')"
	ignored="$(printf '%s' "$line" | sed -E 's/.* ([0-9]+) ignored.*/\1/')"
	case "$passed" in '' | *[!0-9]*) passed=0 ;; esac
	case "$failed" in '' | *[!0-9]*) failed=1 ;; esac
	case "$ignored" in '' | *[!0-9]*) ignored=0 ;; esac
	if [ "$failed" != "0" ]; then status_all=1; fi
	total_pass=$((total_pass + passed))
	total_fail=$((total_fail + failed))
	total_ignored=$((total_ignored + ignored))
	ROWS="${ROWS}| ${name} | ${passed} | ${failed} | ${ignored} |
"
done

active=$((total_pass + total_fail))
if [ "$active" -gt 0 ]; then
	pct="$(awk -v p="$total_pass" -v a="$active" 'BEGIN{printf "%.1f", (p/a)*100}')"
else
	pct="0.0"
fi

DATE="$(date -u +%Y-%m-%d)"
SECTION="$WORK/official-section.md"
{
	echo "<!-- OFFICIAL-TESTS:START -->"
	echo "### Official test suite pass rate: **${pct}%** (${total_pass}/${active} active tests pass, ${total_ignored} pending)"
	echo ""
	echo "_Auto-updated by CI (\`official-tests\` workflow) on ${DATE}. Suites port upstream \`packages/server/test\` (v2.6.7) black-box; real upstream \`bun test\` A-class results are in \`docs/upstream-shim.md\`._"
	echo ""
	echo "| Suite | Pass | Fail | Pending |"
	echo "|---|---:|---:|---:|"
	printf '%s' "$ROWS"
	echo "| **Total** | **${total_pass}** | **${total_fail}** | **${total_ignored}** |"
	echo "<!-- OFFICIAL-TESTS:END -->"
} >"$SECTION"

python3 - "$SECTION" <<'PY'
import pathlib
import sys

readme = pathlib.Path("README.md")
section = pathlib.Path(sys.argv[1]).read_text().rstrip()
text = readme.read_text()
start = "<!-- OFFICIAL-TESTS:START -->"
end = "<!-- OFFICIAL-TESTS:END -->"
if start in text and end in text:
    pre = text.split(start)[0]
    post = text.split(end)[1]
    text = pre + section + post
else:
    print("README has no OFFICIAL-TESTS markers; skipping pass-rate update")
    sys.exit(0)
readme.write_text(text)
print("README updated")
PY

echo "official pass rate: ${pct}% (${total_pass}/${active}, ${total_ignored} pending)"
cat "$SECTION"
exit "$status_all"

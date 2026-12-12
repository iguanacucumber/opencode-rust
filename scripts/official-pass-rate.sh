#!/usr/bin/env bash
# Run the official-test suites (tests/official_*.rs, upstream-derived) and
# update the pass-rate section in README.md between markers.
# Exit code: 0 iff every active test passed.
set -u
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

LOG="$(mktemp)"
ROWS=""
total_pass=0 total_fail=0 total_ignored=0
status_all=0

for f in tests/official_*.rs; do
	name="$(basename "$f" .rs)"
	out="$(cargo test --test "$name" 2>&1 | tee -a "$LOG")"
	line="$(printf '%s\n' "$out" | grep -E '^test result:' | tail -1)"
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
{
	echo "<!-- OFFICIAL-TESTS:START -->"
	echo "### Official test suite pass rate: **${pct}%** (${total_pass}/${active} active tests pass, ${total_ignored} pending)"
	echo ""
	echo "_Auto-updated by CI (\`official-tests\` workflow) on ${DATE}. Suites port upstream \`packages/server/test\` (v2.5.1) black-box; real upstream \`bun test\` A-class results are in \`docs/upstream-shim.md\`._"
	echo ""
	echo "| Suite | Pass | Fail | Pending |"
	echo "|---|---:|---:|---:|"
	printf '%s' "$ROWS"
	echo "| **Total** | **${total_pass}** | **${total_fail}** | **${total_ignored}** |"
	echo "<!-- OFFICIAL-TESTS:END -->"
} >/tmp/official-section.md

python3 - <<'PY'
import pathlib
readme = pathlib.Path("README.md")
section = pathlib.Path("/tmp/official-section.md").read_text().rstrip()
text = readme.read_text()
start = "<!-- OFFICIAL-TESTS:START -->"
end = "<!-- OFFICIAL-TESTS:END -->"
if start in text and end in text:
    pre = text.split(start)[0]
    post = text.split(end)[1]
    text = pre + section + post
else:
    text = text.rstrip() + "\n\n## Official test suite pass rate\n\n" + section + "\n"
readme.write_text(text)
print("README updated")
PY

echo "official pass rate: ${pct}% (${total_pass}/${active}, ${total_ignored} pending)"
cat /tmp/official-section.md
exit "$status_all"

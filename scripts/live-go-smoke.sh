#!/usr/bin/env bash
# Live smoke test for OpenCode Go through the Rust server.
# Starts opencode-rust on port 15229 with a temp DB, lists models,
# then iterates the candidate opencode-go models below IN ORDER:
# a fresh session + fresh prompt per candidate, polling the messages
# list until the assistant reply is persisted. The first candidate
# whose reply contains smoke-ok wins (exit 0).
#
# Candidates (in order):
#   glm-5.2, deepseek-v4.1-flash, minimax-m2.7, kimi-k3,
#   qwen3.7-plus, deepseek-v4-pro, claude-haiku-5-5
# Candidates absent from the live /api/model catalog are skipped
# (the server cannot execute a model it does not know: its prompt
# fails before any assistant message is persisted).
#
# Per-candidate outcomes:
#   - smoke-ok persisted                     -> PASS, exit 0
#   - access-denied class error              -> blocked; try next candidate
#       (HTTP 403/401, "isn't/not included", access/permission denied,
#        forbidden, or HTTP 400 naming plan/subscription/entitlement)
#   - any other persisted error or timeout   -> recorded; try next candidate
#   - server death                           -> FAIL immediately, exit 1
# If EVERY attempted candidate is access-denied, the account/plan
# evidently includes none of these models: a clear ACCOUNT-BLOCKED
# summary is printed and the script exits 3, distinct from a server
# or smoke failure (exit 1). That is an entitlement/key problem on
# the account side, not a server problem.
#
# Usage:
#   OPENCODE_API_KEY=... scripts/live-go-smoke.sh
#   (OPENCODE_GO_API_KEY is also accepted and used as the key)
# Env:
#   OPENCODE_RUST_BIN              binary path (default <repo>/target/debug/opencode-rust)
#   OPENCODE_GO_SMOKE_POLL_ATTEMPTS per-candidate poll budget in seconds (default 180)
#
# Key handling: the key is read from the environment only
# (OPENCODE_API_KEY, else OPENCODE_GO_API_KEY) and passed to the
# server child via the environment. It is never printed, logged,
# put on a command line, or written to a file.
#
# Exit: 0 = PASS, 1 = smoke failure, 2 = setup error or key absent,
#       3 = account-blocked (all attempted candidates access-denied).
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
PORT=15229
BASE="http://127.0.0.1:$PORT"
PROMPT_TEXT="Reply with smoke-ok"
EXPECT="smoke-ok"
POLL_ATTEMPTS="${OPENCODE_GO_SMOKE_POLL_ATTEMPTS:-180}"
CANDIDATES=(glm-5.2 deepseek-v4.1-flash minimax-m2.7 kimi-k3 qwen3.7-plus deepseek-v4-pro claude-haiku-5-5)

for arg in "$@"; do
	case "$arg" in
	-h | --help)
		printf 'usage: OPENCODE_API_KEY=... %s\n' "$0" >&2
		printf 'env: OPENCODE_RUST_BIN (default target/debug/opencode-rust); OPENCODE_GO_SMOKE_POLL_ATTEMPTS (default 180); port fixed at %s with a temp DB\n' "$PORT" >&2
		printf 'key: OPENCODE_API_KEY or OPENCODE_GO_API_KEY must be in env (env only; never echoed); absent -> exit 2\n' >&2
		printf 'models: tries %s in order, fresh prompt each; exit 3 = account-blocked (all access-denied)\n' "${CANDIDATES[*]}" >&2
		exit 0
		;;
	*)
		printf 'live-go-smoke: unknown argument: %s\n' "$arg" >&2
		exit 2
		;;
	esac
done

# Key gate first: no binary check, no server start, nothing on disk.
# The Go provider accepts OPENCODE_API_KEY with OPENCODE_GO_API_KEY
# as fallback (src/providers/go.rs from_env); mirror that here.
if [ -z "${OPENCODE_API_KEY:-}" ] && [ -n "${OPENCODE_GO_API_KEY:-}" ]; then
	OPENCODE_API_KEY="$OPENCODE_GO_API_KEY"
fi
if [ -z "${OPENCODE_API_KEY:-}" ]; then
	printf 'live-go-smoke: OPENCODE_API_KEY (or OPENCODE_GO_API_KEY) is not set in env; export OPENCODE_API_KEY=<key> and re-run (key is read from env only)\n' >&2
	exit 2
fi
export OPENCODE_API_KEY

err() { printf 'live-go-smoke: %s\n' "$*" >&2; }

if [ ! -x "$BIN" ]; then
	err "binary not found or not executable: $BIN"
	err "build first (cargo build) or set OPENCODE_RUST_BIN"
	exit 2
fi
command -v curl >/dev/null 2>&1 || {
	err "curl not found"; exit 2
}
command -v python3 >/dev/null 2>&1 || {
	err "python3 not found (needed to parse JSON responses)"; exit 2
}
case "$POLL_ATTEMPTS" in
'' | *[!0-9]*)
	printf 'live-go-smoke: OPENCODE_GO_SMOKE_POLL_ATTEMPTS must be a positive integer\n' >&2
	exit 2
	;;
esac
if [ "$POLL_ATTEMPTS" -lt 1 ]; then
	err "OPENCODE_GO_SMOKE_POLL_ATTEMPTS must be >= 1"
	exit 2
fi
if ! command -v fuser >/dev/null 2>&1; then
	err "warning: fuser not found; cleanup will kill by PID only"
fi

TMP=""
PID=""
cleanup() {
	if [ -n "$PID" ]; then
		kill "$PID" 2>/dev/null || true
		wait "$PID" 2>/dev/null || true
		PID=""
	fi
	if command -v fuser >/dev/null 2>&1; then
		fuser -k "${PORT}/tcp" 2>/dev/null || true
	fi
	if [ -n "$TMP" ]; then
		rm -rf "$TMP"
	fi
}
trap cleanup EXIT INT TERM

TMP="$(mktemp -d)"

log_tail() {
	tail -n 30 "$TMP/server.log" >&2 2>/dev/null || true
}

# Free the smoke port from any stale listener (previous run).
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

# --- start Rust server (temp DB; Go key inherited env-only) ----------------
export OPENCODE_RUST_PORT="$PORT"
export OPENCODE_RUST_HOST="127.0.0.1"
export OPENCODE_RUST_DB="$TMP/opencode-rust.db"
export OPENCODE_RUST_DIRECTORY="$TMP"

nice -n 10 "$BIN" >"$TMP/server.log" 2>&1 &
PID=$!

ready=0
for _ in $(seq 1 100); do
	if ! kill -0 "$PID" 2>/dev/null; then
		err "server exited early; log:"
		log_tail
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
	log_tail
	exit 2
fi
printf 'live-go-smoke: server ready at %s (pid %s)\n' "$BASE" "$PID"

# --- list models; keep only candidates present in the live catalog ---------
if ! curl -fsS --max-time 30 "$BASE/api/model" -o "$TMP/models.json"; then
	err "list models failed ($BASE/api/model)"
	exit 1
fi

python3 - "$TMP/models.json" "${CANDIDATES[@]}" >"$TMP/present.txt" <<'PY'
import json
import sys

try:
    with open(sys.argv[1]) as fh:
        payload = json.load(fh)
except Exception:
    sys.exit(1)
data = payload.get("data") if isinstance(payload, dict) else payload
if not isinstance(data, list):
    sys.exit(1)
present = set()
for m in data:
    if not isinstance(m, dict) or m.get("providerID") != "opencode-go":
        continue
    mid = m.get("modelID") or m.get("id")
    if isinstance(mid, str) and mid:
        present.add(mid)
for cand in sys.argv[2:]:
    if cand in present:
        print(cand)
PY

PRESENT=()
while IFS= read -r cand || [ -n "$cand" ]; do
	[ -n "$cand" ] || continue
	PRESENT+=("$cand")
done <"$TMP/present.txt"
if [ "${#PRESENT[@]}" -eq 0 ]; then
	err "none of the candidate opencode-go models (${CANDIDATES[*]}) is present in /api/model response; nothing attempted"
	exit 1
fi
printf 'live-go-smoke: candidate models in catalog (fresh prompt each, in order): %s\n' "${PRESENT[*]}"

# --- helpers ---------------------------------------------------------------
# Fresh session per attempt so a previous candidate's persisted error
# can never be mistaken for this attempt's outcome.
SID=""
create_session() {
	SID=""
	if ! curl -fsS --max-time 10 -X POST -H 'Content-Type: application/json' \
		--data '{"title":"live-go-smoke"}' "$BASE/api/session" -o "$TMP/session.json"; then
		return 1
	fi
	SID="$(python3 - "$TMP/session.json" <<'PY'
import json
import sys

try:
    with open(sys.argv[1]) as fh:
        payload = json.load(fh)
except Exception:
    sys.exit(1)
data = payload.get("data") if isinstance(payload, dict) else None
sid = data.get("id") if isinstance(data, dict) else None
if not sid:
    sys.exit(1)
print(sid)
PY
	)" || SID=""
	case "$SID" in
	'' | *[!A-Za-z0-9_-]*)
		SID=""
		return 1
		;;
	esac
	return 0
}

# Scanner prints exactly one of:
#   ok | pending | blocked:<oneline> | error:<oneline>
scan_messages() {
	python3 - "$TMP/messages.json" "$EXPECT" <<'PY'
import json
import sys

try:
    with open(sys.argv[1]) as fh:
        payload = json.load(fh)
except Exception:
    print("pending")
    raise SystemExit
expect = sys.argv[2].lower()
data = payload.get("data") if isinstance(payload, dict) else []
if not isinstance(data, list):
    print("pending")
    raise SystemExit
for msg in data:
    if not isinstance(msg, dict) or msg.get("type") != "assistant":
        continue
    if msg.get("finish") == "error" or msg.get("error"):
        err_text = ""
        err = msg.get("error")
        if isinstance(err, dict) and isinstance(err.get("message"), str):
            err_text = err["message"]
        elif isinstance(err, str):
            err_text = err
        if not err_text:
            parts = []
            content = msg.get("content")
            if isinstance(content, list):
                for part in content:
                    if isinstance(part, dict) and isinstance(part.get("text"), str):
                        parts.append(part["text"])
            err_text = "\n".join(parts)
        low = err_text.lower()
        oneline = " ".join(err_text.split())[:300]
        blocked = (
            "403" in low
            or "401" in low
            or "not included" in low
            or "isn't included" in low
            or "isnt included" in low
            or "included in opencode go" in low
            or "access denied" in low
            or "permission denied" in low
            or "forbidden" in low
            or (
                "400" in low
                and any(
                    k in low
                    for k in (
                        "subscription",
                        "entitlement",
                        "your plan",
                        "not available",
                    )
                )
            )
        )
        print(("blocked:" if blocked else "error:") + oneline)
        raise SystemExit
    texts = []
    content = msg.get("content")
    if isinstance(content, list):
        for part in content:
            if (
                isinstance(part, dict)
                and part.get("type") == "text"
                and isinstance(part.get("text"), str)
            ):
                texts.append(part["text"])
    if isinstance(msg.get("text"), str):
        texts.append(msg["text"])
    if expect in "\n".join(texts).lower():
        print("ok")
        raise SystemExit
print("pending")
PY
}

# --- iterate candidates: fresh prompt each until smoke-ok -------------------
ATTEMPTED=0
BLOCKED=0
SUMMARY=()

for MODEL_ID in "${PRESENT[@]}"; do
	ATTEMPTED=$((ATTEMPTED + 1))
	printf 'live-go-smoke: trying opencode-go/%s (attempt %s; fresh session + prompt)...\n' "$MODEL_ID" "$ATTEMPTED"

	if ! create_session; then
		err "create session failed; log:"
		log_tail
		exit 1
	fi
	printf 'live-go-smoke: session created: %s\n' "$SID"

	python3 - "$TMP/prompt.json" "$PROMPT_TEXT" "opencode-go" "$MODEL_ID" <<'PY'
import json
import sys

payload = {
    "text": sys.argv[2],
    "model": {"providerID": sys.argv[3], "id": sys.argv[4]},
}
with open(sys.argv[1], "w") as fh:
    json.dump(payload, fh)
PY

	http_code="$(curl -sS --max-time 30 -o "$TMP/prompt-resp.json" -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
		--data @"$TMP/prompt.json" "$BASE/api/session/$SID/prompt" 2>"$TMP/curl.err")" || http_code="000"

	case "$http_code" in
	2*)
		;;
	000)
		if ! kill -0 "$PID" 2>/dev/null; then
			err "server died during prompt POST for opencode-go/$MODEL_ID; log:"
			log_tail
			exit 1
		fi
		SUMMARY+=("$MODEL_ID: error (prompt POST transport failure)")
		err "opencode-go/$MODEL_ID prompt POST transport failure (server still up); recording and trying next candidate"
		continue
		;;
	*)
		detail="$(head -c 300 "$TMP/prompt-resp.json" 2>/dev/null | tr '\n\t' '  ')"
		sync_blocked=0
		case "$http_code" in
		401 | 403) sync_blocked=1 ;;
		esac
		if [ "$sync_blocked" = 0 ] && grep -qiE "not included|isn't included|included in opencode go" "$TMP/prompt-resp.json" 2>/dev/null; then
			sync_blocked=1
		fi
		if [ "$sync_blocked" = 1 ]; then
			BLOCKED=$((BLOCKED + 1))
			SUMMARY+=("$MODEL_ID: blocked (sync HTTP $http_code: $detail)")
		else
			SUMMARY+=("$MODEL_ID: error (sync HTTP $http_code: $detail)")
		fi
		printf 'live-go-smoke: opencode-go/%s prompt POST returned HTTP %s; trying next candidate\n' "$MODEL_ID" "$http_code" >&2
		continue
		;;
	esac
	printf 'live-go-smoke: prompt sent (%s); polling messages for persisted reply...\n' "$PROMPT_TEXT"

	status="pending"
	detail=""
	for _ in $(seq 1 "$POLL_ATTEMPTS"); do
		if ! kill -0 "$PID" 2>/dev/null; then
			err "server died while waiting for assistant reply; log:"
			log_tail
			exit 1
		fi
		if curl -fsS --max-time 10 "$BASE/api/session/$SID/message?limit=50" \
			-o "$TMP/messages.json" 2>/dev/null; then
			raw="$(scan_messages)"
			case "$raw" in
			ok)
				status="ok"
				break
				;;
			blocked:*)
				status="blocked"
				detail="${raw#blocked:}"
				break
				;;
			error:*)
				status="error"
				detail="${raw#error:}"
				break
				;;
			esac
		fi
		sleep 1
	done

	if [ "$status" = "ok" ]; then
		printf 'live-go-smoke: PASS session=%s model=opencode-go/%s reply=%s persisted (port %s)\n' \
			"$SID" "$MODEL_ID" "$EXPECT" "$PORT"
		exit 0
	fi

	if [ "$status" = "blocked" ]; then
		BLOCKED=$((BLOCKED + 1))
		SUMMARY+=("$MODEL_ID: blocked (access-denied: $detail)")
		printf 'live-go-smoke: opencode-go/%s access-denied (%s); trying next candidate\n' "$MODEL_ID" "$detail" >&2
		continue
	fi

	if [ "$status" = "error" ]; then
		SUMMARY+=("$MODEL_ID: error (provider call failed: $detail)")
		printf 'live-go-smoke: opencode-go/%s provider error (%s); trying next candidate\n' "$MODEL_ID" "$detail" >&2
		continue
	fi

	SUMMARY+=("$MODEL_ID: timeout (no reply containing '$EXPECT' within ~${POLL_ATTEMPTS}s)")
	printf 'live-go-smoke: opencode-go/%s timed out after ~%ss; trying next candidate\n' "$MODEL_ID" "$POLL_ATTEMPTS" >&2
done

# --- summary: account-blocked (exit 3) vs mixed failure (exit 1) ------------
SKIPPED=()
for cand in "${CANDIDATES[@]}"; do
	found=0
	for p in "${PRESENT[@]}"; do
		[ "$p" = "$cand" ] && found=1
	done
	[ "$found" = 0 ] && SKIPPED+=("$cand")
done

if [ "$ATTEMPTED" -gt 0 ] && [ "$BLOCKED" = "$ATTEMPTED" ]; then
	err "ACCOUNT-BLOCKED: all $ATTEMPTED attempted opencode-go candidate(s) were access-denied (403 / 400-not-included class); no candidate returned '$EXPECT'."
	for line in "${SUMMARY[@]}"; do
		err "  $line"
	done
	if [ "${#SKIPPED[@]}" -gt 0 ]; then
		err "  skipped (not in /api/model catalog, never attempted): ${SKIPPED[*]}"
	fi
	err "This is an account/plan entitlement problem (the key's plan includes none of these models), not a server failure. Check the plan/key entitlement for these models, then re-run. exit 3."
	exit 3
fi

err "smoke failed: no candidate returned '$EXPECT' ($BLOCKED of $ATTEMPTED attempted candidates were access-denied; the rest failed for other reasons):"
for line in "${SUMMARY[@]}"; do
	err "  $line"
done
if [ "${#SKIPPED[@]}" -gt 0 ]; then
	err "  skipped (not in /api/model catalog, never attempted): ${SKIPPED[*]}"
fi
log_tail
exit 1

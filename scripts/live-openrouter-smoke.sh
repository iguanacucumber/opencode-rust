#!/usr/bin/env bash
# Live smoke test for OpenRouter through the Rust server.
# Mirrors live-go-smoke.sh: starts opencode-rust on port 15262 with a
# temp DB, then for each candidate model creates a fresh session,
# prompts it, and polls the messages list until the assistant reply
# is persisted. Candidate order:
#   1. meta/muse-ember-1.1:free            (primary)
#   2. gemma free model(s) from /api/model (fallback on 429/404)
#   3. openrouter/free                     (fallback on 429/404)
# Fallback candidates are resolved from the live /api/model catalog
# (providerID=openrouter) and only attempted when the previous
# candidate fails with HTTP 429 (rate limited) or 404 (not found),
# whether that failure arrives synchronously from the prompt POST or
# as a persisted assistant error. Any other provider error, a timeout,
# or a dead server fails the smoke immediately.
#
# Usage:
#   OPENROUTER_API_KEY=... scripts/live-openrouter-smoke.sh
# Env:
#   OPENCODE_RUST_BIN              binary path (default <repo>/target/debug/opencode-rust)
#   OPENROUTER_SMOKE_POLL_ATTEMPTS per-candidate poll budget in seconds (default 180)
#
# Key handling: OPENROUTER_API_KEY is read from the environment only
# and passed to the server child via the environment. It is never
# printed, logged, put on a command line, or written to a file.
#
# Exit: 0 = PASS, 1 = smoke failure (including all candidates
# exhausted on 429/404), 2 = setup error or key absent.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
PORT=15262
BASE="http://127.0.0.1:$PORT"
PROMPT_TEXT="Reply with smoke-ok"
EXPECT="smoke-ok"
POLL_ATTEMPTS="${OPENROUTER_SMOKE_POLL_ATTEMPTS:-180}"
PRIMARY_MODEL="meta/muse-ember-1.1:free"

for arg in "$@"; do
	case "$arg" in
	-h | --help)
		printf 'usage: OPENROUTER_API_KEY=... %s\n' "$0" >&2
		printf 'env: OPENCODE_RUST_BIN (default target/debug/opencode-rust); OPENROUTER_SMOKE_POLL_ATTEMPTS (default 180); port fixed at %s with a temp DB\n' "$PORT" >&2
		printf 'key: OPENROUTER_API_KEY must be in env (env only; never echoed); absent -> exit 2\n' >&2
		printf 'models: %s, then gemma free, then openrouter/free (fallback on 429/404 only)\n' "$PRIMARY_MODEL" >&2
		exit 0
		;;
	*)
		printf 'live-openrouter-smoke: unknown argument: %s\n' "$arg" >&2
		exit 2
		;;
	esac
done

# Key gate first: no binary check, no server start, nothing on disk.
if [ -z "${OPENROUTER_API_KEY:-}" ]; then
	printf 'live-openrouter-smoke: OPENROUTER_API_KEY is not set in env; export OPENROUTER_API_KEY=<key> and re-run (key is read from env only)\n' >&2
	exit 2
fi
export OPENROUTER_API_KEY

err() { printf 'live-openrouter-smoke: %s\n' "$*" >&2; }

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
	printf 'live-openrouter-smoke: OPENROUTER_SMOKE_POLL_ATTEMPTS must be a positive integer\n' >&2
	exit 2
	;;
esac
if [ "$POLL_ATTEMPTS" -lt 1 ]; then
	err "OPENROUTER_SMOKE_POLL_ATTEMPTS must be >= 1"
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

# --- start Rust server (temp DB; OPENROUTER_API_KEY inherited env-only) ---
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
printf 'live-openrouter-smoke: server ready at %s (pid %s)\n' "$BASE" "$PID"

# --- list models; build candidate list (primary, gemma-free, openrouter/free) ---
# Candidates are confirmed against the live catalog: a model absent
# from /api/model cannot be executed by the server (its prompt fails
# before any assistant message is persisted), so it is never attempted.
if ! curl -fsS --max-time 30 "$BASE/api/model" -o "$TMP/models.json"; then
	err "list models failed ($BASE/api/model)"
	exit 1
fi

if ! python3 - "$TMP/models.json" "$PRIMARY_MODEL" >"$TMP/candidates.txt" <<'PY'
import json
import sys

try:
    with open(sys.argv[1]) as fh:
        payload = json.load(fh)
except Exception:
    sys.exit(1)
primary = sys.argv[2]
data = payload.get("data") if isinstance(payload, dict) else payload
if not isinstance(data, list):
    sys.exit(1)
or_ids = []
for m in data:
    if not isinstance(m, dict) or m.get("providerID") != "openrouter":
        continue
    mid = m.get("modelID") or m.get("id")
    if isinstance(mid, str) and mid and mid not in or_ids:
        or_ids.append(mid)

out = []


def add(mid):
    if mid and mid not in out:
        out.append(mid)


add(primary if primary in or_ids else None)
gemma = [i for i in or_ids if "gemma" in i.lower() and "free" in i.lower()]
gemma.sort(key=lambda i: (0 if i.lower().endswith(":free") else 1, i))
for mid in gemma[:2]:
    add(mid)
add("openrouter/free" if "openrouter/free" in or_ids else None)
if not out:
    sys.exit(1)
for mid in out:
    print(mid)
PY
then
	err "no usable openrouter candidate model found in /api/model response (looked for $PRIMARY_MODEL, a gemma free model, openrouter/free)"
	exit 1
fi

CANDIDATES=()
while IFS= read -r cand || [ -n "$cand" ]; do
	[ -n "$cand" ] || continue
	CANDIDATES+=("$cand")
done <"$TMP/candidates.txt"
if [ "${#CANDIDATES[@]}" -eq 0 ]; then
	err "no usable openrouter candidate model found in /api/model response"
	exit 1
fi
printf 'live-openrouter-smoke: candidate models (fallback on 429/404): %s\n' "${CANDIDATES[*]}"

# --- helpers ---------------------------------------------------------------
# Fresh session per attempt so a previous candidate's persisted error
# can never be mistaken for this attempt's outcome.
SID=""
create_session() {
	SID=""
	if ! curl -fsS --max-time 10 -X POST -H 'Content-Type: application/json' \
		--data '{"title":"live-openrouter-smoke"}' "$BASE/api/session" -o "$TMP/session.json"; then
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
#   ok | pending | error429:<oneline> | error404:<oneline> | error:<oneline>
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
        if (
            "429" in low
            or "rate limit" in low
            or "rate-limit" in low
            or "too many requests" in low
        ):
            print(f"error429:{oneline}")
        elif "404" in low or "not found" in low:
            print(f"error404:{oneline}")
        else:
            print(f"error:{oneline}")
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

# --- try each candidate until smoke-ok is persisted ------------------------
SUMMARY=()
for MODEL_ID in "${CANDIDATES[@]}"; do
	printf 'live-openrouter-smoke: trying openrouter/%s (fresh session + prompt)...\n' "$MODEL_ID"

	if ! create_session; then
		err "create session failed; log:"
		log_tail
		exit 1
	fi
	printf 'live-openrouter-smoke: session created: %s\n' "$SID"

	python3 - "$TMP/prompt.json" "$PROMPT_TEXT" "openrouter" "$MODEL_ID" <<'PY'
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
	429 | 404)
		SUMMARY+=("$MODEL_ID: sync HTTP $http_code from prompt POST (fallback trigger)")
		printf 'live-openrouter-smoke: openrouter/%s prompt POST returned HTTP %s; falling back to next candidate\n' "$MODEL_ID" "$http_code" >&2
		continue
		;;
	000)
		err "prompt POST transport failure for openrouter/$MODEL_ID; curl error:"
		cat "$TMP/curl.err" >&2 2>/dev/null || true
		log_tail
		exit 1
		;;
	*)
		err "prompt POST for openrouter/$MODEL_ID returned HTTP $http_code; body:"
		head -c 300 "$TMP/prompt-resp.json" >&2 2>/dev/null || true
		printf '\n' >&2
		log_tail
		exit 1
		;;
	esac
	printf 'live-openrouter-smoke: prompt sent (%s); polling messages for persisted reply...\n' "$PROMPT_TEXT"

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
			error429:*)
				status="fallback429"
				detail="${raw#error429:}"
				break
				;;
			error404:*)
				status="fallback404"
				detail="${raw#error404:}"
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
		printf 'live-openrouter-smoke: PASS session=%s model=openrouter/%s reply=%s persisted (port %s)\n' \
			"$SID" "$MODEL_ID" "$EXPECT" "$PORT"
		exit 0
	fi

	if [ "$status" = "fallback429" ] || [ "$status" = "fallback404" ]; then
		code="429"
		[ "$status" = "fallback404" ] && code="404"
		SUMMARY+=("$MODEL_ID: persisted assistant error HTTP $code: $detail")
		printf 'live-openrouter-smoke: openrouter/%s failed with HTTP %s (%s); falling back to next candidate\n' "$MODEL_ID" "$code" "$detail" >&2
		continue
	fi

	if [ "$status" = "error" ]; then
		err "assistant error persisted for openrouter/$MODEL_ID (provider call failed, not a 429/404 fallback trigger): $detail; log:"
		log_tail
		exit 1
	fi

	err "timeout after ~${POLL_ATTEMPTS}s: no assistant reply containing '$EXPECT' persisted for openrouter/$MODEL_ID; log:"
	log_tail
	exit 1
done

err "all openrouter candidates exhausted on 429/404 fallback triggers; no candidate returned '$EXPECT':"
for line in "${SUMMARY[@]}"; do
	err "  $line"
done
exit 1

#!/usr/bin/env bash
# Live smoke test for OpenCode Go through the Rust server.
# Starts opencode-rust on port 15229 with a temp DB, creates a session,
# lists models (picks an opencode-go chat model), prompts it, then polls
# the messages list until the assistant reply is persisted.
#
# Usage:
#   OPENCODE_API_KEY=... scripts/live-go-smoke.sh
# Env:
#   OPENCODE_RUST_BIN  binary path (default <repo>/target/debug/opencode-rust)
#
# Key handling: OPENCODE_API_KEY is read from the environment only and
# passed to the server child via the environment. It is never printed,
# logged, put on a command line, or written to a file.
#
# Exit: 0 = PASS, 1 = smoke failure, 2 = setup error or key absent.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OPENCODE_RUST_BIN:-$ROOT/target/debug/opencode-rust}"
PORT=15229
BASE="http://127.0.0.1:$PORT"
PROMPT_TEXT="Reply with smoke-ok"
EXPECT="smoke-ok"
POLL_ATTEMPTS=180

for arg in "$@"; do
	case "$arg" in
	-h | --help)
		printf 'usage: OPENCODE_API_KEY=... %s\n' "$0" >&2
		printf 'env: OPENCODE_RUST_BIN (default target/debug/opencode-rust); port fixed at %s with a temp DB\n' "$PORT" >&2
		printf 'key: OPENCODE_API_KEY must be in env (env only; never echoed); absent -> exit 2\n' >&2
		exit 0
		;;
	*)
		printf 'live-go-smoke: unknown argument: %s\n' "$arg" >&2
		exit 2
		;;
	esac
done

# Key gate first: no binary check, no server start, nothing on disk.
if [ -z "${OPENCODE_API_KEY:-}" ]; then
	printf 'live-go-smoke: OPENCODE_API_KEY is not set in env; export OPENCODE_API_KEY=<key> and re-run (key is read from env only)\n' >&2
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

# --- start Rust server (temp DB; OPENCODE_API_KEY inherited env-only) ---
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

# --- create session ---------------------------------------------------------
if ! curl -fsS --max-time 10 -X POST -H 'Content-Type: application/json' \
	--data '{"title":"live-go-smoke"}' "$BASE/api/session" -o "$TMP/session.json"; then
	err "create session failed; log:"
	log_tail
	exit 1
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
	err "create session: no usable session id in response"
	exit 1
	;;
esac
printf 'live-go-smoke: session created: %s\n' "$SID"

# --- list models; find an opencode-go model ---------------------------------
if ! curl -fsS --max-time 30 "$BASE/api/model" -o "$TMP/models.json"; then
	err "list models failed ($BASE/api/model)"
	exit 1
fi

MODEL_ID=""
MODEL_PID=""
read -r MODEL_PID MODEL_ID <<EOF
$(python3 - "$TMP/models.json" <<'PY'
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
go = [
    m for m in data
    if isinstance(m, dict) and m.get("providerID") == "opencode-go"
    and (m.get("modelID") or m.get("id"))
]
chat = [m for m in go if m.get("type") == "chat"]
pick = (chat or go)
if not pick:
    sys.exit(1)
m = pick[0]
print(m.get("providerID", ""), m.get("modelID") or m.get("id") or "")
PY
)
EOF

if [ -z "$MODEL_ID" ] || [ -z "$MODEL_PID" ]; then
	err "no opencode-go model found in /api/model response"
	exit 1
fi
printf 'live-go-smoke: opencode-go model: %s/%s\n' "$MODEL_PID" "$MODEL_ID"

# --- prompt (async on the server; reply lands in the messages list) -------
python3 - "$TMP/prompt.json" "$PROMPT_TEXT" "$MODEL_PID" "$MODEL_ID" <<'PY'
import json
import sys

payload = {
    "text": sys.argv[2],
    "model": {"providerID": sys.argv[3], "id": sys.argv[4]},
}
with open(sys.argv[1], "w") as fh:
    json.dump(payload, fh)
PY

if ! curl -fsS --max-time 30 -X POST -H 'Content-Type: application/json' \
	--data @"$TMP/prompt.json" "$BASE/api/session/$SID/prompt" \
	-o "$TMP/prompt-resp.json"; then
	err "prompt request failed; log:"
	log_tail
	exit 1
fi
printf 'live-go-smoke: prompt sent (%s); polling messages for persisted reply...\n' "$PROMPT_TEXT"

# --- poll messages until the assistant reply is persisted -------------------
# Scanner prints exactly one of: ok | error | pending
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
        print("error")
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

status="pending"
for _ in $(seq 1 "$POLL_ATTEMPTS"); do
	if ! kill -0 "$PID" 2>/dev/null; then
		err "server died while waiting for assistant reply; log:"
		log_tail
		exit 1
	fi
	if curl -fsS --max-time 10 "$BASE/api/session/$SID/message?limit=50" \
		-o "$TMP/messages.json" 2>/dev/null; then
		status="$(scan_messages)"
		case "$status" in
		ok) break ;;
		error) break ;;
		esac
	fi
	sleep 1
done

if [ "$status" = "ok" ]; then
	printf 'live-go-smoke: PASS session=%s model=%s/%s reply=%s persisted (port %s)\n' \
		"$SID" "$MODEL_PID" "$MODEL_ID" "$EXPECT" "$PORT"
	exit 0
fi

if [ "$status" = "error" ]; then
	err "assistant error persisted in messages list (provider call failed); log:"
	log_tail
	exit 1
fi

err "timeout after ~${POLL_ATTEMPTS}s: no assistant reply containing '$EXPECT' persisted in messages list; log:"
log_tail
exit 1

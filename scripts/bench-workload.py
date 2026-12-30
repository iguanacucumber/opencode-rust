#!/usr/bin/env python3
"""Long-context benchmark workload for opencode-rust.

Starts a throwaway server with a deterministic local OpenAI-compatible mock
provider and exercises:

  * a ~200K-token session context (BENCH_CONTEXT_TOKENS, default 200000),
  * 8 image reads (BENCH_IMAGE_READS, default 8),
  * 8 parallel subagents (BENCH_SUBAGENTS, default 8),
  * a project skill, a local plugin, and a local stdio MCP server.

The mock provider synchronizes all subagent requests on a barrier so the
benchmark verifies real concurrent subagent work instead of sequential calls.
Peak RSS comes from /proc/<pid>/status VmHWM (plus periodic VmRSS samples);
CPU time comes from /proc/<pid>/stat utime+stime across the whole workload.
Prints one TSV header row + one data row to stdout, progress to stderr.
"""

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BENCH_PASSWORD = os.environ.get("BENCH_PASSWORD", "")

MOCK_PROVIDER_CONFIG = "mock"
MOCK_MODEL_ID = "mock-1"
SKILL_ID = "bench"
PLUGIN_ID = "bench-plugin"
PLUGIN_TOOL = "bench_plugin"
MCP_SERVER = "benchmcp"
MCP_TOOL = "ping"
MCP_MAPPED_TOOL = f"{MCP_SERVER}_{MCP_TOOL}"
AGENT_ID = "bench-worker"

SETUP_MARKER = "BENCH_CONTEXT_SETUP"
WORKLOAD_MARKER = "BENCH_WORKLOAD_PROMPT"
SETUP_DONE = "BENCH_SETUP_DONE"
WORKLOAD_DONE = "BENCH_WORKLOAD_DONE"


def log(message):
    print(f"bench-workload: {message}", file=sys.stderr, flush=True)


def http_json(port, method, path, payload=None, timeout=120):
    """Small stdlib HTTP helper returning (status, parsed JSON or text)."""
    url = f"http://127.0.0.1:{port}{path}"
    data = None
    headers = {"Accept": "application/json"}
    if BENCH_PASSWORD:
        import base64

        headers["Authorization"] = (
            "Basic " + base64.b64encode(f"opencode:{BENCH_PASSWORD}".encode()).decode()
        )
    if payload is not None:
        data = json.dumps(payload, separators=(",", ":")).encode()
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=timeout) as response:
            raw = response.read()
            status = response.status
    except urllib.error.HTTPError as error:
        raw = error.read()
        status = error.code
    except Exception as error:  # noqa: BLE001 - print a useful benchmark error
        raise RuntimeError(f"{method} {path} failed: {error}") from error
    if not raw:
        return status, None
    try:
        return status, json.loads(raw)
    except Exception:  # noqa: BLE001 - some routes return plain text on errors
        return status, raw.decode("utf-8", "replace")


def expect_json(port, method, path, payload=None, expected=200, timeout=120):
    status, body = http_json(port, method, path, payload, timeout=timeout)
    if status != expected:
        raise RuntimeError(
            f"{method} {path} -> HTTP {status}, expected {expected}: {body!r}"
        )
    return body


def message_text(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = []
        for part in content:
            if isinstance(part, str):
                parts.append(part)
            elif isinstance(part, dict):
                text = part.get("text")
                if isinstance(text, str):
                    parts.append(text)
        return "\n".join(parts)
    text = message.get("text")
    return text if isinstance(text, str) else ""


def last_message(port, session_id, timeout=60, predicate=None):
    deadline = time.time() + timeout
    last_body = None
    while time.time() < deadline:
        status, body = http_json(
            port,
            "GET",
            f"/api/session/{session_id}/message?limit=1&order=desc&type=assistant",
            timeout=30,
        )
        if status == 200 and isinstance(body, dict):
            items = body.get("data") or []
            if items:
                item = items[-1]
                if predicate is None or predicate(item):
                    return item
                last_body = item
        time.sleep(0.025)
    raise RuntimeError(
        f"timed out waiting for last message in {session_id}; last={last_body!r}"
    )


def assistant_done(item, marker):
    return (
        item.get("type") == "assistant"
        and item.get("finish") == "stop"
        and marker in message_text(item)
    )


def wait_until(description, condition, timeout=120):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if condition():
            return
        time.sleep(0.01)
    raise RuntimeError(f"timed out waiting for {description}")


def proc_cpu_ticks(pid):
    with open(f"/proc/{pid}/stat", encoding="ascii") as handle:
        stat = handle.read()
    # /proc/pid/stat comm is parenthesized and may contain spaces.
    rest = stat.rsplit(")", 1)[1].split()
    return int(rest[11]), int(rest[12])


def proc_status(pid):
    values = {}
    with open(f"/proc/{pid}/status", encoding="ascii") as handle:
        for line in handle:
            if line.startswith(("VmRSS:", "VmHWM:", "Threads:")):
                key, _, rest = line.partition(":")
                values[key] = int(rest.split()[0])
    return values


class MemorySampler(threading.Thread):
    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid = pid
        self.stop_event = threading.Event()
        self.peak_rss_kb = 0
        self.samples = 0

    def run(self):
        while not self.stop_event.is_set():
            try:
                rss = proc_status(self.pid).get("VmRSS", 0)
                if rss > self.peak_rss_kb:
                    self.peak_rss_kb = rss
                self.samples += 1
            except (FileNotFoundError, ProcessLookupError):
                break
            self.stop_event.wait(0.01)


class MockProviderState:
    def __init__(self, images, subagents, image_files):
        self.images = images
        self.subagents = subagents
        self.image_files = image_files
        self.lock = threading.Lock()
        self.barrier = threading.Barrier(subagents)
        self.barrier_ok = False
        self.barrier_error = None
        self.releases = [threading.Event() for _ in range(subagents)]
        self.active = 0
        self.active_children = 0
        self.max_active_children = 0
        self.child_slots = 0
        self.stats = {
            "setup": 0,
            "workload": 0,
            "step2": 0,
            "children": 0,
            "wakes": 0,
            "wake_responses": 0,
            "other": 0,
            "total": 0,
        }

    def increment(self, key):
        with self.lock:
            self.stats[key] += 1
            self.stats["total"] += 1
            return self.stats[key]


def classify_mock_request(body):
    messages = body.get("messages") if isinstance(body, dict) else None
    if not isinstance(messages, list):
        return "other"
    last_user = None
    for message in reversed(messages):
        if isinstance(message, dict) and message.get("role") == "user":
            last_user = message
            break
    last_text = message_text(last_user) if last_user else ""
    if last_text.startswith("You are a subagent spawned by another session."):
        return "child"
    if "<background-result kind=" in last_text:
        return "wake"
    if any(
        isinstance(message, dict) and message.get("role") == "tool"
        for message in messages
    ):
        return "step2"
    if WORKLOAD_MARKER in last_text:
        return "workload"
    if SETUP_MARKER in last_text:
        return "setup"
    return "other"


def sse_frame(value):
    return f"data: {json.dumps(value, separators=(',', ':'))}\n\n".encode()


def stop_parts(text):
    return [
        sse_frame({"choices": [{"index": 0, "delta": {"content": text}}]}),
        sse_frame({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        b"data: [DONE]\n\n",
    ]


def tool_call_parts(calls):
    parts = []
    for index, (call_id, name, arguments) in enumerate(calls):
        parts.append(
            sse_frame(
                {
                    "choices": [
                        {
                            "index": 0,
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": index,
                                        "id": call_id,
                                        "type": "function",
                                        "function": {
                                            "name": name,
                                            "arguments": json.dumps(
                                                arguments, separators=(",", ":")
                                            ),
                                        },
                                    }
                                ]
                            },
                        }
                    ]
                }
            )
        )
    parts.append(
        sse_frame(
            {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}
        )
    )
    parts.append(b"data: [DONE]\n\n")
    return parts


class MockProviderHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        return

    def read_body(self):
        length_header = self.headers.get("Content-Length")
        if length_header is not None:
            length = int(length_header)
            return self.rfile.read(length)
        if (self.headers.get("Transfer-Encoding") or "").lower() == "chunked":
            chunks = bytearray()
            while True:
                line = self.rfile.readline().strip()
                size = int(line.split(b";", 1)[0], 16)
                if size == 0:
                    self.rfile.readline()
                    break
                chunks.extend(self.rfile.read(size))
                self.rfile.read(2)
            return bytes(chunks)
        return b""

    def write_sse(self, parts):
        self.wfile.write(
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: text/event-stream\r\n"
            b"Transfer-Encoding: chunked\r\n"
            b"Connection: close\r\n\r\n"
        )
        for part in parts:
            self.wfile.write(f"{len(part):x}\r\n".encode() + part + b"\r\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()
        self.close_connection = True

    def do_POST(self):
        state = self.server.bench_state
        with state.lock:
            state.active += 1
        try:
            raw = self.read_body()
            try:
                body = json.loads(raw)
            except Exception:  # noqa: BLE001 - malformed test provider request
                body = None
            kind = classify_mock_request(body)
            if kind == "child":
                with state.lock:
                    slot = state.child_slots
                    state.child_slots += 1
                    state.active_children += 1
                    state.max_active_children = max(
                        state.max_active_children, state.active_children
                    )
                try:
                    try:
                        state.barrier.wait(timeout=20)
                        with state.lock:
                            state.barrier_ok = True
                    except threading.BrokenBarrierError as error:
                        with state.lock:
                            state.barrier_error = str(error)
                    if slot < state.subagents:
                        state.releases[slot].wait(timeout=40)
                    self.write_sse(stop_parts(f"BENCH_CHILD_{slot}_DONE"))
                    state.increment("children")
                finally:
                    with state.lock:
                        state.active_children -= 1
                return
            if kind == "wake":
                wake_index = state.increment("wakes")
                if wake_index < state.subagents:
                    state.releases[wake_index].set()
                self.write_sse(stop_parts(f"BENCH_WAKE_{wake_index}_DONE"))
                with state.lock:
                    state.stats["wake_responses"] += 1
                return
            if kind == "setup":
                state.increment("setup")
                self.write_sse(stop_parts(SETUP_DONE))
                return
            if kind == "workload":
                calls = []
                for index in range(state.subagents):
                    calls.append(
                        (
                            f"call_sub_{index}",
                            "subagent",
                            {
                                "agent": AGENT_ID,
                                "description": f"parallel benchmark task {index}",
                                "prompt": f"parallel benchmark work {index}",
                            },
                        )
                    )
                for index in range(state.images):
                    calls.append(
                        (
                            f"call_img_{index}",
                            "read",
                            {"path": state.image_files[index]},
                        )
                    )
                calls.append(("call_skill", "skill", {"id": SKILL_ID}))
                calls.append(("call_plugin", PLUGIN_TOOL, {"value": "ok"}))
                calls.append(("call_mcp", MCP_MAPPED_TOOL, {"value": "ok"}))
                state.increment("workload")
                self.write_sse(tool_call_parts(calls))
                return
            if kind == "step2":
                state.increment("step2")
                self.write_sse(stop_parts(WORKLOAD_DONE))
                state.releases[0].set()
                return
            state.increment("other")
            self.write_sse(stop_parts("BENCH_OTHER_DONE"))
        except (BrokenPipeError, ConnectionResetError):
            pass
        finally:
            with state.lock:
                state.active -= 1


class MockProvider:
    def __init__(self, images, subagents, image_files):
        self.state = MockProviderState(images, subagents, image_files)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), MockProviderHandler)
        self.server.daemon_threads = True
        self.server.bench_state = self.state
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def start(self):
        self.thread.start()

    def stop(self):
        self.server.shutdown()
        self.server.server_close()


MCP_SERVER_PY = r"""import json
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": "bench-mcp", "version": "1"},
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{
            "name": "ping",
            "description": "Benchmark MCP ping",
            "inputSchema": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
            },
        }]}})
    elif method == "tools/call":
        params = msg.get("params") or {}
        args = params.get("arguments") or {}
        if params.get("name") == "ping":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "mcp-pong:" + str(args.get("value", ""))}],
                "isError": False,
            }})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "unknown tool"}],
                "isError": True,
            }})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})
"""

PLUGIN_JS = r"""export default {
  id: "bench-plugin",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "bench_plugin",
        description: "Benchmark plugin echo",
        input: {
          type: "object",
          properties: { value: { type: "string" } },
        },
        execute: async (input) => {
          return {
            content: "plugin-pong:" + (input && input.value ? input.value : ""),
          };
        },
      });
    });
  },
};
"""

SKILL_MD = """---
name: Benchmark Skill
description: Deterministic skill used by the long-context benchmark.
---
# Benchmark Skill

This skill is loaded into the long-context workload to exercise project skill
discovery, prompt-level skill attachment, and the skill tool. Its instructions
are intentionally small; the surrounding 200K-token context dominates memory.

1. Prefer small, focused tool calls.
2. Keep the benchmark deterministic.
3. Do not call external networks.
"""


def build_seed_text(chars):
    unit = (
        "Context datum: the quick brown fox jumps over the lazy dog 0123456789abcdef.\n"
    )
    repeats = (chars // len(unit)) + 2
    return (unit * repeats)[:chars]


def make_image_bytes(index, size):
    import struct
    import zlib

    def chunk(kind, data):
        return (
            struct.pack(">I", len(data))
            + kind
            + data
            + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
        )

    width = 8
    height = 8
    header = b"\x89PNG\r\n\x1a\n"
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    row = b"\x00" + bytes((index * 31 + i) % 256 for i in range(width * 3))
    idat = zlib.compress(row * height)
    iend = chunk(b"IEND", b"")
    base = [
        header,
        chunk(b"IHDR", ihdr),
        chunk(b"IDAT", idat),
        iend,
    ]
    base_size = sum(len(part) for part in base)
    if size < base_size:
        raise ValueError(f"image size {size} too small for PNG header ({base_size})")
    padding = size - base_size
    if padding >= 12:
        keyword = b"Comment\x00"
        text_len = padding - 12 - len(keyword)
        unit = b"bench-padding-"
        text = keyword + (unit * (text_len // len(unit) + 1))[:text_len]
        return (
            header
            + chunk(b"IHDR", ihdr)
            + chunk(b"tEXt", text)
            + chunk(b"IDAT", idat)
            + iend
        )
    return b"".join(base)[:size]


def setup_workdir(tmp, images, image_bytes, mock_port):
    os.makedirs(os.path.join(tmp, "images"), exist_ok=True)
    os.makedirs(os.path.join(tmp, ".opencode", "skills", SKILL_ID), exist_ok=True)
    os.makedirs(os.path.join(tmp, "bench-plugin"), exist_ok=True)
    os.makedirs(os.path.join(tmp, "empty-global"), exist_ok=True)
    os.makedirs(os.path.join(tmp, "empty-system"), exist_ok=True)
    os.makedirs(os.path.join(tmp, "cache"), exist_ok=True)
    image_files = []
    for index in range(images):
        rel = f"images/image_{index}.png"
        with open(os.path.join(tmp, rel), "wb") as handle:
            handle.write(make_image_bytes(index, image_bytes))
        image_files.append(rel)
    with open(
        os.path.join(tmp, ".opencode", "skills", SKILL_ID, "SKILL.md"),
        "w",
        encoding="utf-8",
    ) as handle:
        handle.write(SKILL_MD)
    with open(
        os.path.join(tmp, "bench-plugin", "index.js"), "w", encoding="utf-8"
    ) as handle:
        handle.write(PLUGIN_JS)
    mcp_path = os.path.join(tmp, "bench_mcp.py")
    with open(mcp_path, "w", encoding="utf-8") as handle:
        handle.write(MCP_SERVER_PY)
    config = {
        "providers": {
            MOCK_PROVIDER_CONFIG: {
                "name": "Benchmark Mock Provider",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {
                    "baseURL": f"http://127.0.0.1:{mock_port}",
                    "apiKey": "bench-test-key",
                    "fetchModels": False,
                },
                "models": {
                    MOCK_MODEL_ID: {
                        "name": "Benchmark Mock Model",
                        "limit": {"context": 200000, "output": 4096},
                        "capabilities": {
                            "tools": True,
                            "input": ["text", "image"],
                            "output": ["text"],
                        },
                    }
                },
            }
        },
        "model": f"{MOCK_PROVIDER_CONFIG}/{MOCK_MODEL_ID}",
        "agents": {
            AGENT_ID: {
                "mode": "subagent",
                "description": "Benchmark parallel worker",
            }
        },
        "plugins": ["./bench-plugin"],
        "mcp": {
            "servers": {
                MCP_SERVER: {
                    "type": "local",
                    "command": ["python3", mcp_path],
                    "timeout": {"startup": 10000, "catalog": 10000, "execution": 10000},
                }
            }
        },
        "compaction": {"auto": False},
    }
    with open(os.path.join(tmp, "opencode.json"), "w", encoding="utf-8") as handle:
        json.dump(config, handle, indent=2)
    return image_files


def wait_for_server(proc, port, timeout=30):
    deadline = time.time() + timeout
    last_error = None
    while time.time() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early with status {proc.returncode}")
        try:
            status, _ = http_json(port, "GET", "/api/info", timeout=2)
            if status == 200:
                return
        except Exception as error:  # noqa: BLE001 - poll until ready
            last_error = error
        time.sleep(0.05)
    raise RuntimeError(f"server did not become ready: {last_error}")


def tool_parts(messages):
    parts = []
    for message in messages:
        content = message.get("content")
        if isinstance(content, list):
            for part in content:
                if isinstance(part, dict) and part.get("type") == "tool":
                    parts.append(part)
    return parts


def tool_part_status(part):
    state = part.get("state")
    if isinstance(state, dict):
        return state.get("status")
    return part.get("status")


def tool_part_text(part):
    state = part.get("state")
    items = state.get("content") if isinstance(state, dict) else part.get("content")
    if not isinstance(items, list):
        return ""
    texts = []
    for item in items:
        if isinstance(item, dict) and isinstance(item.get("text"), str):
            texts.append(item["text"])
    return "\n".join(texts)


def verify_workload(port, session_id, state, args):
    if not state.barrier_ok:
        raise RuntimeError(f"8-way subagent barrier failed: {state.barrier_error!r}")
    if state.max_active_children < args.subagents:
        raise RuntimeError(
            f"only {state.max_active_children} subagent requests were concurrent (expected {args.subagents})"
        )
    # Subagent completion is verified from the tool parts and synthetic
    # notices below; the job list may already be consumed by the final wake.
    status, messages_body = http_json(
        port,
        "GET",
        f"/api/session/{session_id}/message?order=asc&limit=200",
        timeout=120,
    )
    if status != 200:
        raise RuntimeError(f"GET messages failed: HTTP {status} {messages_body!r}")
    messages = messages_body.get("data") if isinstance(messages_body, dict) else []
    parts = tool_parts(messages)
    by_name = {}
    for part in parts:
        by_name.setdefault(part.get("name"), []).append(part)
    read_parts = [
        part
        for part in by_name.get("read", [])
        if tool_part_status(part) == "completed"
    ]
    if len(read_parts) < args.images:
        raise RuntimeError(
            f"expected {args.images} completed image reads, got {len(read_parts)}"
        )
    for part in read_parts[: args.images]:
        state_data = part.get("state") if isinstance(part.get("state"), dict) else {}
        items = state_data.get("content") if isinstance(state_data, dict) else []
        has_file = any(
            isinstance(item, dict)
            and item.get("type") == "file"
            and isinstance(item.get("uri"), str)
            and (
                item["uri"].startswith("media:")
                or item["uri"].startswith("data:image/png;base64,")
            )
            for item in (items or [])
        )
        if not has_file:
            raise RuntimeError(f"image read missing file media content: {part!r}")
    sub_parts = [
        part
        for part in by_name.get("subagent", [])
        if tool_part_status(part) == "completed"
    ]
    if len(sub_parts) < args.subagents:
        raise RuntimeError(
            f"expected {args.subagents} completed subagent tool calls, got {len(sub_parts)}"
        )
    child_ids = set()
    for part in sub_parts[: args.subagents]:
        metadata = (
            part.get("state", {}).get("metadata", {})
            if isinstance(part.get("state"), dict)
            else {}
        )
        child_id = metadata.get("sessionID") if isinstance(metadata, dict) else None
        if not isinstance(child_id, str) or not child_id.startswith("ses_"):
            raise RuntimeError(f"subagent tool call missing child session id: {part!r}")
        child_ids.add(child_id)
    if len(child_ids) < args.subagents:
        raise RuntimeError(
            f"expected {args.subagents} distinct subagent sessions, got {len(child_ids)}"
        )
    skill_parts = [
        part
        for part in by_name.get("skill", [])
        if tool_part_status(part) == "completed"
    ]
    if not skill_parts or "<skill_content" not in tool_part_text(skill_parts[0]):
        raise RuntimeError(f"skill tool did not load {SKILL_ID}: {skill_parts!r}")
    plugin_parts = [
        part
        for part in by_name.get(PLUGIN_TOOL, [])
        if tool_part_status(part) == "completed"
    ]
    if not plugin_parts or "plugin-pong:ok" not in tool_part_text(plugin_parts[0]):
        raise RuntimeError(f"plugin tool did not run: {plugin_parts!r}")
    mcp_parts = [
        part
        for part in by_name.get(MCP_MAPPED_TOOL, [])
        if tool_part_status(part) == "completed"
    ]
    if not mcp_parts or "mcp-pong:ok" not in tool_part_text(mcp_parts[0]):
        raise RuntimeError(f"MCP tool did not run: {mcp_parts!r}")
    notices = [
        message
        for message in messages
        if isinstance(message, dict)
        and message.get("type") == "synthetic"
        and isinstance(message.get("metadata"), dict)
        and message["metadata"].get("source") == "subagent"
    ]
    if len(notices) < args.subagents:
        raise RuntimeError(
            f"expected {args.subagents} subagent notices, got {len(notices)}"
        )
    try:
        skill_body = expect_json(port, "GET", "/api/skill")
        skill_ids = [
            item.get("id")
            for item in skill_body.get("data", [])
            if isinstance(item, dict)
        ]
        if SKILL_ID not in skill_ids:
            raise RuntimeError(
                f"skill {SKILL_ID} not listed by /api/skill: {skill_ids!r}"
            )
        plugin_body = expect_json(port, "GET", "/api/plugin")
        plugin_ids = [
            item.get("id")
            for item in plugin_body.get("data", [])
            if isinstance(item, dict)
        ]
        if PLUGIN_ID not in plugin_ids:
            raise RuntimeError(
                f"plugin {PLUGIN_ID} not listed by /api/plugin: {plugin_ids!r}"
            )
    except RuntimeError:
        raise
    return messages


def main():
    parser = argparse.ArgumentParser(
        description="Long-context benchmark workload for opencode-rust"
    )
    parser.add_argument(
        "--bin",
        default=os.environ.get(
            "OPENCODE_RUST_BIN",
            os.path.join(ROOT, "target", "release", "opencode-rust"),
        ),
        help="server binary (default: OPENCODE_RUST_BIN or target/release/opencode-rust)",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=int(os.environ.get("BENCH_LOAD_PORT", "14202")),
        help="server port (default: BENCH_LOAD_PORT or 14202)",
    )
    parser.add_argument(
        "--context-tokens",
        type=int,
        default=int(os.environ.get("BENCH_CONTEXT_TOKENS", "200000")),
        help="target context tokens (default: 200000)",
    )
    parser.add_argument(
        "--images",
        type=int,
        default=int(os.environ.get("BENCH_IMAGE_READS", "8")),
        help="image read calls (default: 8)",
    )
    parser.add_argument(
        "--subagents",
        type=int,
        default=int(os.environ.get("BENCH_SUBAGENTS", "8")),
        help="parallel subagents (default: 8)",
    )
    parser.add_argument(
        "--image-bytes",
        type=int,
        default=int(os.environ.get("BENCH_IMAGE_BYTES", "262144")),
        help="bytes per generated PNG fixture (default: 262144)",
    )
    parser.add_argument(
        "--workers",
        type=int,
        default=int(os.environ.get("BENCH_WORKERS", "0")) or None,
        help="OPENCODE_RUST_WORKERS for the Rust server (default: server default)",
    )
    parser.add_argument(
        "--official",
        action="store_true",
        help="benchmark the official OpenCode CLI (serve subcommand)",
    )
    parser.add_argument(
        "--keep-tmp", action="store_true", help="keep temp fixtures/logs for debugging"
    )
    parser.add_argument(
        "--pid-file",
        default=os.environ.get("BENCH_PID_FILE"),
        help="write the spawned server PID to this file after launch",
    )
    args = parser.parse_args()
    if (
        args.images < 1
        or args.subagents < 1
        or args.context_tokens < 1000
        or args.image_bytes < 16
        or (args.workers is not None and args.workers < 1)
    ):
        parser.error(
            "images, subagents, context-tokens and image-bytes must be positive"
        )
    if args.official and not BENCH_PASSWORD:
        parser.error("--official requires BENCH_PASSWORD")

    binary = os.path.abspath(args.bin)
    if not os.path.isfile(binary) or not os.access(binary, os.X_OK):
        log(f"binary not found or not executable: {binary}")
        return 1

    tmp = tempfile.mkdtemp(prefix="opencode-bench-workload-")
    mock = None
    proc = None
    sampler = None
    keep_tmp = args.keep_tmp or os.environ.get("BENCH_KEEP_TMP") == "1"
    try:
        proc = None
        # Mock provider must bind before config/fixture startup.
        image_files = [f"images/image_{index}.png" for index in range(args.images)]
        mock = MockProvider(args.images, args.subagents, image_files)
        mock.start()
        setup_workdir(tmp, args.images, args.image_bytes, mock.port)

        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(
                (
                    "OPENCODE_",
                    "OPENAI_",
                    "ANTHROPIC_",
                    "GOOGLE_",
                    "GEMINI_",
                    "OPENROUTER_",
                    "XAI_",
                    "AWS_",
                )
            )
        }
        for directory in ("home", "state", "config", "data", "empty-config"):
            os.makedirs(os.path.join(tmp, directory), exist_ok=True)
        # Keep the background models.dev refresh from adding network/parse noise
        # (and from touching the host cache) during the measured workload.
        env.update(
            {
                "HOME": os.path.join(tmp, "home"),
                "OPENCODE_RUST_PORT": str(args.port),
                "OPENCODE_RUST_HOST": "127.0.0.1",
                "OPENCODE_RUST_DB": os.path.join(tmp, "opencode-rust.db"),
                "OPENCODE_RUST_DIRECTORY": tmp,
                "OPENCODE_RUST_GLOBAL_CONFIG_DIR": os.path.join(tmp, "empty-global"),
                "OPENCODE_RUST_SYSTEM_CONFIG_DIR": os.path.join(tmp, "empty-system"),
                "OPENCODE_RUST_PASSWORD": BENCH_PASSWORD,
                "OPENCODE_RUST_VERSION": "",
                "OPENCODE_PASSWORD": BENCH_PASSWORD,
                "OPENCODE_CONFIG_DIR": os.path.join(tmp, "empty-config"),
                "OPENCODE_DISABLE_MODELS_FETCH": "1",
                "XDG_CACHE_HOME": os.path.join(tmp, "cache"),
                "XDG_CONFIG_HOME": os.path.join(tmp, "config"),
                "XDG_DATA_HOME": os.path.join(tmp, "data"),
                "XDG_STATE_HOME": os.path.join(tmp, "state"),
                "HTTPS_PROXY": "http://127.0.0.1:9",
                "https_proxy": "http://127.0.0.1:9",
                "HTTP_PROXY": "http://127.0.0.1:9",
                "http_proxy": "http://127.0.0.1:9",
                "NO_PROXY": "127.0.0.1,localhost",
                "no_proxy": "127.0.0.1,localhost",
            }
        )
        if args.workers:
            env["OPENCODE_RUST_WORKERS"] = str(args.workers)
        env.pop("RUST_SHIM_CHANNEL", None)
        command = (
            [binary, "serve", "--hostname", "127.0.0.1", "--port", str(args.port)]
            if args.official
            else [binary]
        )
        log_file_path = os.path.join(tmp, "server.log")
        log_handle = open(log_file_path, "wb")
        proc = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=log_handle,
            stderr=subprocess.STDOUT,
            env=env,
            cwd=tmp,
            start_new_session=True,
        )
        log_handle.close()
        if args.pid_file:
            pid_path = os.path.abspath(args.pid_file)
            os.makedirs(os.path.dirname(pid_path), exist_ok=True)
            with open(pid_path, "w", encoding="ascii") as handle:
                handle.write(str(proc.pid))
        try:
            wait_for_server(proc, args.port)
        except Exception:
            try:
                with open(
                    log_file_path, "r", encoding="utf-8", errors="replace"
                ) as handle:
                    log("server log:\n" + handle.read()[-4000:])
            except OSError:
                pass
            raise

        # Settle the dead-proxy catalog fallback before taking the baseline.
        time.sleep(0.2)
        idle_status = proc_status(proc.pid)
        idle_rss_kb = idle_status.get("VmRSS", 0)
        if idle_rss_kb <= 0:
            raise RuntimeError(f"could not read VmRSS for pid {proc.pid}")
        ticks_per_sec = os.sysconf("SC_CLK_TCK")
        cpu_start_user_ticks, cpu_start_sys_ticks = proc_cpu_ticks(proc.pid)
        sampler = MemorySampler(proc.pid)
        sampler.start()
        wall_start = time.monotonic()

        session_body = expect_json(
            args.port,
            "POST",
            "/api/session",
            {
                "model": {"id": MOCK_MODEL_ID, "providerID": MOCK_PROVIDER_CONFIG},
                "title": "Long-context workload benchmark",
            },
        )
        session_id = session_body["data"]["id"]

        usage_before = expect_json(
            args.port, "GET", f"/api/experimental/session/{session_id}/context/usage"
        )
        baseline_tokens = int(usage_before["data"]["estimatedTotal"])
        marker_tail = "\n" + SETUP_MARKER
        content_chars = max(1000, (args.context_tokens - baseline_tokens - 32) * 4)
        seed_text = build_seed_text(content_chars - len(marker_tail)) + marker_tail
        log(
            f"seeding context: {content_chars} chars (~{content_chars // 4} tokens) "
            f"on top of {baseline_tokens} prompt tokens"
        )
        expect_json(
            args.port,
            "POST",
            f"/api/session/{session_id}/prompt",
            {"text": seed_text},
            timeout=120,
        )
        last_message(
            args.port,
            session_id,
            timeout=90,
            predicate=lambda item: assistant_done(item, SETUP_DONE),
        )
        usage_after_seed = expect_json(
            args.port, "GET", f"/api/experimental/session/{session_id}/context/usage"
        )
        measured_context_tokens = int(usage_after_seed["data"]["estimatedTotal"])
        if measured_context_tokens < int(args.context_tokens * 0.9):
            raise RuntimeError(
                f"seeded context too small: {measured_context_tokens} tokens (target {args.context_tokens})"
            )

        log(
            f"workload: {args.images} image reads + {args.subagents} parallel subagents "
            f"+ skill/plugin/MCP at {measured_context_tokens} ctx tokens"
        )
        expect_json(
            args.port,
            "POST",
            f"/api/session/{session_id}/prompt",
            {
                "text": f"Run the benchmark workload. {WORKLOAD_MARKER}",
                "skills": [{"id": SKILL_ID}],
            },
            timeout=120,
        )
        wait_until(
            "all parallel subagents and parent wakes to complete",
            lambda: (
                mock.state.stats["children"] >= args.subagents
                and mock.state.stats["wake_responses"] >= args.subagents
                and mock.state.active == 0
            ),
            timeout=180,
        )
        last_message(
            args.port,
            session_id,
            timeout=60,
            predicate=lambda item: assistant_done(
                item, f"BENCH_WAKE_{args.subagents}_DONE"
            ),
        )
        time.sleep(0.05)

        cpu_end_user_ticks, cpu_end_sys_ticks = proc_cpu_ticks(proc.pid)
        wall_end = time.monotonic()
        final_status = proc_status(proc.pid)
        sampler.stop_event.set()
        sampler.join(timeout=2)
        final_rss_kb = final_status.get("VmRSS", 0)
        peak_rss_kb = max(
            final_status.get("VmHWM", 0), sampler.peak_rss_kb, final_rss_kb
        )
        wall_ms = (wall_end - wall_start) * 1000.0
        user_ms = (cpu_end_user_ticks - cpu_start_user_ticks) * 1000.0 / ticks_per_sec
        sys_ms = (cpu_end_sys_ticks - cpu_start_sys_ticks) * 1000.0 / ticks_per_sec
        cpu_ms = user_ms + sys_ms
        cpu_pct = (cpu_ms / wall_ms * 100.0) if wall_ms > 0 else 0.0

        verify_workload(args.port, session_id, mock.state, args)
        log(
            f"ok: ctx={measured_context_tokens} tokens, peak_rss={peak_rss_kb} KiB, "
            f"cpu={cpu_ms:.1f} ms ({cpu_pct:.1f}% over {wall_ms:.1f} ms), "
            f"max_parallel_subagents={mock.state.max_active_children}"
        )

        header = [
            "ctx_tokens_target",
            "ctx_tokens_measured",
            "ctx_seed_chars",
            "image_reads",
            "image_bytes_each",
            "subagents",
            "max_parallel_subagents",
            "skill_id",
            "plugin_id",
            "mcp_server",
            "idle_rss_kb",
            "peak_rss_kb",
            "final_rss_kb",
            "cpu_user_ms",
            "cpu_sys_ms",
            "cpu_ms",
            "cpu_pct",
            "wall_ms",
        ]
        row = [
            str(args.context_tokens),
            str(measured_context_tokens),
            str(len(seed_text)),
            str(args.images),
            str(args.image_bytes),
            str(args.subagents),
            str(mock.state.max_active_children),
            SKILL_ID,
            PLUGIN_ID,
            MCP_SERVER,
            str(idle_rss_kb),
            str(peak_rss_kb),
            str(final_rss_kb),
            f"{user_ms:.1f}",
            f"{sys_ms:.1f}",
            f"{cpu_ms:.1f}",
            f"{cpu_pct:.2f}",
            f"{wall_ms:.1f}",
        ]
        print("\t".join(header))
        print("\t".join(row))
        return 0
    except Exception as error:  # noqa: BLE001 - benchmark top-level failure report
        log(f"failed: {error}")
        if proc is not None and proc.poll() is None:
            try:
                with open(
                    os.path.join(tmp, "server.log"),
                    "r",
                    encoding="utf-8",
                    errors="replace",
                ) as handle:
                    tail = handle.read()[-2000:]
                if tail:
                    log("server log tail:\n" + tail)
            except OSError:
                pass
        return 1
    finally:
        if sampler is not None:
            sampler.stop_event.set()
        if mock is not None:
            try:
                # Break any provider threads waiting on benchmark gates.
                for event in mock.state.releases:
                    event.set()
                try:
                    mock.state.barrier.abort()
                except Exception:
                    pass
            except Exception:
                pass
            mock.stop()
        if proc is not None and proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    pass
        if not keep_tmp:
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            log(f"kept temp fixtures at {tmp}")


if __name__ == "__main__":
    sys.exit(main())

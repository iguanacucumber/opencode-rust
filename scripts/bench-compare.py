#!/usr/bin/env python3
"""Compare opencode-rust against the official OpenCode server.

Runs both servers with isolated empty data/config directories, no network
access, the same Basic-auth password, and the same measurement client:

  * cold startup: spawn -> first authenticated 200 from /api/info (5 ms poll),
  * idle RSS: ready + 0.2 s (before any /api/model request),
  * post-warm RSS: after the model catalog endpoint has loaded,
  * latency: n sequential new-connection requests to /api/info and /api/model,
  * binary size on disk.

All values are medians across --runs fresh server launches. Prints a Markdown
table plus a raw JSON summary.

Usage:
  scripts/bench-compare.py --official-bin /path/to/opencode [--runs 5]

Env:
  OPENCODE_RUST_BIN      default: target/release/opencode-rust
  OPENCODE_OFFICIAL_BIN  fallback for --official-bin (else `opencode` on PATH)
"""

from __future__ import annotations

import argparse
import base64
import http.client
import json
import os
import platform
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PASSWORD = "benchpass"
AUTH = "Basic " + base64.b64encode(f"opencode:{PASSWORD}".encode()).decode()


def http_get(port: int, path: str, timeout: float = 10.0) -> tuple[int, bytes]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request("GET", path, headers={"Authorization": AUTH})
        resp = conn.getresponse()
        data = resp.read()
        return resp.status, data
    finally:
        conn.close()


def wait_info(port: int, proc: subprocess.Popen, timeout_s: float = 30.0) -> float:
    start = time.perf_counter()
    last: object = None
    while time.perf_counter() - start < timeout_s:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early with status {proc.returncode}")
        try:
            status, _ = http_get(port, "/api/info", timeout=1.0)
            if status == 200:
                return (time.perf_counter() - start) * 1000.0
            last = status
        except Exception as error:  # noqa: BLE001 - keep polling until deadline
            last = error
        time.sleep(0.005)
    raise RuntimeError(f"server did not answer /api/info in {timeout_s}s: {last!r}")


def rss_kib(pid: int) -> int:
    with open(f"/proc/{pid}/status", encoding="ascii") as handle:
        for line in handle:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    raise RuntimeError(f"VmRSS missing for pid {pid}")


def measure_latency(port: int, path: str, count: int) -> dict[str, float | int]:
    samples: list[float] = []
    body_size = 0
    for _ in range(count):
        start = time.perf_counter()
        status, data = http_get(port, path)
        elapsed_ms = (time.perf_counter() - start) * 1000.0
        if status != 200:
            raise RuntimeError(f"GET {path} returned HTTP {status}")
        samples.append(elapsed_ms)
        body_size = len(data)
    ordered = sorted(samples)
    return {
        "avg_ms": statistics.mean(samples),
        "p95_ms": ordered[min(len(ordered) - 1, int(0.95 * (len(ordered) - 1)))],
        "body_bytes": body_size,
    }


def server_env(tmp: Path, port: int) -> dict[str, str]:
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
    env.update(
        {
            "HOME": str(tmp / "home"),
            "XDG_CACHE_HOME": str(tmp / "cache"),
            "XDG_CONFIG_HOME": str(tmp / "config"),
            "XDG_DATA_HOME": str(tmp / "data"),
            "XDG_STATE_HOME": str(tmp / "state"),
            "OPENCODE_RUST_PORT": str(port),
            "OPENCODE_RUST_HOST": "127.0.0.1",
            "OPENCODE_RUST_DB": str(tmp / "opencode-rust.db"),
            "OPENCODE_RUST_DIRECTORY": str(tmp),
            "OPENCODE_RUST_GLOBAL_CONFIG_DIR": str(tmp / "empty-global"),
            "OPENCODE_RUST_SYSTEM_CONFIG_DIR": str(tmp / "empty-system"),
            "OPENCODE_RUST_PASSWORD": PASSWORD,
            "OPENCODE_RUST_VERSION": "",
            "OPENCODE_PASSWORD": PASSWORD,
            "OPENCODE_CONFIG_DIR": str(tmp / "empty-config"),
            "OPENCODE_DISABLE_MODELS_FETCH": "1",
            "HTTPS_PROXY": "http://127.0.0.1:9",
            "https_proxy": "http://127.0.0.1:9",
            "HTTP_PROXY": "http://127.0.0.1:9",
            "http_proxy": "http://127.0.0.1:9",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
        }
    )
    for name in (
        "home",
        "cache",
        "config",
        "data",
        "state",
        "empty-global",
        "empty-system",
        "empty-config",
    ):
        (tmp / name).mkdir(exist_ok=True)
    return env


def run_once(kind: str, binary: Path, port: int, requests: int) -> dict[str, object]:
    base = "/tmp/opencode" if os.path.isdir("/tmp/opencode") else None
    tmp = Path(tempfile.mkdtemp(prefix=f"openbench-{kind}-", dir=base))
    env = server_env(tmp, port)
    if kind == "rust":
        command = [str(binary)]
    else:
        command = [
            str(binary),
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            str(port),
        ]
    log_path = tmp / "server.log"
    with log_path.open("wb") as log:
        proc = subprocess.Popen(
            command,
            cwd=tmp,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    try:
        startup_ms = wait_info(port, proc)
        time.sleep(0.2)
        idle_kib = rss_kib(proc.pid)
        time.sleep(1.2)
        # Warm /api/model until its response stabilizes. The official server
        # loads its default provider catalog lazily on this endpoint.
        previous_size = None
        for _ in range(10):
            status, body = http_get(port, "/api/model")
            if status != 200:
                raise RuntimeError(f"warm /api/model returned HTTP {status}")
            if previous_size == len(body):
                break
            previous_size = len(body)
            time.sleep(0.15)
        info = measure_latency(port, "/api/info", requests)
        model = measure_latency(port, "/api/model", requests)
        time.sleep(0.2)
        post_warm_kib = rss_kib(proc.pid)
        return {
            "startup_ms": startup_ms,
            "idle_kib": idle_kib,
            "post_warm_kib": post_warm_kib,
            "info_avg_ms": info["avg_ms"],
            "info_p95_ms": info["p95_ms"],
            "model_avg_ms": model["avg_ms"],
            "model_p95_ms": model["p95_ms"],
            "model_body_bytes": model["body_bytes"],
        }
    except Exception:
        try:
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
            if tail:
                print(
                    f"bench-compare: {kind} server log tail:\n{tail}", file=sys.stderr
                )
        except OSError:
            pass
        raise
    finally:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
        shutil.rmtree(tmp, ignore_errors=True)


def median_metrics(runs: list[dict[str, object]]) -> dict[str, float]:
    metrics: dict[str, float] = {}
    for key in runs[0]:
        metrics[key] = statistics.median(float(run[key]) for run in runs)
    return metrics


def format_mib(kib: float) -> str:
    return f"{kib / 1024:.1f} MiB ({kib:,.0f} KiB)"


def format_bytes(size: int) -> str:
    return f"{size / (1024 * 1024):.1f} MiB ({size:,} B)"


def binary_version(binary: Path) -> str:
    try:
        result = subprocess.run(
            [str(binary), "--version"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        output = (result.stdout or result.stderr).strip().splitlines()
        return output[0] if output else "unknown"
    except Exception:  # noqa: BLE001 - metadata only
        return "unknown"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rust-bin",
        default=os.environ.get(
            "OPENCODE_RUST_BIN",
            str(ROOT / "target" / "release" / "opencode-rust"),
        ),
        help="opencode-rust release binary",
    )
    parser.add_argument(
        "--official-bin",
        default=os.environ.get("OPENCODE_OFFICIAL_BIN")
        or shutil.which("opencode")
        or "",
        help="official OpenCode CLI binary (v2.6.7 recommended)",
    )
    parser.add_argument("--runs", type=int, default=5, help="fresh launches per server")
    parser.add_argument(
        "--requests", type=int, default=100, help="sequential latency requests"
    )
    parser.add_argument("--rust-port", type=int, default=14341)
    parser.add_argument("--official-port", type=int, default=14342)
    args = parser.parse_args()
    if args.runs < 1 or args.requests < 1:
        parser.error("--runs and --requests must be positive")
    rust_bin = Path(args.rust_bin).resolve()
    if not rust_bin.is_file() or not os.access(rust_bin, os.X_OK):
        parser.error(f"rust binary not executable: {rust_bin}")
    if not args.official_bin:
        parser.error(
            "official binary not found; install @opencode/cli@2.6.7 and pass "
            "--official-bin or set OPENCODE_OFFICIAL_BIN"
        )
    official_bin = Path(args.official_bin).resolve()
    if not official_bin.is_file() or not os.access(official_bin, os.X_OK):
        parser.error(f"official binary not executable: {official_bin}")

    rust_runs = [
        run_once("rust", rust_bin, args.rust_port, args.requests)
        for _ in range(args.runs)
    ]
    official_runs = [
        run_once("official", official_bin, args.official_port, args.requests)
        for _ in range(args.runs)
    ]
    rust = median_metrics(rust_runs)
    official = median_metrics(official_runs)
    rust_size = rust_bin.stat().st_size
    official_size = official_bin.stat().st_size
    host = (
        f"{platform.system()} {platform.machine()} "
        f"({os.cpu_count() or '?'} logical CPUs)"
    )
    printed = {
        "date_utc": datetime.now(timezone.utc).strftime("%Y-%m-%d"),
        "host": host,
        "runs": args.runs,
        "requests_per_latency_sample": args.requests,
        "rust_binary": str(rust_bin),
        "rust_size_bytes": rust_size,
        "rust_version": binary_version(rust_bin),
        "official_binary": str(official_bin),
        "official_size_bytes": official_size,
        "official_version": binary_version(official_bin),
        "rust": rust,
        "official": official,
    }
    table = [
        f"Measured {printed['date_utc']} on {host}; median of {args.runs} fresh launches, "
        f"{args.requests} sequential requests per latency sample; isolated empty data dirs, no network, Basic auth on both.",
        "",
        "| Metric | opencode-rust | official OpenCode "
        f"({printed['official_version']}) |",
        "|---|---:|---:|",
        f"| Cold startup → first `/api/info` 200 | {rust['startup_ms']:.1f} ms | {official['startup_ms']:.1f} ms |",
        f"| Idle RSS (ready + 0.2 s) | {format_mib(rust['idle_kib'])} | {format_mib(official['idle_kib'])} |",
        f"| RSS after warming `/api/model` | {format_mib(rust['post_warm_kib'])} | {format_mib(official['post_warm_kib'])} |",
        f"| `/api/info` latency (avg / p95) | {rust['info_avg_ms']:.3f} / {rust['info_p95_ms']:.3f} ms | {official['info_avg_ms']:.3f} / {official['info_p95_ms']:.3f} ms |",
        f"| `/api/model` latency (avg / p95) | {rust['model_avg_ms']:.3f} / {rust['model_p95_ms']:.3f} ms | {official['model_avg_ms']:.3f} / {official['model_p95_ms']:.3f} ms |",
        f"| Binary size | {format_bytes(rust_size)} | {format_bytes(official_size)} |",
    ]
    print("\n".join(table))
    print()
    print(json.dumps(printed, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

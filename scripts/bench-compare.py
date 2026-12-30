#!/usr/bin/env python3
"""Compare opencode-rust against the official OpenCode server.

Runs both servers with isolated empty data/config directories, no network
access, the same Basic-auth password, and the same measurement client:

  * cold startup: spawn -> first authenticated 200 from /api/info (5 ms poll),
  * idle RSS: ready + 0.2 s (before any /api/model request),
  * post-warm RSS: after the model catalog endpoint has loaded,
  * latency: n sequential new-connection requests to /api/info and /api/model,
  * long-context workload: ~200K context, 8 images, 8 concurrent subagents,
    skill + plugin + MCP (via scripts/bench-workload.py),
  * binary size on disk.

All values are medians across --runs fresh launches (--workload-runs for the
workload). Prints a Markdown table plus a raw JSON summary.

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


def run_workload(
    kind: str,
    binary: Path,
    port: int,
    context_tokens: int,
    images: int,
    subagents: int,
    image_bytes: int,
) -> dict[str, float]:
    command = [
        sys.executable,
        str(ROOT / "scripts" / "bench-workload.py"),
        "--bin",
        str(binary),
        "--port",
        str(port),
        "--context-tokens",
        str(context_tokens),
        "--images",
        str(images),
        "--subagents",
        str(subagents),
        "--image-bytes",
        str(image_bytes),
    ]
    if kind == "official":
        command.append("--official")
    env = os.environ.copy()
    env["BENCH_PASSWORD"] = PASSWORD
    result = subprocess.run(
        command,
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(
            f"{kind} workload failed (exit {result.returncode}):\n"
            f"{result.stderr[-4000:]}\n{result.stdout[-2000:]}"
        )
    lines = result.stdout.strip().splitlines()
    if len(lines) < 2:
        raise RuntimeError(f"{kind} workload produced no data row: {result.stdout!r}")
    header = lines[-2].split("\t")
    row = dict(zip(header, lines[-1].split("\t")))
    keys = (
        "ctx_tokens_measured",
        "max_parallel_subagents",
        "peak_rss_kb",
        "final_rss_kb",
        "cpu_user_ms",
        "cpu_sys_ms",
        "cpu_ms",
        "cpu_pct",
        "wall_ms",
    )
    return {key: float(row[key]) for key in keys}


def median_metrics(runs: list[dict[str, object]]) -> dict[str, float]:
    metrics: dict[str, float] = {}
    for key in runs[0]:
        metrics[key] = statistics.median(float(run[key]) for run in runs)
    return metrics


def format_mib(kib: float) -> str:
    return f"{kib / 1024:.1f} MiB"


def format_bytes(size: int) -> str:
    return f"{size / (1024 * 1024):.1f} MiB"


def format_improvement(official: float, rust: float, wording: str) -> str:
    """Improvement ratio from the displayed (1-decimal) figures."""
    official_shown = round(official, 1)
    rust_shown = round(rust, 1)
    if rust_shown <= 0:
        return "n/a"
    return f"{official_shown / rust_shown:.1f}× {wording}"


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
        help="official OpenCode CLI binary (v2.7.0 recommended)",
    )
    parser.add_argument("--runs", type=int, default=5, help="fresh launches per server")
    parser.add_argument(
        "--requests", type=int, default=100, help="sequential latency requests"
    )
    parser.add_argument(
        "--workload-runs",
        type=int,
        default=3,
        help="long-context workload runs per server",
    )
    parser.add_argument(
        "--context-tokens",
        type=int,
        default=200000,
        help="long-context workload target context tokens",
    )
    parser.add_argument(
        "--images", type=int, default=8, help="long-context workload image reads"
    )
    parser.add_argument(
        "--subagents",
        type=int,
        default=8,
        help="long-context workload concurrent subagents",
    )
    parser.add_argument(
        "--image-bytes",
        type=int,
        default=262144,
        help="bytes per generated workload PNG",
    )
    parser.add_argument("--rust-port", type=int, default=14341)
    parser.add_argument("--official-port", type=int, default=14342)
    parser.add_argument("--rust-workload-port", type=int, default=14343)
    parser.add_argument("--official-workload-port", type=int, default=14344)
    args = parser.parse_args()
    if (
        args.runs < 1
        or args.requests < 1
        or args.workload_runs < 1
        or args.context_tokens < 1
        or args.images < 1
        or args.subagents < 1
        or args.image_bytes < 1
    ):
        parser.error("all run counts and workload dimensions must be positive")
    rust_bin = Path(args.rust_bin).resolve()
    if not rust_bin.is_file() or not os.access(rust_bin, os.X_OK):
        parser.error(f"rust binary not executable: {rust_bin}")
    if not args.official_bin:
        parser.error(
            "official binary not found; install @opencode/cli@2.7.0 and pass "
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
    rust_workload_runs = [
        run_workload(
            "rust",
            rust_bin,
            args.rust_workload_port,
            args.context_tokens,
            args.images,
            args.subagents,
            args.image_bytes,
        )
        for _ in range(args.workload_runs)
    ]
    official_workload_runs = [
        run_workload(
            "official",
            official_bin,
            args.official_workload_port,
            args.context_tokens,
            args.images,
            args.subagents,
            args.image_bytes,
        )
        for _ in range(args.workload_runs)
    ]
    rust_workload = median_metrics(rust_workload_runs)
    official_workload = median_metrics(official_workload_runs)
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
        "workload_runs": args.workload_runs,
        "requests_per_latency_sample": args.requests,
        "rust_binary": str(rust_bin),
        "rust_size_bytes": rust_size,
        "rust_version": binary_version(rust_bin),
        "official_binary": str(official_bin),
        "official_size_bytes": official_size,
        "official_version": binary_version(official_bin),
        "rust": rust,
        "official": official,
        "workload": {
            "context_tokens_target": args.context_tokens,
            "image_reads": args.images,
            "image_bytes_each": args.image_bytes,
            "subagents": args.subagents,
            "rust": rust_workload,
            "official": official_workload,
        },
    }

    def format_workload_rss(metrics: dict[str, float], key: str) -> str:
        return f"{metrics[key] / 1024:.1f} MiB"

    workload_label = (
        f"{args.context_tokens // 1000}K ctx, {args.images} × "
        f"{args.image_bytes // 1024} KB images, {args.subagents} parallel subagents"
    )
    table = [
        f"Measured {printed['date_utc']} on {host}; median of {args.runs} fresh launches; "
        f"isolated empty data dirs, no network, Basic auth on both.",
        "",
        f"| Metric | opencode-rust | official TypeScript server "
        f"({printed['official_version']}, Bun) | Improvement |",
        "|---|---:|---:|---:|",
        f"| Cold startup → first `/api/info` 200 | {rust['startup_ms']:.1f} ms | {official['startup_ms']:.1f} ms | {format_improvement(official['startup_ms'], rust['startup_ms'], 'faster')} |",
        f"| Idle RSS (ready + 0.2 s) | {format_mib(rust['idle_kib'])} | {format_mib(official['idle_kib'])} | {format_improvement(official['idle_kib'] / 1024, rust['idle_kib'] / 1024, 'less')} |",
        f"| RSS after warming `/api/model` | {format_mib(rust['post_warm_kib'])} | {format_mib(official['post_warm_kib'])} | {format_improvement(official['post_warm_kib'] / 1024, rust['post_warm_kib'] / 1024, 'less')} |",
        f"| Binary size | {format_bytes(rust_size)} | {format_bytes(official_size)} | {format_improvement(official_size / (1024 * 1024), rust_size / (1024 * 1024), 'smaller')} |",
        f"| Long-context workload wall ({workload_label}; median of {args.workload_runs}) | {rust_workload['wall_ms']:.1f} ms | {official_workload['wall_ms']:.1f} ms | {format_improvement(official_workload['wall_ms'], rust_workload['wall_ms'], 'faster')} |",
        f"| Long-context workload peak RSS | {format_workload_rss(rust_workload, 'peak_rss_kb')} | {format_workload_rss(official_workload, 'peak_rss_kb')} | {format_improvement(official_workload['peak_rss_kb'] / 1024, rust_workload['peak_rss_kb'] / 1024, 'less')} |",
        f"| Long-context workload final RSS | {format_workload_rss(rust_workload, 'final_rss_kb')} | {format_workload_rss(official_workload, 'final_rss_kb')} | {format_improvement(official_workload['final_rss_kb'] / 1024, rust_workload['final_rss_kb'] / 1024, 'less')} |",
        f"| Long-context workload CPU (user) | {rust_workload['cpu_user_ms']:.1f} ms | {official_workload['cpu_user_ms']:.1f} ms | {format_improvement(official_workload['cpu_user_ms'], rust_workload['cpu_user_ms'], 'less')} |",
    ]
    table.extend(
        [
            "",
            f"Long-context workload also loads a project skill, local plugin, and local MCP server; measured context "
            f"{rust_workload['ctx_tokens_measured']:,.0f} (Rust) vs {official_workload['ctx_tokens_measured']:,.0f} (official) tokens, "
            f"with {rust_workload['max_parallel_subagents']:.0f}/{args.subagents} concurrent subagents on both.",
        ]
    )
    print("\n".join(table))
    print()
    print(json.dumps(printed, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Generate route-coverage report: OpenAPI spec vs. axum `.route(...)` registrations.

Usage:
    python3 scripts/route-coverage.py [--output PATH] [--check]

Defaults (relative to repo root, i.e. parent of this script's directory):
    spec:   docs/spec/openapi.json
    sources: src/main.rs, src/routes_misc.rs
    output: docs/route-coverage.md

Normalization: a path is reduced to a tuple of segments. Literal segments
keep their text; every parameter segment (`{sessionID}`, `{id}`, `{*path}`,
spec-side `*`, ...) collapses to the same wildcard token. Two paths match
iff segment counts are equal and all literal segments are equal — parameter
names (and single- vs. catch-all parameters) are ignored, per task spec.
An operation is REGISTERED iff a scanned registration has the same
normalized path and the same HTTP method.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter, defaultdict
from pathlib import Path

HTTP_METHODS = ("get", "post", "put", "delete", "patch", "head", "options", "trace")
METHOD_ORDER = {m.upper(): i for i, m in enumerate(HTTP_METHODS)}
METHOD_RE = re.compile(r"\b(get|post|put|delete|patch|head|options|trace)\s*\(")
METHOD_FILTER_RE = re.compile(
    r"MethodFilter::(GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS|TRACE)"
)
STRING_RE = re.compile(r'"((?:\\.|[^"\\])*)"')
WILDCARD = "*"
NONE_TAG = "(none)"


def normalize(path: str) -> tuple[str, ...]:
    """Collapse parameter segments to WILDCARD; keep literals verbatim."""
    out: list[str] = []
    for seg in path.split("/"):
        if seg == "":
            continue
        if seg == WILDCARD or (seg.startswith("{") and seg.endswith("}")):
            out.append(WILDCARD)
        else:
            out.append(seg)
    return tuple(out)


def find_call_end(text: str, open_idx: int) -> int:
    """Index of the ')' matching text[open_idx] == '(', string/comment aware."""
    depth = 0
    i = open_idx
    n = len(text)
    while i < n:
        c = text[i]
        if c == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == '"':
                    break
                i += 1
        elif c == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i)
            i = n if nl == -1 else nl
            continue
        elif c == "/" and i + 1 < n and text[i + 1] == "*":
            end = text.find("*/", i + 2)
            i = n if end == -1 else end + 2
            continue
        elif c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return n - 1


def extract_routes(text: str, label: str) -> list[dict]:
    """All `.route("...", <methods>)` registrations in `text`."""
    routes: list[dict] = []
    for m in re.finditer(r"\.route\s*\(", text):
        open_idx = m.end() - 1
        close_idx = find_call_end(text, open_idx)
        body = text[open_idx + 1 : close_idx]
        sm = STRING_RE.search(body)
        if not sm:
            continue
        path = sm.group(1)
        rest = body[sm.end() :]
        methods: list[str] = []
        for mm in METHOD_RE.finditer(rest):
            meth = mm.group(1).upper()
            if meth not in methods:
                methods.append(meth)
        if not methods:  # fallback: .on(MethodFilter::GET | ...)
            for mm in METHOD_FILTER_RE.finditer(rest):
                if mm.group(1) not in methods:
                    methods.append(mm.group(1))
        line = text.count("\n", 0, m.start()) + 1
        routes.append(
            {
                "path": path,
                "normalized": normalize(path),
                "methods": methods,
                "source": f"{label}:{line}",
            }
        )
    return routes


def esc(cell: str) -> str:
    return cell.replace("|", "\\|").replace("\n", " ")


def pct(part: int, total: int) -> str:
    return f"{(100.0 * part / total):.1f}%" if total else "—"


def main(argv: list[str] | None = None) -> int:
    root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--spec", type=Path, default=root / "docs/spec/openapi.json")
    parser.add_argument(
        "--src",
        type=Path,
        action="append",
        dest="srcs",
        help="source file to scan (repeatable; default: src/main.rs src/routes_misc.rs)",
    )
    parser.add_argument("--output", type=Path, default=root / "docs/route-coverage.md")
    parser.add_argument(
        "--check",
        action="store_true",
        help="exit 1 if any spec operation is MISSING",
    )
    args = parser.parse_args(argv)

    spec_path: Path = args.spec
    src_paths: list[Path] = args.srcs or [
        root / "src/main.rs",
        root / "src/routes_misc.rs",
    ]
    out_path: Path = args.output

    for p in [spec_path, *src_paths]:
        if not p.is_file():
            print(f"error: not found: {p}", file=sys.stderr)
            return 2

    def rel(p: Path) -> str:
        try:
            return str(p.resolve().relative_to(root))
        except ValueError:
            return str(p)

    # --- spec operations -------------------------------------------------
    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    paths_obj: dict = spec.get("paths", {})
    ops: list[dict] = []
    for path, methods_obj in paths_obj.items():
        if not isinstance(methods_obj, dict):
            continue
        for method, op in methods_obj.items():
            if method.lower() not in HTTP_METHODS or not isinstance(op, dict):
                continue
            tags = op.get("tags") or [NONE_TAG]
            ops.append(
                {
                    "tag": str(tags[0]),
                    "method": method.upper(),
                    "path": path,
                    "normalized": normalize(path),
                    "operation_id": str(op.get("operationId", "")),
                }
            )
    ops.sort(
        key=lambda o: (
            o["tag"],
            o["path"],
            METHOD_ORDER.get(o["method"], 99),
            o["method"],
        )
    )

    # --- registrations ---------------------------------------------------
    registrations: list[dict] = []
    for src in src_paths:
        registrations.extend(extract_routes(src.read_text(encoding="utf-8"), rel(src)))
    binding_count = sum(len(r["methods"]) for r in registrations)

    index: dict[tuple[tuple[str, ...], str], list[dict]] = defaultdict(list)
    for r in registrations:
        for meth in r["methods"]:
            index[(r["normalized"], meth)].append(r)

    for op in ops:
        hits = index.get((op["normalized"], op["method"]), [])
        op["status"] = "REGISTERED" if hits else "MISSING"
        op["matched"] = hits[0] if hits else None

    total = len(ops)
    registered = sum(1 for o in ops if o["status"] == "REGISTERED")
    missing_ops = [o for o in ops if o["status"] == "MISSING"]

    by_tag: dict[str, list[dict]] = defaultdict(list)
    for op in ops:
        by_tag[op["tag"]].append(op)
    tags_sorted = sorted(by_tag)

    spec_keys = {(o["normalized"], o["method"]) for o in ops}
    extras: list[tuple[str, str, str]] = []  # (method, axum path, source)
    seen_extra: set[tuple[tuple[str, ...], str]] = set()
    for r in registrations:
        for meth in r["methods"]:
            key = (r["normalized"], meth)
            if key not in spec_keys and key not in seen_extra:
                seen_extra.add(key)
                extras.append((meth, r["path"], r["source"]))
    extras.sort(key=lambda e: (e[1], METHOD_ORDER.get(e[0], 99), e[0]))

    # --- markdown --------------------------------------------------------
    spec_rel, out_rel = rel(spec_path), rel(out_path)
    src_rel = [rel(s) for s in src_paths]
    lines: list[str] = []
    lines.append("# Route coverage")
    lines.append("")
    lines.append(
        "<!-- GENERATED by `scripts/route-coverage.py` — do not edit manually. "
        "Re-run: `python3 scripts/route-coverage.py` -->"
    )
    lines.append("")
    lines.append("## Summary")
    lines.append("")
    lines.append(
        f"- Spec: `{spec_rel}` — **{total} operations** across {len(paths_obj)} paths"
    )
    lines.append(
        f"- Scanned sources: {', '.join(f'`{s}`' for s in src_rel)} — "
        f"{len(registrations)} `.route(...)` registrations, {binding_count} method bindings"
    )
    lines.append(f"- Registered: **{registered}** ({pct(registered, total)})")
    lines.append(f"- Missing: **{len(missing_ops)}** ({pct(len(missing_ops), total)})")
    lines.append(
        "- Matching: normalized path (segment count + literal segments; "
        "parameter names ignored, e.g. `{id}` ≡ `{sessionID}` ≡ `{*path}` ≡ `*`) + HTTP method"
    )
    lines.append("")
    lines.append("## Coverage by tag")
    lines.append("")
    lines.append("| Tag | Total | Registered | Missing | Coverage |")
    lines.append("|---|---|---|---|---|")
    for tag in tags_sorted:
        tag_ops = by_tag[tag]
        reg = sum(1 for o in tag_ops if o["status"] == "REGISTERED")
        lines.append(
            f"| `{esc(tag)}` | {len(tag_ops)} | {reg} | {len(tag_ops) - reg} | {pct(reg, len(tag_ops))} |"
        )
    lines.append(
        f"| **Total** | **{total}** | **{registered}** | **{len(missing_ops)}** | **{pct(registered, total)}** |"
    )
    lines.append("")
    lines.append(f"## Missing ops ({len(missing_ops)})")
    lines.append("")
    if missing_ops:
        lines.append("| Tag | Method | Path | OperationId |")
        lines.append("|---|---|---|---|")
        for o in missing_ops:
            lines.append(
                f"| `{esc(o['tag'])}` | {o['method']} | `{esc(o['path'])}` | `{esc(o['operation_id'])}` |"
            )
    else:
        lines.append("None — every spec operation is registered.")
    lines.append("")
    lines.append("## Operations by tag")
    for tag in tags_sorted:
        tag_ops = by_tag[tag]
        reg = sum(1 for o in tag_ops if o["status"] == "REGISTERED")
        lines.append("")
        lines.append(f"### `{tag}` ({reg}/{len(tag_ops)} registered)")
        lines.append("")
        lines.append("| Method | Path | OperationId | Status | Matched registration |")
        lines.append("|---|---|---|---|---|")
        for o in tag_ops:
            matched = (
                f"`{esc(o['matched']['path'])}` ({o['matched']['source']})"
                if o["matched"]
                else "—"
            )
            lines.append(
                f"| {o['method']} | `{esc(o['path'])}` | `{esc(o['operation_id'])}` "
                f"| {o['status']} | {matched} |"
            )
    lines.append("")
    lines.append(f"## Registered routes not in spec ({len(extras)})")
    lines.append("")
    if extras:
        lines.append("| Method | Axum pattern | Source |")
        lines.append("|---|---|---|")
        for meth, path, source in extras:
            lines.append(f"| {meth} | `{esc(path)}` | {source} |")
    else:
        lines.append("None.")
    lines.append("")
    content = "\n".join(lines)

    if str(out_path) == "-":
        print(content, end="" if content.endswith("\n") else "\n")
    else:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(content, encoding="utf-8")

    stream = sys.stderr if str(out_path) == "-" else sys.stdout
    print(
        f"{rel(spec_path)}: {total} ops | registered {registered} ({pct(registered, total)}) "
        f"| missing {len(missing_ops)} | {len(registrations)} route registrations "
        f"({binding_count} bindings) in {len(src_paths)} file(s) -> {out_rel}",
        file=stream,
    )
    counts = Counter(o["tag"] for o in missing_ops)
    if counts:
        print(
            "missing by tag: " + ", ".join(f"{t}={counts[t]}" for t in sorted(counts)),
            file=stream,
        )
    return 1 if (args.check and missing_ops) else 0


if __name__ == "__main__":
    raise SystemExit(main())

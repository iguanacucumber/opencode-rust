# R19-M6 — built-in tools audit (upstream v2.5.1)

Round 19, subagent M6. **Owns only `src/tools.rs` (fixes/tests) and this file.**
Upstream sources are read-only: `/tmp/opencode/upstream` at `d98c6c18`
(`release: v2.5.1`), `packages/core/src/tool/{plugin,read-filesystem,...}.ts`.
Our implementation is `src/tools.rs` (`tool_defs` + `execute`).

Scope: the 9 advertised built-ins `read`, `write`, `edit`, `bash`
(upstream name `shell`), `grep`, `glob`, `list`, `webfetch`, `websearch`.

## 1. Result

| Tool | Gap found | Fix | Status |
|---|---|---|---|
| `read` | Model text was bare lines; upstream prefixes every line `N: ` and a `Read file …, lines A-B` header (`plugin/read.ts:411-437`). Directory reads had no `Read directory …, entries A-B` header. | Added both headers, `0 lines` / `0 entries`, and the `(offset N is past the end; the file has M lines)` suffix. | Fixed |
| `read` | Page cap was 100 KB (`cap_bytes`); upstream `MAX_READ_BYTES = 50 * 1024` and stops on a line boundary, not mid-line (`read-filesystem.ts:12-18,213-275`). | Page selection now trims whole lines to 50 KB, and the continuation offset points at the first unread line. | Fixed |
| `read` | A line larger than a page was silently `(truncated)` mid-line. Upstream shows an `EXCERPT_CHARS = 2,000` excerpt with `line N is X KB` and a `line N` header (`read.ts:414-425`). | Added the oversized-line branch and 2,000-char excerpt. | Fixed |
| `read` | Directory/empty/past-end headers and tail limit were absent; tail was hard-coded 100 but not named. | Added `TAIL_LINES = 100`; empty/past-end cases now match upstream model text. | Fixed |
| `read` | Offset/limit semantics themselves were mostly right (0 = 1, negatives from end, past-end tail, 2,000-line cap, zero limit rejected). | Kept; added table-driven tests mirroring upstream `tool-read-filesystem.test.ts:124-225`. | Verified |
| `bash` | Tool commands inherited no OpenCode environment. Upstream exports `AGENT=1`, `OPENCODE=1`, `AI_AGENT ||= opencode` (`plugin/shell.ts:568-571`). | `run_bash` sets `AGENT`/`OPENCODE`; sets `AI_AGENT=opencode` only when the parent has none. | Fixed |
| `bash` | `timeout: 0` waited forever. Upstream direct foreground `0` falls back to the 120 s default (`plugin/shell.ts:497-499`). | `execute` maps `0` to `DEFAULT_BASH_TIMEOUT_MS`. Existing `workdir`/`cwd` validation already matched upstream. | Fixed |
| `grep` | No `include` filter (upstream has `include`, `literal`, `caseSensitive`, `limit`; `plugin/grep.ts:19-40`). | Added all four to the schema and `rg` invocation (`--glob`, `--fixed-strings`, `--ignore-case`, `--max-count`); fallback filters/restricts too. | Fixed |
| `grep` | No-match returned an empty string; truncated result had no notice; missing path leaked `rg` stderr. | Returns `No matches found`, appends upstream's truncation notice, and reports `Search path does not exist: …` for a missing root. | Fixed |
| `glob` | No `hidden`/`limit` inputs; default result cap was 200 instead of upstream `DEFAULT_SEARCH_LIMIT = 100`; hidden files were always walked. | Added `hidden`/`limit`, changed default to 100, skips dot entries unless `hidden`, keeps deterministic sorted absolute paths. | Fixed |
| `glob` | Empty result was `""`; truncation was silent; missing/non-directory roots were empty results. | `No files found`, upstream truncation notice, and `Search path does not exist:` / `Search path is not a directory:` errors. | Fixed |
| `webfetch` | Timeout was interpreted as milliseconds with no upper bound; upstream is **seconds**, default 30, max 120, and 0 is invalid (`plugin/webfetch.ts:15-16,22-32`). | Timeout is now seconds, validated `1..=120`; `curl --max-time` gets seconds. | Fixed |
| `webfetch` | Output was capped at the generic 100 KB with `(truncated)`; upstream caps the response at `MAX_RESPONSE_BYTES = 5 MiB` (`html-markdown.ts:50`) and reports `Response too large (exceeds N byte limit)`. | Added `MAX_WEBFETCH_BYTES = 5 MiB`, `curl --max-filesize`, pre/post size checks, and the upstream error string. | Fixed |
| `webfetch` | Binary media errors used our internal `UnsupportedContentType: …`. Upstream says `Unsupported fetched image content type: …` for images and `Unsupported fetched file content type: …` otherwise (`plugin/webfetch.ts:169-173`). | Added `webfetch_content_type_error` with those exact strings; `text/html` still converts, SVG stays textual. | Fixed |
| `webfetch` | Curl sent its own UA and no `Accept`/language headers; timeout/oversize exits were generic. | Sends upstream OpenCode UA + per-format `Accept` + `Accept-Language`; maps curl 28 to `Request timed out` and 63 to the size error. | Fixed |
| `edit` | No behavior gap found: identical old/new is checked before empty, uniqueness counts before `replaceAll`, error strings and miss hints match, CRLF/trailing-whitespace/typography tiers and BOM/non-UTF-8 handling are present (`plugin/edit.ts:304-386`). | None; existing tests cover ambiguous/replace-all/miss hints. | Verified |
| `write` | No behavior gap found: parents are created, `Created` vs `Wrote` is by prior existence, BOM preserved exactly once, generic `Unable to write` errors (`plugin/write.ts:48-62`). | None. | Verified |
| `list` | No upstream tool. | None; documented as a local extension. | Deferred |
| `websearch` | Upstream uses the selected Web Search provider and renders `## [title](url)` blocks; ours is a DuckDuckGo HTML scraper with `N. title / url / snippet` and a non-upstream `count` input (`plugin/websearch.ts:14-173`). | None; provider integration is structural. | Deferred |

## 2. Probes / evidence

Tools ran in the real crate after the shared worktree's unrelated provider
edits compiled:

```sh
flock /tmp/opencode/cargo-bench.lock cargo test --bin opencode-rust tools::
# 46 passed; 0 failed, 703 filtered out
flock /tmp/opencode/cargo-bench.lock cargo test --bin opencode-rust
# 749 passed; 0 failed
```

An earlier isolated crate (`/tmp/opencode/r19-tools-min`, `src/tools.rs`
included verbatim with the same `ToolDef` shape) was used while the shared
worktree was temporarily red from another agent's provider work; it reported
the same 46/46.

The new `read_serialization_matches_upstream_cases` test mirrors upstream
`tool-read-filesystem.test.ts` serialization cases:

- `GIF8 is text` → `Read file gif.txt, lines 1-1\n1: GIF8 is text`
- `alpha\n\nomega\n` limit 2 → `lines 1-2`, blank line 2, continuation 3
- `alpha\n\n` limit 2 → `lines 1-2`, blank last line, no continuation
- empty file → `Read file empty.txt, 0 lines`
- `"\n"` limit 1 → `lines 1-1\n1: `
- `one…five` offset `-3` → `lines 3-5`

Additional probes: 50 KB boundary stops after 506×101-byte lines with
`Continue reading with offset: 507`; a 60 KB single line becomes a 2,000-char
excerpt; directory reads include headers and tail `limit`; grep `include`
narrows `*.rs`; glob `hidden`/`limit`/sorting; webfetch image/PDF errors match
`tool-webfetch.test.ts:668-677`.

## 3. Deferred gaps (honest)

| Tool | Deferred gap | Why |
|---|---|---|
| `read` | Image/PDF attachment results (`media` output), media ingest limit. | Needs message-content attachment plumbing outside `tools.rs`; text/binary paths only today. |
| `read` | `alternatePath`/reroot recovery and “Did you mean” suggestions. | Requires FileAccess/environment graph; not worth a local heuristic in the executor. |
| `read` | Exact locale ordering for directory names (`localeCompare`) and full CRLF preservation in whole-file content. | Deterministic byte sort is intentional; paged output strips `\r` like upstream. |
| `bash` | Upstream `shell` result model: `(no output, exit code 0)` / `Exit code: N` notices instead of always appending `(exit N)`, timeout moves foreground command to background, `background` flag, `fullOutputPath`, `shellID`, `OPENCODE_SESSION_ID`. | Our executor has no job/shell manager or session id argument; killing on timeout is the existing shim contract. |
| `grep` | Upstream grouped rendering (`Found N matches`, `path:`, `  Line N: text`), long-line sub-match window, invalid-regex wording, braces in fallback include. | `rg` output is already line-oriented; grouping is a larger output-format change. |
| `glob` | Invalid glob error text, ripgrep ignore/gitignore semantics, locale-ordered names. | Our walker is a std-only fallback and treats patterns literally. |
| `webfetch` | Full HTML→Markdown converter (headings/links/code/tables), Cloudflare challenge retry, redirect-by-redirect permission checks, credential-in-URL rejection. | Current implementation is a documented crude strip/entity decoder; permission graph is outside the executor. |
| `websearch` | Provider selection, structured results, formatting. | Structural: DuckDuckGo HTML scrape only. |
| `list` | — | Local extension; no upstream counterpart. |

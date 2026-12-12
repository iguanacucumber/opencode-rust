use crate::types::ToolDef;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

const MAX_OUTPUT_BYTES: usize = 100_000;
const MAX_GREP_LINES: usize = 200;
const MAX_GLOB_RESULTS: usize = 200;
/// Upstream shell tool timeout is milliseconds (default 2 minutes);
/// `0` means no deadline.
const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_WEBFETCH_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_READ_LIMIT: usize = 2_000;

pub fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}},"required":["filePath"]}),
        },
        ToolDef {
            name: "write".into(),
            description: "Write a file (create/overwrite)".into(),
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"content":{"type":"string"}},"required":["filePath","content"]}),
        },
        ToolDef {
            name: "edit".into(),
            description: "Replace exact text in a file".into(),
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"oldString":{"type":"string"},"newString":{"type":"string"},"replaceAll":{"type":"boolean"}},"required":["filePath","oldString","newString"]}),
        },
        ToolDef {
            name: "bash".into(),
            description: "Run a shell command".into(),
            parameters: serde_json::json!({"type":"object","properties":{"command":{"type":"string"},"workdir":{"type":"string"},"cwd":{"type":"string"},"timeout":{"type":"integer"}},"required":["command"]}),
        },
        ToolDef {
            name: "grep".into(),
            description: "Search file contents by regex".into(),
            parameters: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]}),
        },
        ToolDef {
            name: "glob".into(),
            description: "Find files by glob pattern".into(),
            parameters: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]}),
        },
        ToolDef {
            name: "list".into(),
            description: "List directory contents".into(),
            parameters: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
        },
        ToolDef {
            name: "webfetch".into(),
            description: "Fetch content from a URL and extract readable text. Use this tool to retrieve web pages; format can be markdown (default), text, or raw html.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"url":{"type":"string"},"format":{"type":"string","enum":["markdown","text","html"],"default":"markdown"},"timeout":{"type":"integer"}},"required":["url"]}),
        },
    ]
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    let joined = if pb.is_absolute() { pb } else { cwd.join(pb) };
    // normalize away `.` components so emitted paths stay clean (cwd/./a.rs -> cwd/a.rs)
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

fn non_empty_str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    str_arg(args, key).filter(|s| !s.is_empty())
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    let v = args.get(key)?;
    if let Some(u) = v.as_u64() {
        Some(u)
    } else if let Some(i) = v.as_i64() {
        u64::try_from(i).ok()
    } else {
        None
    }
}

fn usize_arg(args: &Value, key: &str) -> Option<usize> {
    usize::try_from(u64_arg(args, key)?).ok()
}

fn bool_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Resolve `workdir` against `cwd` and verify it is an existing directory,
/// using the upstream shell-tool error strings verbatim:
/// `Working directory does not exist: {path}` /
/// `Working directory is not a directory: {path}`, where `{path}` is the
/// resolved path (relative input is joined onto `cwd`).
/// An empty `workdir` validates `cwd` itself.
///
/// Machine-prefixed paths (`nope:/tmp`) are NOT special-cased here: they
/// resolve as relative paths under `cwd` and report does-not-exist. HTTP
/// shell handlers (`POST /api/shell`, `POST /api/session/{id}/shell`) must
/// detect a machine prefix before calling this and answer
/// `503 ServiceUnavailableError{service:"shell"}` instead (upstream
/// `shell-machine-cwd.test.ts`).
pub fn validate_workdir(cwd: &Path, workdir: &str) -> Result<PathBuf, String> {
    let effective = resolve(cwd, workdir);
    if !effective.exists() {
        return Err(format!("Working directory does not exist: {}", effective.display()));
    }
    if !effective.is_dir() {
        return Err(format!("Working directory is not a directory: {}", effective.display()));
    }
    Ok(effective)
}

/// Extract the `command` string from shell/tool args. `Some` only for a
/// non-empty string (the same requirement the `bash` tool applies), so
/// session-shell and global-shell handlers can reuse it for their
/// `{command, ...}` payloads before validating the working directory with
/// [`validate_workdir`] / [`shell_workdir_string`].
pub fn shell_command_string(args: &Value) -> Option<String> {
    non_empty_str_arg(args, "command").map(|s| s.to_owned())
}

/// Extract the requested working directory from shell/tool args: the
/// canonical `workdir` wins, `cwd` is honored as an alias when `workdir`
/// is absent or empty (upstream tool-input-repair semantics).
pub fn shell_workdir_string(args: &Value) -> Option<String> {
    non_empty_str_arg(args, "workdir")
        .or_else(|| non_empty_str_arg(args, "cwd"))
        .map(|s| s.to_owned())
}

/// Truncate at `max` bytes on a char boundary (plain `str::truncate` panics mid-char).
fn cap_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n(truncated)", &s[..end])
}

fn cap_lines(text: &str, max: usize) -> String {
    text.lines().take(max).collect::<Vec<_>>().join("\n")
}

/// Directories never descended into by `walk`.
fn is_excluded_dir(name: &str) -> bool {
    matches!(name, "target" | ".git" | "node_modules")
}

/// Sorted recursive walk, skipping excluded dirs. Callback returns false to stop.
/// Returns false if the walk was stopped early.
fn walk(dir: &Path, f: &mut impl FnMut(&Path) -> bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    entries.sort_by(|a, b| a.path().cmp(&b.path()));
    for entry in entries {
        let p = entry.path();
        if p.is_dir() {
            let excluded = p.file_name().and_then(|n| n.to_str()).map(is_excluded_dir).unwrap_or(false);
            if excluded {
                continue;
            }
            if !walk(&p, f) {
                return false;
            }
        } else if !f(&p) {
            return false;
        }
    }
    true
}

fn spawn_reader<R>(reader: Option<R>, buf: Arc<Mutex<Vec<u8>>>) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let Some(mut reader) = reader else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut b) = buf.lock() {
                        b.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
    })
}

fn snapshot(buf: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buf.lock().map(|b| b.clone()).unwrap_or_default()
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Combined stdout+stderr: stderr appended after stdout, with a newline
/// inserted when stdout is non-empty and unterminated.
fn combine_stdout_stderr(stdout: &[u8], stderr: &[u8]) -> String {
    let mut out = lossy(stdout);
    let err = lossy(stderr);
    if !err.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&err);
    }
    out
}

fn format_bash_output(stdout: &[u8], stderr: &[u8], code: i32) -> String {
    let out = cap_bytes(&combine_stdout_stderr(stdout, stderr), MAX_OUTPUT_BYTES);
    format!("{out}\n(exit {code})")
}

fn run_bash(cmd: &str, cwd: &Path, timeout_ms: u64) -> String {
    if cmd.trim().is_empty() {
        return "Error: command is required".to_string();
    }
    let mut child = match Command::new("bash")
        .arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return format!("Error: {e}"),
    };
    let stdout_reader = child.stdout.take();
    let stderr_reader = child.stderr.take();
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_thread = spawn_reader(stdout_reader, Arc::clone(&stdout_buf));
    let stderr_thread = spawn_reader(stderr_reader, Arc::clone(&stderr_buf));

    let child = Arc::new(Mutex::new(child));
    let (tx, rx) = mpsc::channel::<Result<i32, std::io::Error>>();
    let waiter_child = Arc::clone(&child);
    thread::spawn(move || {
        let result = loop {
            let status = match waiter_child.lock() {
                Ok(mut guard) => guard.try_wait(),
                Err(_) => Err(std::io::Error::new(std::io::ErrorKind::Other, "child lock poisoned")),
            };
            match status {
                Ok(Some(status)) => break Ok(status.code().unwrap_or(-1)),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) => break Err(e),
            }
        };
        let _ = tx.send(result);
    });

    // `timeout_ms == 0` means wait until the command exits (upstream semantics).
    let outcome = if timeout_ms == 0 {
        match rx.recv() {
            Ok(v) => Ok(v),
            Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
        }
    } else {
        rx.recv_timeout(Duration::from_millis(timeout_ms))
    };
    match outcome {
        Ok(Ok(code)) => {
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            format_bash_output(&snapshot(&stdout_buf), &snapshot(&stderr_buf), code)
        }
        Ok(Err(e)) => format!("Error: {e}"),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(mut guard) = child.lock() {
                let _ = guard.kill();
                let _ = guard.wait();
            }
            // Do not join the reader threads: grandchildren may keep the
            // pipes open, and joining could block past the killed child.
            let mut out = lossy(&snapshot(&stdout_buf));
            let err = lossy(&snapshot(&stderr_buf));
            if !err.is_empty() {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&err);
            }
            let out = cap_bytes(&out, MAX_OUTPUT_BYTES);
            if out.is_empty() {
                format!("(timeout after {timeout_ms}ms, killed)\n(exit -1)")
            } else if out.ends_with('\n') {
                format!("{out}(timeout after {timeout_ms}ms, killed)\n(exit -1)")
            } else {
                format!("{out}\n(timeout after {timeout_ms}ms, killed)\n(exit -1)")
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => "Error: bash waiter disconnected".to_string(),
    }
}

/// Run `command` via `bash -c` in `cwd`, capturing combined stdout+stderr
/// (same stderr-after-stdout merge as the `bash` tool), capped at
/// [`MAX_OUTPUT_BYTES`] on a char boundary. Returns `(output, exit_code)`;
/// a signal-killed command reports `-1`, matching [`run_bash`].
///
/// There is no timeout (callers decide); the process is waited on directly.
///
/// `Err(message)` is spawn/wait failure only (e.g. `bash` missing or `cwd`
/// nonexistent) — never a non-zero exit, which is a successful `Ok` carrying
/// its code. Session-shell handlers map `Err` to upstream's declared
/// `503 ServiceUnavailableError{service:"shell"}` (`session-shell.test.ts`).
pub fn run_shell_capture(command: &str, cwd: &Path) -> Result<(String, i32), String> {
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_thread = spawn_reader(child.stdout.take(), Arc::clone(&stdout_buf));
    let stderr_thread = spawn_reader(child.stderr.take(), Arc::clone(&stderr_buf));
    let status = child.wait().map_err(|e| e.to_string())?;
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
    let output = cap_bytes(
        &combine_stdout_stderr(&snapshot(&stdout_buf), &snapshot(&stderr_buf)),
        MAX_OUTPUT_BYTES,
    );
    Ok((output, status.code().unwrap_or(-1)))
}

/// Synthetic (model-injected) text for a user session-shell command, in the
/// upstream `ShellResult.userNotification` shape
/// (`packages/core/src/shell/result.ts`, stored via `Session.shell` in
/// `packages/core/src/session/session.ts`):
/// `The following shell command was executed by the user:` followed by a
/// `<background-result kind="shell" state="completed" command="...">` block
/// whose body is the output, or `(no output)` / `(no output, exit code 0)`
/// when empty, plus a `\n\nExit code: {code}` notice for any non-zero code.
/// Upstream also carries `id="<shellID>"`, omitted here: this formatter has
/// no shell id. `command` is interpolated raw, as upstream does.
pub fn session_shell_virtual_text(command: &str, output: &str, code: i32) -> String {
    let body_output = if output.is_empty() {
        if code == 0 { "(no output, exit code 0)" } else { "(no output)" }
    } else {
        output
    };
    let body = if code == 0 {
        body_output.to_string()
    } else {
        format!("{body_output}\n\nExit code: {code}")
    };
    format!(
        "The following shell command was executed by the user:\n\
         <background-result kind=\"shell\" state=\"completed\" command=\"{command}\">\n\
         {body}\n</background-result>"
    )
}

/// Wildcard match supporting `*` (any run) and `?` (single char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn path_suffixes(rel: &str) -> Vec<&str> {
    let mut suffixes = Vec::new();
    let mut rest = rel;
    while let Some((_, tail)) = rest.split_once('/') {
        suffixes.push(tail);
        rest = tail;
    }
    suffixes
}

fn glob_matches(pattern: &str, path: &Path, root: &Path) -> bool {
    let pat = pattern.trim_start_matches("./");
    let rel = path.strip_prefix(root).unwrap_or(path);
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if let Some(rest) = pat.strip_prefix("**/") {
        if rest.contains('/') {
            return path_suffixes(&rel_str).iter().any(|&suffix| glob_match(rest, suffix));
        }
        return glob_match(rest, file_name);
    }
    if pat.contains('/') {
        return glob_match(pat, &rel_str) || path_suffixes(&rel_str).iter().any(|&suffix| glob_match(pat, suffix));
    }
    glob_match(pat, file_name)
}

fn grep_fallback(root: &Path, pat: &str) -> String {
    let mut out = Vec::new();
    let _ = walk(root, &mut |p| {
        // `read_to_string` rejects most binary files; the NUL check covers
        // the rest (NUL is valid UTF-8 but marks binary content).
        if let Ok(contents) = std::fs::read_to_string(p) {
            if !contents.contains('\0') {
                for (i, line) in contents.lines().enumerate() {
                    if line.contains(pat) {
                        out.push(format!("{}:{}:{}", p.display(), i + 1, line));
                        if out.len() >= MAX_GREP_LINES {
                            return false;
                        }
                    }
                }
            }
        }
        out.len() < MAX_GREP_LINES
    });
    out.join("\n")
}

/// Integer-or-float millisecond timeout argument (truncated toward zero),
/// mirroring the `bash` tool's tolerance for fractional JSON numbers.
fn timeout_ms_arg(args: &Value, key: &str) -> Option<u64> {
    u64_arg(args, key).or_else(|| {
        args.get(key)
            .and_then(|v| v.as_f64())
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    })
}

/// Remove `<tag>...</tag>` blocks (including their contents) case-insensitively.
/// Crude by design: an unclosed block swallows the rest of the input.
fn remove_tag_block(input: &str, tag: &str) -> String {
    // ASCII lowercasing preserves byte length, so indices align with `input`.
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(input.len());
    let mut rest_start = 0usize;
    let mut search_from = 0usize;
    loop {
        let Some(open_at) = lower[search_from..].find(&open).map(|i| search_from + i) else {
            break;
        };
        let after = open_at + open.len();
        let boundary = lower
            .as_bytes()
            .get(after)
            .map(|b| matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
            .unwrap_or(true);
        if !boundary {
            search_from = after;
            continue;
        }
        out.push_str(&input[rest_start..open_at]);
        let Some(gt_rel) = lower[after..].find('>') else {
            rest_start = input.len();
            break;
        };
        let content_start = after + gt_rel + 1;
        rest_start = match lower[content_start..].find(&close) {
            Some(close_rel) => {
                let close_after = content_start + close_rel + close.len();
                match lower[close_after..].find('>') {
                    Some(close_gt_rel) => close_after + close_gt_rel + 1,
                    None => input.len(),
                }
            }
            None => input.len(),
        };
        search_from = rest_start;
        if rest_start >= input.len() {
            break;
        }
    }
    out.push_str(&input[rest_start..]);
    out
}

fn is_block_tag(tag: &str) -> bool {
    let inner = tag.trim_start_matches('<').trim_end_matches('>');
    let inner = inner.trim_start_matches('/');
    let name: String = inner.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    matches!(
        name.to_ascii_lowercase().as_str(),
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

fn decode_html_entities(input: &str) -> String {
    const ENTITIES: [(&str, &str); 7] = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&#39;", "'"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
    ];
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let rest = &input[i..];
        if let Some((entity, replacement)) = ENTITIES.iter().find(|(e, _)| rest.starts_with(e)) {
            out.push_str(replacement);
            i += entity.len();
        } else {
            let ch = rest.chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Crude HTML-to-text: drop script/style blocks, strip tags (block tags
/// become line breaks), decode common entities, trim lines.
fn strip_html(input: &str) -> String {
    let no_script = remove_tag_block(input, "script");
    let no_style = remove_tag_block(&no_script, "style");
    let mut text = String::with_capacity(no_style.len());
    let mut i = 0usize;
    while i < no_style.len() {
        let ch = no_style[i..].chars().next().unwrap_or('\0');
        if ch == '<' {
            match no_style[i..].find('>') {
                Some(rel) => {
                    if is_block_tag(&no_style[i..=i + rel]) {
                        text.push('\n');
                    }
                    i += rel + 1;
                }
                None => break,
            }
        } else {
            text.push(ch);
            i += ch.len_utf8();
        }
    }
    let decoded = decode_html_entities(&text);
    decoded
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn run_webfetch(url: &str, format: &str, timeout_ms: u64) -> String {
    // `timeout` is milliseconds upstream; curl's `--max-time` is seconds
    // (fractional values accepted). A timeout of 0 falls back to the default.
    let effective_ms = if timeout_ms == 0 { DEFAULT_WEBFETCH_TIMEOUT_MS } else { timeout_ms };
    let secs = format!("{}", effective_ms as f64 / 1000.0);
    let output = Command::new("curl")
        .arg("-fsSL")
        .arg("--max-time")
        .arg(&secs)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match output {
        Err(e) => format!("Error: {e}"),
        Ok(o) if o.status.success() => {
            let raw = lossy(&o.stdout);
            let converted = if format == "html" { raw } else { strip_html(&raw) };
            cap_bytes(&converted, MAX_OUTPUT_BYTES)
        }
        Ok(o) => {
            let err = lossy(&o.stderr);
            let err = err.trim();
            if err.is_empty() {
                format!("Error: curl failed with exit code {}", o.status.code().unwrap_or(-1))
            } else {
                format!("Error: {err}")
            }
        }
    }
}

pub fn execute(name: &str, args: &Value, cwd: &Path) -> String {
    match name {
        "read" => {
            let Some(file_path) = non_empty_str_arg(args, "filePath") else {
                return "Error: filePath is required".to_string();
            };
            let path = resolve(cwd, file_path);
            // Plain content (the TUI numbers lines); offset is 1-based.
            let offset = usize_arg(args, "offset").unwrap_or(1).max(1);
            let limit = usize_arg(args, "limit").unwrap_or(DEFAULT_READ_LIMIT);
            match std::fs::read_to_string(&path) {
                Ok(contents) => {
                    let selected = contents.lines().skip(offset - 1).take(limit).collect::<Vec<_>>().join("\n");
                    cap_bytes(&selected, MAX_OUTPUT_BYTES)
                }
                Err(e) => format!("Error reading file '{}': {e}", path.display()),
            }
        }
        "write" => {
            let Some(file_path) = non_empty_str_arg(args, "filePath") else {
                return "Error: filePath is required".to_string();
            };
            let Some(content) = str_arg(args, "content") else {
                return "Error: content is required".to_string();
            };
            let path = resolve(cwd, file_path);
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, content) {
                Ok(_) => format!("Wrote {} bytes", content.len()),
                Err(e) => format!("Error writing '{}': {e}", path.display()),
            }
        }
        "edit" => {
            let Some(file_path) = non_empty_str_arg(args, "filePath") else {
                return "Error: filePath is required".to_string();
            };
            let Some(old) = str_arg(args, "oldString") else {
                return "Error: oldString is required".to_string();
            };
            if old.is_empty() {
                return "Error: oldString must not be empty".to_string();
            }
            let Some(new) = str_arg(args, "newString") else {
                return "Error: newString is required".to_string();
            };
            let replace_all = bool_arg(args, "replaceAll") || bool_arg(args, "replace_all");
            let path = resolve(cwd, file_path);
            match std::fs::read_to_string(&path) {
                Ok(contents) => {
                    let count = contents.matches(old).count();
                    if count == 0 {
                        "Error: oldString not found".to_string()
                    } else if count > 1 && !replace_all {
                        format!(
                            "Error: oldString occurs {count} times; \
                             set replaceAll to true to replace every occurrence"
                        )
                    } else {
                        let updated = if replace_all {
                            contents.replace(old, new)
                        } else {
                            contents.replacen(old, new, 1)
                        };
                        match std::fs::write(&path, updated) {
                            Ok(_) => "Edited".to_string(),
                            Err(e) => format!("Error writing '{}': {e}", path.display()),
                        }
                    }
                }
                Err(e) => format!("Error reading file '{}': {e}", path.display()),
            }
        }
        // Upstream names this tool "shell"; accept it as an alias for "bash".
        "bash" | "shell" => {
            let Some(cmd) = shell_command_string(args) else {
                return "Error: command is required".to_string();
            };
            // Upstream canonical arg is `workdir`; models pass `cwd` instead
            // (upstream tool-input-repair renames it only when `workdir` is
            // absent), so honor `cwd` as an alias and let `workdir` win.
            // With neither key, validate_workdir(cwd, "") checks `cwd` itself.
            let workdir = shell_workdir_string(args);
            let effective_cwd = match validate_workdir(cwd, workdir.as_deref().unwrap_or("")) {
                Ok(p) => p,
                Err(e) => return e,
            };
            // Timeout is milliseconds upstream (0 = no deadline); tolerate a
            // fractional JSON number by truncating toward zero.
            let timeout_ms = u64_arg(args, "timeout")
                .or_else(|| {
                    args.get("timeout")
                        .and_then(|v| v.as_f64())
                        .filter(|f| f.is_finite() && *f >= 0.0)
                        .map(|f| f as u64)
                })
                .unwrap_or(DEFAULT_BASH_TIMEOUT_MS);
            run_bash(&cmd, &effective_cwd, timeout_ms)
        }
        "list" => {
            let path = resolve(cwd, non_empty_str_arg(args, "path").unwrap_or("."));
            match std::fs::read_dir(&path) {
                Ok(rd) => {
                    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
                    entries.sort_by(|a, b| a.path().cmp(&b.path()));
                    entries
                        .iter()
                        .map(|e| {
                            let p = e.path();
                            let kind = if p.is_dir() { "dir" } else { "file" };
                            format!("{} {}", kind, p.display())
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "glob" => {
            let Some(pat) = non_empty_str_arg(args, "pattern") else {
                return "Error: pattern is required".to_string();
            };
            let root = resolve(cwd, non_empty_str_arg(args, "path").unwrap_or("."));
            let mut out = Vec::new();
            let _ = walk(&root, &mut |p| {
                if glob_matches(pat, p, &root) {
                    out.push(p.display().to_string());
                }
                out.len() < MAX_GLOB_RESULTS
            });
            out.sort();
            out.dedup();
            out.join("\n")
        }
        "grep" => {
            let Some(pat) = non_empty_str_arg(args, "pattern") else {
                return "Error: pattern is required".to_string();
            };
            let root = resolve(cwd, non_empty_str_arg(args, "path").unwrap_or("."));
            // Delegate to rg when available (fast, low mem, regex, skips
            // binary files by default); std walk fallback is literal-match.
            let rg = Command::new("rg")
                .args([
                    "--line-number",
                    "--max-count",
                    "100",
                    "--glob",
                    "!**/target/**",
                    "--glob",
                    "!**/.git/**",
                    "--glob",
                    "!**/node_modules/**",
                    "--",
                ])
                .arg(pat)
                .arg(&root)
                .output();
            match rg {
                Ok(o) => cap_lines(&lossy(&o.stdout), MAX_GREP_LINES),
                Err(_) => grep_fallback(&root, pat),
            }
        }
        "webfetch" => {
            let Some(url_raw) = non_empty_str_arg(args, "url") else {
                return "Error: url is required".to_string();
            };
            let url = url_raw.trim();
            if url.is_empty() {
                return "Error: url is required".to_string();
            }
            let lower_url = url.to_ascii_lowercase();
            if !lower_url.starts_with("http://") && !lower_url.starts_with("https://") {
                return "Error: url must start with http:// or https://".to_string();
            }
            let format_owned = str_arg(args, "format")
                .filter(|f| !f.is_empty())
                .unwrap_or("markdown")
                .to_ascii_lowercase();
            if !matches!(format_owned.as_str(), "markdown" | "text" | "html") {
                return format!("Error: invalid format '{format_owned}' (expected markdown, text, or html)");
            }
            let timeout_ms = timeout_ms_arg(args, "timeout").unwrap_or(DEFAULT_WEBFETCH_TIMEOUT_MS);
            run_webfetch(url, &format_owned, timeout_ms)
        }
        other => format!("Error: unknown tool {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-tools-test-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_fixture(dir: &Path, rel: &str, content: &str) -> PathBuf {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(&p, content).expect("write fixture");
        p
    }

    #[test]
    fn write_then_read_honors_offset_and_limit() {
        let dir = temp_root("read");
        let out = execute("write", &json!({"filePath": "a.txt", "content": "line1\nline2\nline3\n"}), &dir);
        assert!(out.contains("Wrote"), "{out}");

        assert_eq!(execute("read", &json!({"filePath": "a.txt"}), &dir), "line1\nline2\nline3");
        assert_eq!(
            execute("read", &json!({"filePath": "a.txt", "offset": 2, "limit": 1}), &dir),
            "line2"
        );
        assert!(
            execute("read", &json!({}), &dir).contains("filePath is required"),
            "missing filePath must be reported"
        );
        assert!(
            execute("read", &json!({"filePath": "missing.txt"}), &dir).contains("Error"),
            "missing file must error"
        );
        cleanup(&dir);
    }

    #[test]
    fn edit_single_ambiguous_and_replace_all() {
        let dir = temp_root("edit");
        write_fixture(&dir, "a.txt", "foo bar foo\nunique\n");

        let ambiguous = execute(
            "edit",
            &json!({"filePath": "a.txt", "oldString": "foo", "newString": "baz", "replaceAll": false}),
            &dir,
        );
        assert!(ambiguous.contains("occurs 2 times"), "{ambiguous}");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "foo bar foo\nunique\n",
            "ambiguous edit must not modify the file"
        );

        let replaced = execute(
            "edit",
            &json!({"filePath": "a.txt", "oldString": "foo", "newString": "baz", "replaceAll": true}),
            &dir,
        );
        assert_eq!(replaced, "Edited");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "baz bar baz\nunique\n"
        );

        let single = execute(
            "edit",
            &json!({"filePath": "a.txt", "oldString": "unique", "newString": "only"}),
            &dir,
        );
        assert_eq!(single, "Edited");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "baz bar baz\nonly\n"
        );

        assert!(execute("edit", &json!({"filePath": "a.txt", "oldString": "", "newString": "x"}), &dir,).contains("must not be empty"));
        assert!(execute("edit", &json!({"filePath": "a.txt", "oldString": "absent", "newString": "x"}), &dir,).contains("not found"));
        cleanup(&dir);
    }

    #[test]
    fn glob_finds_files_by_pattern_and_exact_name() {
        let dir = temp_root("glob");
        write_fixture(&dir, "a.rs", "fn a() {}\n");
        write_fixture(&dir, "b.txt", "hello\n");
        write_fixture(&dir, "sub/c.rs", "fn c() {}\n");

        let recursive = execute("glob", &json!({"pattern": "**/*.rs"}), &dir);
        let a_path = dir.join("a.rs").display().to_string();
        let c_path = dir.join("sub/c.rs").display().to_string();
        assert!(recursive.contains(&a_path), "{recursive}");
        assert!(recursive.contains(&c_path), "{recursive}");
        assert!(!recursive.contains("b.txt"), "{recursive}");
        assert!(
            recursive.find(&a_path) < recursive.find(&c_path),
            "glob results must be sorted: {recursive}"
        );

        let by_ext = execute("glob", &json!({"pattern": "*.txt"}), &dir);
        assert!(by_ext.contains("b.txt"), "{by_ext}");
        assert!(!by_ext.contains("a.rs"), "{by_ext}");

        let exact = execute("glob", &json!({"pattern": "b.txt"}), &dir);
        assert_eq!(exact, dir.join("b.txt").display().to_string());
        cleanup(&dir);
    }

    #[test]
    fn grep_finds_text_and_skips_target() {
        let dir = temp_root("grep");
        write_fixture(&dir, "a.txt", "needle here\nother\n");
        write_fixture(&dir, "target/b.txt", "needle in target\n");

        let out = execute("grep", &json!({"pattern": "needle"}), &dir);
        assert!(out.contains("needle here"), "{out}");
        assert!(!out.contains("target"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn bash_echo_reports_exit_code() {
        let dir = temp_root("bash-echo");
        let out = execute("bash", &json!({"command": "echo hello"}), &dir);
        assert!(out.contains("hello"), "{out}");
        assert!(out.contains("(exit 0)"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn bash_timeout_kills_sleep_and_reports_partial_output() {
        let dir = temp_root("bash-timeout");
        let start = std::time::Instant::now();
        let out = execute("bash", &json!({"command": "echo early; sleep 5", "timeout": 1000}), &dir);
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}: {out}");
        assert!(out.contains("early"), "partial output lost: {out}");
        assert!(out.contains("timeout"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn bash_honors_workdir_and_cwd_alias() {
        let dir = temp_root("bash-workdir");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");
        std::fs::create_dir_all(dir.join("other")).expect("create other dir");

        // `pwd -L` prints the directory the shell started in; compare
        // against the canonical path so a symlinked temp dir cannot flake.
        let sub = std::fs::canonicalize(dir.join("sub")).expect("canonical sub");
        let other = std::fs::canonicalize(dir.join("other")).expect("canonical other");
        let via_workdir = execute("bash", &json!({"command": "pwd -L", "workdir": "sub"}), &dir);
        assert!(via_workdir.contains(&sub.display().to_string()), "{via_workdir}");
        assert!(via_workdir.contains("(exit 0)"), "{via_workdir}");

        // `cwd` is accepted as an alias when `workdir` is absent (upstream
        // tool-input-repair renames cwd -> workdir only in that case).
        let via_cwd = execute("bash", &json!({"command": "pwd -L", "cwd": "sub"}), &dir);
        assert!(via_cwd.contains(&sub.display().to_string()), "{via_cwd}");

        // When both are passed, `workdir` wins and `cwd` is ignored.
        let both = execute("bash", &json!({"command": "pwd -L", "workdir": "sub", "cwd": "other"}), &dir);
        assert!(both.contains(&sub.display().to_string()), "{both}");
        assert!(!both.contains(&other.display().to_string()), "{both}");

        // Absolute workdir is honored as-is.
        let via_abs = execute(
            "bash",
            &json!({"command": "pwd -L", "workdir": dir.join("other").display().to_string()}),
            &dir,
        );
        assert!(via_abs.contains(&other.display().to_string()), "{via_abs}");

        // Upstream tool name "shell" is accepted as an alias for "bash".
        let aliased = execute("shell", &json!({"command": "echo aliased"}), &dir);
        assert!(aliased.contains("aliased"), "{aliased}");
        assert!(aliased.contains("(exit 0)"), "{aliased}");
        cleanup(&dir);
    }

    #[test]
    fn bash_missing_or_file_workdir_reports_upstream_message() {
        let dir = temp_root("bash-workdir-errors");
        write_fixture(&dir, "afile.txt", "x");

        let missing = execute("bash", &json!({"command": "echo hi", "workdir": "missing"}), &dir);
        assert_eq!(
            missing,
            format!("Working directory does not exist: {}", dir.join("missing").display())
        );

        let via_cwd = execute("bash", &json!({"command": "echo hi", "cwd": "missing"}), &dir);
        assert_eq!(via_cwd, missing);

        let not_dir = execute("bash", &json!({"command": "echo hi", "workdir": "afile.txt"}), &dir);
        assert_eq!(
            not_dir,
            format!("Working directory is not a directory: {}", dir.join("afile.txt").display())
        );
        cleanup(&dir);
    }

    #[test]
    fn bash_timeout_zero_means_no_deadline_and_ms_units() {
        let dir = temp_root("bash-timeout-zero");
        // timeout 0 = no deadline upstream: a quick command just completes.
        let out = execute("bash", &json!({"command": "echo done", "timeout": 0}), &dir);
        assert!(out.contains("done"), "{out}");
        assert!(out.contains("(exit 0)"), "{out}");

        // Milliseconds: 250ms kills a 5s sleep well before it would finish.
        let start = std::time::Instant::now();
        let out = execute("bash", &json!({"command": "sleep 5", "timeout": 250}), &dir);
        assert!(start.elapsed() < Duration::from_secs(4), "took {:?}: {out}", start.elapsed());
        assert!(out.contains("timeout after 250ms"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn validate_workdir_resolves_and_reports_upstream_messages() {
        let dir = temp_root("validate-workdir");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");
        write_fixture(&dir, "afile.txt", "x");

        // Relative, absolute, "."-normalized, and empty (= cwd itself) all pass.
        assert_eq!(validate_workdir(&dir, "sub").expect("relative subdir"), dir.join("sub"));
        assert_eq!(
            validate_workdir(&dir, &dir.join("sub").display().to_string()).expect("absolute subdir"),
            dir.join("sub")
        );
        assert_eq!(validate_workdir(&dir, "./sub").expect("dot subdir"), dir.join("sub"));
        assert_eq!(validate_workdir(&dir, "").expect("empty means cwd"), dir);

        // Exact upstream strings, with the resolved path (not the raw input).
        assert_eq!(
            validate_workdir(&dir, "missing").expect_err("missing must fail"),
            format!("Working directory does not exist: {}", dir.join("missing").display())
        );
        assert_eq!(
            validate_workdir(&dir, "afile.txt").expect_err("file must fail"),
            format!("Working directory is not a directory: {}", dir.join("afile.txt").display())
        );
        // A missing cwd itself is reported the same way (bash with no workdir set).
        let gone = dir.join("gone");
        assert_eq!(
            validate_workdir(&gone, "").expect_err("missing cwd must fail"),
            format!("Working directory does not exist: {}", gone.display())
        );
        // Machine-prefixed cwd is NOT interpreted here (handlers map it to 503
        // before calling); it resolves under cwd and reports does-not-exist.
        assert_eq!(
            validate_workdir(&dir, "nope:/tmp").expect_err("machine prefix must fail locally"),
            format!("Working directory does not exist: {}", dir.join("nope:/tmp").display())
        );
        cleanup(&dir);
    }

    #[test]
    fn shell_command_and_workdir_strings_extract_for_handlers() {
        // Command: present non-empty string only.
        assert_eq!(shell_command_string(&json!({"command": "echo hi"})).as_deref(), Some("echo hi"));
        assert_eq!(shell_command_string(&json!({})), None);
        assert_eq!(shell_command_string(&json!({"command": ""})), None);
        assert_eq!(shell_command_string(&json!({"command": 42})), None);
        assert_eq!(shell_command_string(&json!("not-an-object")), None);

        // Workdir: canonical `workdir` wins, `cwd` is the alias, empty loses.
        assert_eq!(shell_workdir_string(&json!({"workdir": "a", "cwd": "b"})).as_deref(), Some("a"));
        assert_eq!(shell_workdir_string(&json!({"cwd": "b"})).as_deref(), Some("b"));
        assert_eq!(shell_workdir_string(&json!({"workdir": "", "cwd": "b"})).as_deref(), Some("b"));
        assert_eq!(shell_workdir_string(&json!({"workdir": 42, "cwd": "b"})).as_deref(), Some("b"));
        assert_eq!(shell_workdir_string(&json!({})), None);
        assert_eq!(shell_workdir_string(&json!({"command": "echo hi"})), None);

        // Handler-shaped reuse (session/global shell): extract, then validate.
        let dir = temp_root("shell-extract");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");
        let body = json!({"command": "pwd -L", "cwd": "sub"});
        let command = shell_command_string(&body).expect("command present");
        let workdir = shell_workdir_string(&body).expect("cwd alias present");
        assert_eq!(validate_workdir(&dir, &workdir).expect("valid workdir"), dir.join("sub"));
        assert_eq!(command, "pwd -L");

        let bad = json!({"command": "echo hi", "workdir": "missing"});
        let workdir = shell_workdir_string(&bad).expect("workdir present");
        assert_eq!(
            validate_workdir(&dir, &workdir).expect_err("missing workdir must fail"),
            format!("Working directory does not exist: {}", dir.join("missing").display())
        );
        cleanup(&dir);
    }

    #[test]
    fn run_shell_capture_echo_exit_code_stderr_and_cwd() {
        let dir = temp_root("shell-capture");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");

        let (out, code) = run_shell_capture("echo hi", &dir).expect("echo hi spawns");
        assert_eq!(code, 0);
        assert_eq!(out, "hi\n");

        // Non-zero exit is Ok carrying its code, with output preserved.
        let (out, code) = run_shell_capture("echo oops; exit 3", &dir).expect("exit 3 spawns");
        assert_eq!(code, 3);
        assert!(out.contains("oops"), "{out}");

        // Stdout and stderr are combined.
        let (out, code) = run_shell_capture("echo out; echo err >&2", &dir).expect("both streams spawn");
        assert_eq!(code, 0);
        assert!(out.contains("out"), "{out}");
        assert!(out.contains("err"), "{out}");

        // cwd honored.
        let sub = std::fs::canonicalize(dir.join("sub")).expect("canonical sub");
        let (out, code) = run_shell_capture("pwd -L", &dir.join("sub")).expect("pwd spawns");
        assert_eq!(code, 0);
        assert!(out.contains(&sub.display().to_string()), "{out}");

        // Spawn failure (nonexistent cwd) is Err, distinct from exit codes.
        assert!(run_shell_capture("echo hi", &dir.join("missing")).is_err());

        cleanup(&dir);
    }

    #[test]
    fn session_shell_virtual_text_matches_upstream_synthetic_shape() {
        // Exit 0 with output: upstream userNotification body, no exit notice.
        assert_eq!(
            session_shell_virtual_text("echo hi", "hi\n", 0),
            "The following shell command was executed by the user:\n\
             <background-result kind=\"shell\" state=\"completed\" command=\"echo hi\">\n\
             hi\n\n</background-result>"
        );
        // Non-zero with output: output + "\n\nExit code: N" notice.
        assert_eq!(
            session_shell_virtual_text("exit 3", "oops\n", 3),
            "The following shell command was executed by the user:\n\
             <background-result kind=\"shell\" state=\"completed\" command=\"exit 3\">\n\
             oops\n\n\nExit code: 3\n</background-result>"
        );
        // Empty output placeholders (upstream `noOutput`).
        let silent_ok = session_shell_virtual_text("true", "", 0);
        assert!(silent_ok.contains("(no output, exit code 0)"), "{silent_ok}");
        assert!(!silent_ok.contains("Exit code:"), "{silent_ok}");
        let silent_fail = session_shell_virtual_text("exit 3", "", 3);
        assert!(silent_fail.contains("(no output)\n\nExit code: 3"), "{silent_fail}");
    }

    const WEBFETCH_FIXTURE_HTML: &str = "<html><head><title>Fixture</title>\
        <style>.x{color:red}STYLESECRET</style>\
        <script>var SCRIPTSECRET=1;</script></head>\
        <body><h1>Hello &amp; welcome</h1>\
        <p>World &#39;quoted&#39; &lt;tag&gt; &quot;dq&quot;</p></body></html>";

    /// Serve `body` once on an ephemeral port (std only) and return its URL.
    fn serve_webfetch_once(status: u16, body: &str) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind webfetch test server");
        let addr = listener.local_addr().expect("webfetch test server addr");
        let body = body.to_owned();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            // Consume the request headers before responding.
            let mut request: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        request.extend_from_slice(&chunk[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") || request.len() > 16_384 {
                            break;
                        }
                    }
                }
            }
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                _ => "Status",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        format!("http://{addr}/")
    }

    #[test]
    fn webfetch_text_and_default_markdown_strip_tags_scripts_and_entities() {
        let dir = temp_root("webfetch-text");

        let url = serve_webfetch_once(200, WEBFETCH_FIXTURE_HTML);
        let out = execute("webfetch", &json!({"url": url, "format": "text"}), &dir);
        assert!(out.contains("Hello & welcome"), "{out}");
        assert!(out.contains("World 'quoted' <tag> \"dq\""), "{out}");
        assert!(!out.contains("SCRIPTSECRET"), "{out}");
        assert!(!out.contains("STYLESECRET"), "{out}");
        assert!(!out.contains("<h1>"), "{out}");
        assert!(!out.contains("<p>"), "{out}");
        assert!(!out.contains("&amp;"), "{out}");
        assert!(!out.contains("&#39;"), "{out}");

        // Absent format defaults to markdown, stripped the same crude way.
        let url = serve_webfetch_once(200, WEBFETCH_FIXTURE_HTML);
        let out = execute("webfetch", &json!({"url": url}), &dir);
        assert!(out.contains("Hello & welcome"), "{out}");
        assert!(!out.contains("SCRIPTSECRET"), "{out}");
        assert!(!out.contains("<h1>"), "{out}");

        cleanup(&dir);
    }

    #[test]
    fn webfetch_html_returns_raw_markup() {
        let dir = temp_root("webfetch-html");
        let url = serve_webfetch_once(200, WEBFETCH_FIXTURE_HTML);
        let out = execute("webfetch", &json!({"url": url, "format": "html", "timeout": 5000}), &dir);
        assert!(out.contains("<h1>Hello &amp; welcome</h1>"), "{out}");
        assert!(out.contains("<script>"), "{out}");
        assert!(out.contains("SCRIPTSECRET"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn webfetch_404_is_an_error() {
        let dir = temp_root("webfetch-404");
        let url = serve_webfetch_once(404, "nope");
        let out = execute("webfetch", &json!({"url": url, "format": "text"}), &dir);
        assert!(out.contains("Error"), "{out}");
        assert!(out.contains("404"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn webfetch_validates_url_and_format_and_def() {
        let dir = temp_root("webfetch-validate");

        assert!(
            execute("webfetch", &json!({}), &dir).contains("url is required"),
            "missing url must be reported"
        );
        assert!(
            execute("webfetch", &json!({"url": "ftp://example.com/x"}), &dir).contains("Error"),
            "non-http(s) url must be reported"
        );
        assert!(
            execute("webfetch", &json!({"url": "http://127.0.0.1/", "format": "pdf"}), &dir).contains("invalid format"),
            "bad format must be reported"
        );

        let defs = tool_defs();
        let def = defs.iter().find(|d| d.name == "webfetch").expect("webfetch tool def");
        assert_eq!(def.parameters["required"], json!(["url"]));
        assert_eq!(def.parameters["properties"]["format"]["enum"], json!(["markdown", "text", "html"]));
        assert!(def.parameters["properties"]["url"].is_object());
        assert!(def.parameters["properties"]["timeout"].is_object());
        cleanup(&dir);
    }
}

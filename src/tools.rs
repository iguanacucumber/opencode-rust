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

fn format_bash_output(stdout: &[u8], stderr: &[u8], code: i32) -> String {
    let mut out = lossy(stdout);
    let err = lossy(stderr);
    if !err.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&err);
    }
    let out = cap_bytes(&out, MAX_OUTPUT_BYTES);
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
}

use crate::types::ToolDef;
use serde_json::Value;
use std::path::{Path, PathBuf};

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
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"oldString":{"type":"string"},"newString":{"type":"string"}},"required":["filePath","oldString","newString"]}),
        },
        ToolDef {
            name: "bash".into(),
            description: "Run a shell command".into(),
            parameters: serde_json::json!({"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer"}},"required":["command"]}),
        },
        ToolDef {
            name: "grep".into(),
            description: "Search file contents by regex".into(),
            parameters: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]}),
        },
        ToolDef {
            name: "glob".into(),
            description: "Find files by glob pattern".into(),
            parameters: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"]}),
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
    if pb.is_absolute() {
        pb
    } else {
        cwd.join(pb)
    }
}

pub fn execute(name: &str, args: &Value, cwd: &Path) -> String {
    match name {
        "read" => {
            let path = resolve(
                cwd,
                args.get("filePath").and_then(|v| v.as_str()).unwrap_or(""),
            );
            match std::fs::read_to_string(&path) {
                Ok(mut s) => {
                    let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
                    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(2000) as usize;
                    s = s
                        .lines()
                        .skip(offset.saturating_sub(1))
                        .take(limit)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if s.len() > 100_000 {
                        s.truncate(100_000);
                    }
                    s
                }
                Err(e) => format!("Error reading file: {e}"),
            }
        }
        "write" => {
            let path = resolve(
                cwd,
                args.get("filePath").and_then(|v| v.as_str()).unwrap_or(""),
            );
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            match std::fs::write(&path, content) {
                Ok(_) => format!("Wrote {} bytes", content.len()),
                Err(e) => format!("Error writing: {e}"),
            }
        }
        "edit" => {
            let path = resolve(
                cwd,
                args.get("filePath").and_then(|v| v.as_str()).unwrap_or(""),
            );
            let old = args.get("oldString").and_then(|v| v.as_str()).unwrap_or("");
            let new = args.get("newString").and_then(|v| v.as_str()).unwrap_or("");
            match std::fs::read_to_string(&path) {
                Ok(s) if s.contains(old) => match std::fs::write(&path, s.replacen(old, new, 1)) {
                    Ok(_) => "Edited".into(),
                    Err(e) => format!("Error: {e}"),
                },
                Ok(_) => "Error: oldString not found".into(),
                Err(e) => format!("Error: {e}"),
            }
        }
        "bash" => {
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            match std::process::Command::new("bash")
                .arg("-c")
                .arg(cmd)
                .current_dir(cwd)
                .output()
            {
                Ok(o) => {
                    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                    let err = String::from_utf8_lossy(&o.stderr).into_owned();
                    if !err.is_empty() {
                        s.push_str(&err);
                    }
                    if s.len() > 100_000 {
                        s.truncate(100_000);
                    }
                    format!("{s}\n(exit {})", o.status.code().unwrap_or(-1))
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "list" => {
            let path = resolve(
                cwd,
                args.get("path").and_then(|v| v.as_str()).unwrap_or("."),
            );
            match std::fs::read_dir(&path) {
                Ok(rd) => rd
                    .filter_map(|e| e.ok())
                    .map(|e| {
                        let p = e.path();
                        let kind = if p.is_dir() { "dir" } else { "file" };
                        format!("{} {}", kind, p.display())
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("Error: {e}"),
            }
        }
        "glob" => {
            // minimal: pattern without ** magic beyond substring match on filename
            let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            let needle = pat.trim_start_matches("**/").trim_start_matches("./");
            let ext = needle.rsplit('.').next().unwrap_or("");
            let mut out = Vec::new();
            walk(cwd, &mut |p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if needle.contains('*') {
                    let mid = needle.trim_matches('*');
                    if name.contains(mid) || name.ends_with(ext) {
                        out.push(p.display().to_string());
                    }
                } else if name == needle {
                    out.push(p.display().to_string());
                }
                out.len() < 200
            });
            out.join("\n")
        }
        "grep" => {
            let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            let root = resolve(
                cwd,
                args.get("path").and_then(|v| v.as_str()).unwrap_or("."),
            );
            // delegate to rg/grep binary when available (fast, low mem), std walk fallback
            let rg = std::process::Command::new("rg")
                .args(["--line-number", "--max-count", "100", pat])
                .arg(&root)
                .output();
            match rg {
                Ok(o) if o.status.success() || !o.stdout.is_empty() => {
                    String::from_utf8_lossy(&o.stdout).into_owned()
                }
                _ => {
                    let mut out = Vec::new();
                    walk(&root, &mut |p| {
                        if let Ok(s) = std::fs::read_to_string(p) {
                            for (i, line) in s.lines().enumerate() {
                                if line.contains(pat) {
                                    out.push(format!("{}:{}:{}", p.display(), i + 1, line));
                                }
                            }
                        }
                        out.len() < 200
                    });
                    out.join("\n")
                }
            }
        }
        other => format!("Error: unknown tool {other}"),
    }
}

fn walk(dir: &Path, f: &mut impl FnMut(&Path) -> bool) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.filter_map(|x| x.ok()) {
        let p = e.path();
        if p.is_dir() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n == "target" || n == ".git" || n == "node_modules")
                .unwrap_or(false)
            {
                continue;
            }
            walk(&p, f);
        } else if !f(&p) {
            return;
        }
    }
}

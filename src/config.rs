use serde_json::Value;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub directory: String,
    pub raw: Value,
    pub model: Option<String>,
}

/// Strip // and /* */ comments outside strings (good-enough JSONC).
pub fn strip_jsonc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_str = false;
    let mut esc = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

pub fn load(directory: &str) -> LoadedConfig {
    let mut merged = serde_json::json!({});
    // root -> cwd: direct files first, then .opencode files (they override)
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut cur = PathBuf::from(directory);
    loop {
        chain.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    chain.reverse();
    let mut files: Vec<PathBuf> = Vec::new();
    for d in &chain {
        files.push(d.join("opencode.jsonc"));
        files.push(d.join("opencode.json"));
    }
    for d in &chain {
        files.push(d.join(".opencode/opencode.jsonc"));
        files.push(d.join(".opencode/opencode.json"));
    }
    for f in files {
        if let Ok(text) = std::fs::read_to_string(&f) {
            if let Ok(v) = serde_json::from_str::<Value>(&strip_jsonc(&text)) {
                merge(&mut merged, v);
            }
        }
    }
    // global config lowest precedence already handled? Global merges under project:
    // (prepended by re-merging if present and env OPENCODE_CONFIG_DIR set — kept simple)
    let model = merged
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    LoadedConfig {
        directory: directory.into(),
        raw: merged,
        model,
    }
}

fn merge(dst: &mut Value, src: Value) {
    match (dst, src) {
        (Value::Object(d), Value::Object(s)) => {
            for (k, v) in s {
                match d.entry(k) {
                    serde_json::map::Entry::Vacant(e) => {
                        e.insert(v);
                    }
                    serde_json::map::Entry::Occupied(mut e) => {
                        let cur = e.get_mut();
                        merge(cur, v);
                    }
                }
            }
        }
        (d, s) => *d = s,
    }
}

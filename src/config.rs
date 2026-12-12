use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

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
    let model = merged.get("model").and_then(|v| v.as_str()).map(|s| s.to_string());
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

/// Per-file cap for instruction files.
const MAX_INSTRUCTION_BYTES: usize = 100 * 1024;

/// `$XDG_CONFIG_HOME` when set and non-empty, else `~/.config`, else `.config`.
fn config_home() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config");
        }
    }
    PathBuf::from(".config")
}

/// Global config path: `$XDG_CONFIG_HOME/opencode/opencode.jsonc`
/// (or `~/.config/opencode/opencode.jsonc` when `XDG_CONFIG_HOME` is unset),
/// falling back to `opencode.json` when only that file exists.
/// Only existence is checked here; file contents are never read.
pub fn global_config_path() -> PathBuf {
    let dir = config_home().join("opencode");
    let jsonc = dir.join("opencode.jsonc");
    if jsonc.exists() {
        return jsonc;
    }
    let json = dir.join("opencode.json");
    if json.exists() {
        return json;
    }
    jsonc
}

/// Parse simple `key: value` frontmatter between `---` fences.
/// Blank lines and `#` comments are skipped, surrounding quotes on a value
/// are stripped, and a value may contain colons (only the first splits).
/// Returns an empty map when there is no opening fence or no closing fence.
pub fn parse_frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return BTreeMap::new();
    };
    if first.trim_start_matches('\u{feff}').trim() != "---" {
        return BTreeMap::new();
    }
    let mut map = BTreeMap::new();
    for line in lines {
        let line = line.trim();
        if line == "---" {
            return map;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let mut value = value.trim();
        if value.len() >= 2 && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\''))) {
            value = &value[1..value.len() - 1];
        }
        map.insert(key.to_string(), value.to_string());
    }
    BTreeMap::new()
}

fn frontmatter_value<'a>(fm: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    fm.get(key)
        .map(String::as_str)
        .or_else(|| fm.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str()))
}

/// Built-in agents, matching the shapes served by `main.rs`.
fn builtin_agents() -> Vec<Value> {
    vec![
        json!({
            "id": "build",
            "name": "Build",
            "description": "The default agent. Executes tools based on configured permissions.",
            "mode": "primary",
            "hidden": false,
            "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
        }),
        json!({
            "id": "plan",
            "name": "Plan",
            "description": "Planning agent (read-only).",
            "mode": "primary",
            "hidden": false,
            "permissions": [
                {"action": "*", "resource": "*", "effect": "deny"},
                {"action": "read", "resource": "*", "effect": "allow"}
            ]
        }),
    ]
}

/// Scan one agents directory for `*.md` files, sorted by path.
/// The file stem is the id; frontmatter `description`/`mode` (and optionally
/// `name`/`hidden`) are used, the markdown body is ignored.
fn scan_agent_files(dir: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| {
            let id = path.file_stem()?.to_str()?;
            if id.is_empty() {
                return None;
            }
            let text = std::fs::read_to_string(path).ok()?;
            let fm = parse_frontmatter(&text);
            let description = frontmatter_value(&fm, "description").unwrap_or_default();
            let mode = frontmatter_value(&fm, "mode").filter(|mode| !mode.is_empty()).unwrap_or("subagent");
            let name = frontmatter_value(&fm, "name").filter(|name| !name.is_empty()).unwrap_or(id);
            let hidden = frontmatter_value(&fm, "hidden")
                .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
            Some(json!({
                "id": id,
                "name": name,
                "description": description,
                "mode": mode,
                "hidden": hidden,
                "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
            }))
        })
        .collect()
}

fn upsert_agent(agents: &mut Vec<Value>, agent: Value) {
    let id = agent.get("id").and_then(Value::as_str).map(ToString::to_string);
    if let Some(id) = id.as_deref() {
        if let Some(pos) = agents
            .iter()
            .position(|existing| existing.get("id").and_then(Value::as_str) == Some(id))
        {
            agents[pos] = agent;
            return;
        }
    }
    agents.push(agent);
}

/// Discover agents: builtins (`build`, `plan`), overridden by
/// `$XDG_CONFIG_HOME/opencode/agents/*.md` and then by
/// `<directory>/.opencode/agents/*.md` (same-id entries replace earlier ones).
pub fn discover_agents(directory: &str) -> Vec<Value> {
    let mut agents = builtin_agents();
    for agent in scan_agent_files(&config_home().join("opencode").join("agents")) {
        upsert_agent(&mut agents, agent);
    }
    for agent in scan_agent_files(&Path::new(directory).join(".opencode").join("agents")) {
        upsert_agent(&mut agents, agent);
    }
    agents
}

/// Body of a skill file: text after the closing frontmatter fence when
/// present, otherwise the whole text.
fn skill_body(text: &str) -> String {
    let mut rest = text;
    let mut saw_opening = false;
    while !rest.is_empty() {
        let (line, next) = match rest.find('\n') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, ""),
        };
        let trimmed = line.trim_end_matches('\r').trim_start_matches('\u{feff}').trim();
        if !saw_opening {
            if trimmed != "---" {
                return text.to_string();
            }
            saw_opening = true;
        } else if trimmed == "---" {
            return next.to_string();
        }
        if next.is_empty() {
            break;
        }
        rest = next;
    }
    text.to_string()
}

/// Scan one skills directory for `*/SKILL.md` entries, sorted by path.
/// `id` is the skill directory name; `name`/`description` come from
/// frontmatter (`name` falls back to `id`), `path` is the `SKILL.md` file,
/// and `content` is the markdown body after the frontmatter.
fn scan_skill_files(dir: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut skill_dirs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).filter(|path| path.is_dir()).collect();
    skill_dirs.sort();
    skill_dirs
        .iter()
        .filter_map(|skill_dir| {
            let id = skill_dir.file_name()?.to_str()?.to_string();
            if id.is_empty() {
                return None;
            }
            let file = skill_dir.join("SKILL.md");
            let text = std::fs::read_to_string(&file).ok()?;
            let fm = parse_frontmatter(&text);
            let name = frontmatter_value(&fm, "name")
                .filter(|name| !name.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| id.clone());
            let description = frontmatter_value(&fm, "description").unwrap_or_default().to_string();
            Some(json!({
                "id": id,
                "name": name,
                "description": description,
                "path": file.display().to_string(),
                "content": skill_body(&text)
            }))
        })
        .collect()
}

fn upsert_skill(skills: &mut Vec<Value>, skill: Value) {
    let id = skill.get("id").and_then(Value::as_str).map(ToString::to_string);
    if let Some(id) = id.as_deref() {
        if let Some(pos) = skills
            .iter()
            .position(|existing| existing.get("id").and_then(Value::as_str) == Some(id))
        {
            skills[pos] = skill;
            return;
        }
    }
    skills.push(skill);
}

fn discover_skills_in(roots: &[PathBuf]) -> Vec<Value> {
    let mut skills = Vec::new();
    for root in roots {
        for skill in scan_skill_files(root) {
            upsert_skill(&mut skills, skill);
        }
    }
    skills
}

/// Discover skills from `$XDG_CONFIG_HOME/opencode/skills/*/SKILL.md`
/// (usually `~/.config/opencode/skills/*/SKILL.md`) and then
/// `<directory>/.opencode/skills/*/SKILL.md` (same-id entries replace
/// earlier ones).
pub fn discover_skills(directory: &str) -> Vec<Value> {
    discover_skills_in(&[
        config_home().join("opencode").join("skills"),
        Path::new(directory).join(".opencode").join("skills"),
    ])
}

/// Ancestors of `directory`, from the root down to `directory` itself.
fn ancestor_chain(directory: &str) -> Vec<PathBuf> {
    let mut chain: Vec<PathBuf> = Path::new(directory).ancestors().map(Path::to_path_buf).collect();
    chain.reverse();
    chain
}

/// Read a file, capped at [`MAX_INSTRUCTION_BYTES`] (on a char boundary).
fn read_capped(path: &Path) -> Option<String> {
    let limit = u64::try_from(MAX_INSTRUCTION_BYTES + 4).unwrap_or(u64::MAX);
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(limit).read_to_string(&mut text).ok()?;
    if text.len() > MAX_INSTRUCTION_BYTES {
        let mut end = MAX_INSTRUCTION_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Some(text)
}

fn push_instruction(out: &mut Vec<String>, seen: &mut HashSet<PathBuf>, path: &Path) {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !seen.insert(key) {
        return;
    }
    if let Some(text) = read_capped(path) {
        out.push(text);
    }
}

/// `instructions` entries from the merged config: a string or a list of strings.
fn config_instruction_patterns(directory: &str) -> Vec<String> {
    match load(directory).raw.get("instructions") {
        Some(Value::String(pattern)) => vec![pattern.clone()],
        Some(Value::Array(patterns)) => patterns.iter().filter_map(Value::as_str).map(ToString::to_string).collect(),
        _ => Vec::new(),
    }
}

/// Match a single path segment against a pattern with `*` and `?`.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut star_t) = (None::<usize>, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// Collect `dir` and its subdirectories (symlinked dirs are not followed).
fn collect_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    out.push(dir.to_path_buf());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| entry.file_type().ok().filter(|kind| kind.is_dir()).map(|_| entry.path()))
        .collect();
    subdirs.sort();
    for subdir in subdirs {
        collect_dirs(&subdir, out);
    }
}

/// Expand a simple glob pattern (`*`, `?` per segment, `**` for any depth)
/// against existing files, relative to `base` unless the pattern is absolute.
fn expand_glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let (mut current, rest) = match pattern.strip_prefix('/') {
        Some(stripped) => (vec![PathBuf::from("/")], stripped),
        None => (vec![base.to_path_buf()], pattern),
    };
    for segment in rest.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        let mut next: Vec<PathBuf> = Vec::new();
        if segment == "**" {
            for dir in &current {
                collect_dirs(dir, &mut next);
            }
        } else if segment.contains('*') || segment.contains('?') {
            for dir in &current {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if entry.file_name().to_str().is_some_and(|name| wildcard_match(segment, name)) {
                        next.push(entry.path());
                    }
                }
            }
        } else {
            for dir in &current {
                next.push(dir.join(segment));
            }
        }
        next.sort();
        next.dedup();
        current = next;
        if current.is_empty() {
            break;
        }
    }
    current.retain(|path| path.is_file());
    current
}

/// Collect instruction file contents walking from the root down to `directory`.
/// Per directory, in order: `AGENTS.md`, `AGENTS.local.md`, `instructions.md`,
/// `INSTRUCTIONS.md`. Files named by the merged config's `instructions`
/// (a string or list of paths/globs, relative to `directory`) follow.
/// Contents are capped at 100KB per file and each file is included at most once.
pub fn instructions(directory: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in ancestor_chain(directory) {
        for name in ["AGENTS.md", "AGENTS.local.md", "instructions.md", "INSTRUCTIONS.md"] {
            push_instruction(&mut out, &mut seen, &dir.join(name));
        }
    }
    for pattern in config_instruction_patterns(directory) {
        if pattern.contains('*') || pattern.contains('?') {
            for path in expand_glob(Path::new(directory), &pattern) {
                push_instruction(&mut out, &mut seen, &path);
            }
        } else {
            let raw = Path::new(&pattern);
            let path = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                Path::new(directory).join(raw)
            };
            push_instruction(&mut out, &mut seen, &path);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_removes_comments_outside_strings() {
        let stripped = strip_jsonc("{\n// lead\n\"a\": 1, /* block\nspan */ \"b\": [2, 3]\n} // tail");
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["a"], serde_json::json!(1));
        assert_eq!(parsed["b"], serde_json::json!([2, 3]));
    }

    #[test]
    fn strip_jsonc_keeps_comment_markers_inside_strings() {
        let stripped = strip_jsonc(r#"{"url":"http://example.test/*keep*/","q":"a \" // keep"}"#);
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["url"], serde_json::json!("http://example.test/*keep*/"));
        assert_eq!(parsed["q"], serde_json::json!("a \" // keep"));
    }

    #[test]
    fn parse_frontmatter_reads_key_values_and_ignores_body() {
        let map = parse_frontmatter("---\ndescription: Reviews code: thoroughly\nmode: subagent\n---\n# Body\ndescription: ignored\n");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("description").map(String::as_str), Some("Reviews code: thoroughly"));
        assert_eq!(map.get("mode").map(String::as_str), Some("subagent"));
    }

    #[test]
    fn parse_frontmatter_strips_quotes_and_skips_comments_and_blanks() {
        let map = parse_frontmatter("---\n# comment\n\ndescription: \"Quoted value\"\nmode: 'primary'\nnot-a-pair\n---\nbody");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("description").map(String::as_str), Some("Quoted value"));
        assert_eq!(map.get("mode").map(String::as_str), Some("primary"));
    }

    #[test]
    fn parse_frontmatter_handles_crlf() {
        let map = parse_frontmatter("---\r\ndescription: hi\r\n---\r\nbody");
        assert_eq!(map.get("description").map(String::as_str), Some("hi"));
    }

    #[test]
    fn parse_frontmatter_requires_both_fences() {
        assert!(parse_frontmatter("description: x\n---\n").is_empty());
        assert!(parse_frontmatter("---\ndescription: x\nno closing fence\n").is_empty());
        assert!(parse_frontmatter("").is_empty());
    }

    fn temp_skills_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-skills-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_skill(root: &Path, dir: &str, text: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), text).unwrap();
    }

    #[test]
    fn discover_skills_reads_frontmatter_id_path_and_body() {
        let root = temp_skills_root("read");
        write_skill(&root, "demo", "---\nname: Demo Skill\ndescription: Demo skill\n---\nbody\n");
        write_skill(&root, "plain", "hello\n");
        let skills = discover_skills_in(&[root.clone()]);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(skills.len(), 2, "skills: {skills:?}");
        let demo = &skills[0];
        assert_eq!(demo["id"], json!("demo"));
        assert_eq!(demo["name"], json!("Demo Skill"));
        assert_eq!(demo["description"], json!("Demo skill"));
        assert!(demo["path"].as_str().is_some_and(|p| p.ends_with("demo/SKILL.md")), "path: {demo}");
        assert_eq!(demo["content"], json!("body\n"));
        let plain = &skills[1];
        assert_eq!(plain["id"], json!("plain"));
        assert_eq!(plain["name"], json!("plain"));
        assert_eq!(plain["description"], json!(""));
        assert_eq!(plain["content"], json!("hello\n"));
    }

    #[test]
    fn discover_skills_later_root_overrides_same_id() {
        let global = temp_skills_root("global");
        let project = temp_skills_root("project");
        write_skill(&global, "demo", "---\nname: Global\ndescription: global\n---\nglobal body\n");
        write_skill(&project, "demo", "---\nname: Project\ndescription: project\n---\nproject body\n");
        let skills = discover_skills_in(&[global.clone(), project.clone()]);
        let _ = std::fs::remove_dir_all(&global);
        let _ = std::fs::remove_dir_all(&project);
        assert_eq!(skills.len(), 1, "skills: {skills:?}");
        assert_eq!(skills[0]["name"], json!("Project"));
        assert_eq!(skills[0]["description"], json!("project"));
        assert_eq!(skills[0]["content"], json!("project body\n"));
        assert!(discover_skills_in(&[global.join("missing")]).is_empty());
    }

    #[test]
    fn global_config_path_names_an_opencode_config_file() {
        let path = global_config_path();
        assert_eq!(
            path.parent().and_then(Path::file_name).and_then(|name| name.to_str()),
            Some("opencode")
        );
        assert!(matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("opencode.jsonc" | "opencode.json")
        ));
    }
}

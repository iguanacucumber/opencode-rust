//! Port of upstream `packages/core/src/shell/parse.ts`: turns scanned shell
//! commands into permission resources, save prefixes, and directory targets.

use crate::shell_scan::{self, Dialect, ScanResult, ScannedCommand};
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub resource: String,
    pub save: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParseResult {
    pub commands: Vec<ParsedCommand>,
    pub directories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaqueError {
    pub reason: String,
}

impl OpaqueError {
    #[must_use]
    pub fn message(&self) -> String {
        format!("Portable shell scanner cannot analyze command: {}", self.reason)
    }
}

impl std::fmt::Display for OpaqueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartType {
    Word,
    CommandParameter,
}

#[derive(Debug, Clone)]
struct Part {
    part_type: PartType,
    text: String,
    raw: String,
    unquoted_tilde: bool,
}

const CWD: &[&str] = &["cd", "chdir", "popd", "pushd", "push-location", "set-location"];

fn shell_name(file: &str) -> String {
    let windows_like = {
        let bytes = file.as_bytes();
        (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            || file.contains('\\')
            || file.to_ascii_lowercase().ends_with(".exe")
    };
    let base = if windows_like {
        file.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(file)
    } else {
        file.rsplit('/').next().unwrap_or(file)
    };
    base.to_ascii_lowercase()
}

fn is_powershell_shell(shell: &str) -> bool {
    matches!(shell_name(shell).as_str(), "powershell" | "pwsh")
}

fn dialect_for_shell(shell: &str) -> Dialect {
    match shell_name(shell).as_str() {
        "bash" => Dialect::Bash,
        "zsh" => Dialect::Zsh,
        _ => Dialect::Posix,
    }
}

/// Local server home used when `home` is omitted (upstream `os.homedir()`).
#[must_use]
pub fn default_home() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .or_else(|| passwd_homes().get(&current_username()).cloned())
}

fn current_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
}

fn passwd_homes() -> &'static HashMap<String, String> {
    static HOMES: OnceLock<HashMap<String, String>> = OnceLock::new();
    HOMES.get_or_init(|| {
        let mut map = HashMap::new();
        if let Ok(content) = std::fs::read_to_string("/etc/passwd") {
            for line in content.lines() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let fields: Vec<&str> = line.split(':').collect();
                if fields.len() > 5 && !fields[0].is_empty() && !fields[5].is_empty() {
                    map.insert(fields[0].to_string(), fields[5].to_string());
                }
            }
        }
        map
    })
}

fn resolve_user_home(user: &str) -> Option<String> {
    let current = current_username();
    if !current.is_empty() && current == user {
        if let Some(home) = default_home() {
            return Some(home);
        }
    }
    passwd_homes().get(user).cloned()
}

fn posix_normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn posix_join(base: &str, relative: &str) -> String {
    if relative.is_empty() {
        return base.to_string();
    }
    if relative.starts_with('/') {
        return posix_normalize(relative);
    }
    if base.is_empty() {
        return posix_normalize(relative);
    }
    let combined = format!("{base}/{relative}");
    let normalized = posix_normalize(&combined);
    // Node path.join preserves a trailing slash for '.' / '..' segments in some
    // cases only when the normalized value ends with '/'; exactness for the
    // paths we emit is covered by parity tests.
    normalized
}

fn posix_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(idx) => path[..idx].to_string(),
        None => ".".to_string(),
    }
}

fn join_rules(base: &str, relative: &str) -> String {
    posix_join(base, relative)
}

fn expand_known_directory(value: &str, powershell: bool, cwd: &str, unquoted_tilde: bool, home: Option<&str>) -> Option<String> {
    if value.contains('$') || value.contains('`') || (powershell && value.starts_with('(')) {
        return None;
    }
    let resolved = value.replace('\0', "$");
    if resolved.starts_with('~') {
        match home {
            None => {
                return Some(if unquoted_tilde || powershell {
                    resolved
                } else {
                    format!("./{resolved}")
                });
            }
            Some(home) => {
                if resolved == "~" {
                    return Some(home.to_string());
                }
                if let Some(rest) = resolved.strip_prefix("~/") {
                    return Some(join_rules(home, rest));
                }
            }
        }
    }
    if unquoted_tilde {
        if resolved == "~+" {
            return Some(cwd.to_string());
        }
        if let Some(rest) = resolved.strip_prefix("~+/") {
            return Some(join_rules(cwd, rest));
        }
        if matches_tilde_arithmetic_shorthand(&resolved) {
            return None;
        }
        if let Some(user) = match_tilde_user(&resolved) {
            let user_home = resolve_user_home(user)?;
            let start = user.chars().count() + 2; // "~" + user
            let rest: String = resolved.chars().skip(start).collect();
            return Some(join_rules(&user_home, &rest));
        }
    }
    Some(resolved)
}

/// /^~(?:[-+](?:\d+)?|\d+)(?=$|\/)/
fn matches_tilde_arithmetic_shorthand(resolved: &str) -> bool {
    let cs: Vec<char> = resolved.chars().collect();
    if cs.first() != Some(&'~') {
        return false;
    }
    let mut i = 1;
    if i >= cs.len() {
        return false;
    }
    if matches!(cs[i], '-' | '+') {
        i += 1;
        while i < cs.len() && cs[i].is_ascii_digit() {
            i += 1;
        }
    } else if cs[i].is_ascii_digit() {
        while i < cs.len() && cs[i].is_ascii_digit() {
            i += 1;
        }
    } else {
        return false;
    }
    i == cs.len() || cs[i] == '/'
}

/// /^~([A-Za-z_][A-Za-z0-9._-]*)(?=$|\/)/
fn match_tilde_user(resolved: &str) -> Option<&str> {
    let cs: Vec<char> = resolved.chars().collect();
    if cs.first() != Some(&'~') || cs.len() < 2 {
        return None;
    }
    if !(cs[1].is_ascii_alphabetic() || cs[1] == '_') {
        return None;
    }
    let mut i = 2;
    while i < cs.len() && (cs[i].is_ascii_alphanumeric() || matches!(cs[i], '.' | '_' | '-')) {
        i += 1;
    }
    if i != cs.len() && cs[i] != '/' {
        return None;
    }
    // Return the user slice; indices are ASCII for this pattern.
    let end_byte = resolved.char_indices().nth(i).map(|(b, _)| b).unwrap_or(resolved.len());
    Some(&resolved[1..end_byte])
}

fn replace_pwd_case_insensitive(text: &str, cwd: &str) -> String {
    let cs: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '$' {
            // ${PWD}
            if i + 5 < cs.len()
                && cs[i + 1] == '{'
                && cs[i + 2].eq_ignore_ascii_case(&'P')
                && cs[i + 3].eq_ignore_ascii_case(&'W')
                && cs[i + 4].eq_ignore_ascii_case(&'D')
                && cs[i + 5] == '}'
            {
                out.push_str(cwd);
                i += 6;
                continue;
            }
            if i + 3 < cs.len()
                && cs[i + 1].eq_ignore_ascii_case(&'P')
                && cs[i + 2].eq_ignore_ascii_case(&'W')
                && cs[i + 3].eq_ignore_ascii_case(&'D')
            {
                let after = cs.get(i + 4).copied();
                if after.is_none() || after == Some('\\') || after == Some('/') {
                    out.push_str(cwd);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

fn starts_with_ignore_case(cs: &[char], at: usize, pat: &str) -> bool {
    let mut i = at;
    for pc in pat.chars() {
        let Some(&c) = cs.get(i) else {
            return false;
        };
        if c.to_ascii_lowercase() != pc.to_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    true
}

fn replace_braced_env(text: &str) -> String {
    let cs: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '$'
            && starts_with_ignore_case(&cs, i + 1, "{env:")
            && let Some(rel_end) = cs[i + 6..].iter().position(|&c| c == '}')
        {
            let key: String = cs[i + 6..i + 6 + rel_end].iter().collect();
            out.push_str(&std::env::var(&key).unwrap_or_default());
            i = i + 6 + rel_end + 1;
            continue;
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

fn replace_unbraced_env(text: &str) -> String {
    let cs: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '$' && starts_with_ignore_case(&cs, i + 1, "env:") {
            let start = i + 5;
            if cs.get(start).is_some_and(|c| c.is_ascii_alphabetic() || *c == '_') {
                let mut j = start + 1;
                while cs.get(j).is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_') {
                    j += 1;
                }
                let key: String = cs[start..j].iter().collect();
                out.push_str(&std::env::var(&key).unwrap_or_default());
                i = j;
                continue;
            }
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

fn replace_known_variables(text: &str, cwd: &str, shell: &str, home: &str) -> String {
    let cs: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '$' {
            let value_for = |name: &str| -> String {
                match name.to_ascii_uppercase().as_str() {
                    "HOME" => home.to_string(),
                    "PWD" => cwd.to_string(),
                    _ => posix_dirname(shell),
                }
            };
            // Braced ${HOME|PWD|PSHOME}
            if cs.get(i + 1) == Some(&'{') {
                if let Some(close) = cs.get(i + 2..).and_then(|s| s.iter().position(|&c| c == '}')) {
                    let name: String = cs[i + 2..i + 2 + close].iter().collect();
                    let upper = name.to_ascii_uppercase();
                    if matches!(upper.as_str(), "HOME" | "PWD" | "PSHOME") {
                        out.push_str(&value_for(&upper));
                        i = i + 2 + close + 1;
                        continue;
                    }
                }
            }
            // Bare HOME|PWD|PSHOME followed by end, /, or backslash
            let mut matched = None;
            for name in ["HOME", "PWD", "PSHOME"] {
                let n = name.chars().count();
                if starts_with_ignore_case(&cs, i + 1, name) {
                    let after = cs.get(i + 1 + n).copied();
                    if after.is_none() || after == Some('/') || after == Some('\\') {
                        matched = Some((name, n));
                        break;
                    }
                }
            }
            if let Some((name, n)) = matched {
                out.push_str(&value_for(name));
                i = i + 1 + n;
                continue;
            }
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

fn replace_env_variables(text: &str, cwd: &str, shell: &str, home: &str) -> String {
    let text = replace_braced_env(text);
    let text = replace_unbraced_env(&text);
    replace_known_variables(&text, cwd, shell, home)
}

fn directory_argument(value: &str, powershell: bool, cwd: &str, shell: &str, unquoted_tilde: bool, home: Option<&str>) -> Option<String> {
    if !powershell {
        return expand_known_directory(value, false, cwd, unquoted_tilde, home);
    }
    let vcs: Vec<char> = value.chars().collect();
    let text: String = if !vcs.is_empty() && (vcs[0] == '"' || vcs[0] == '\'') && vcs.last() == Some(&vcs[0]) && vcs.len() >= 2 {
        vcs[1..vcs.len() - 1].iter().collect()
    } else if vcs.len() == 1 && (vcs[0] == '"' || vcs[0] == '\'') {
        String::new()
    } else {
        value.to_string()
    };
    match home {
        None => {
            let replaced = replace_pwd_case_insensitive(&text, cwd);
            expand_known_directory(&replaced, true, cwd, false, None)
        }
        Some(home) => {
            let replaced = replace_env_variables(&text, cwd, shell, home);
            expand_known_directory(&replaced, true, cwd, false, Some(home))
        }
    }
}

fn powershell_literal_flag(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let stripped = lower.strip_suffix(':').unwrap_or(&lower);
    if !stripped.starts_with('-') {
        return false;
    }
    let name = &stripped[1..];
    if name == "lp" {
        return true;
    }
    let literalpath = "literalpath";
    if !name.is_empty() && literalpath.starts_with(name) && name.starts_with('l') {
        return true;
    }
    let pspath = "pspath";
    name.starts_with("psp") && pspath.starts_with(name)
}

fn powershell_stack_flag(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let stripped = lower.strip_suffix(':').unwrap_or(&lower);
    if !stripped.starts_with('-') {
        return false;
    }
    let name = &stripped[1..];
    matches!(name, "st" | "stack" | "stackn" | "stackna" | "stacknam" | "stackname")
}

fn powershell_path_flag(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let stripped = lower.strip_suffix(':').unwrap_or(&lower);
    matches!(stripped, "-p" | "-pa" | "-pat" | "-path")
}

fn has_powershell_dot_wildcard(raw: &str) -> bool {
    struct State {
        segment_started: bool,
        segment_leading_dot: bool,
        segment_glob: bool,
        has_quote_escape: bool,
        has_unquoted_glob: bool,
    }
    impl State {
        fn record_char(&mut self, ch: char, unquoted_glob: bool) -> bool {
            if unquoted_glob {
                self.has_unquoted_glob = true;
            }
            if self.has_quote_escape && self.has_unquoted_glob {
                return true;
            }
            if ch == '/' || ch == '\\' {
                self.segment_started = false;
                self.segment_leading_dot = false;
                self.segment_glob = false;
                return false;
            }
            if !self.segment_started {
                self.segment_started = true;
                self.segment_leading_dot = ch == '.';
            }
            if unquoted_glob {
                self.segment_glob = true;
            }
            self.segment_leading_dot && self.segment_glob
        }
    }
    let cs: Vec<char> = raw.chars().collect();
    let mut st = State {
        segment_started: false,
        segment_leading_dot: false,
        segment_glob: false,
        has_quote_escape: false,
        has_unquoted_glob: false,
    };
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < cs.len() {
        let ch = cs[index];
        let next = cs.get(index + 1).copied().unwrap_or('\0');
        if quote == Some('\'') {
            if ch == '\'' && next == '\'' {
                index += 1;
                if st.record_char('\'', false) {
                    return true;
                }
                index += 1;
                continue;
            }
            if ch == '\'' {
                quote = None;
                index += 1;
                continue;
            }
            if st.record_char(ch, false) {
                return true;
            }
            index += 1;
            continue;
        }
        if quote == Some('"') {
            if ch == '`' {
                st.has_quote_escape = true;
                if st.has_unquoted_glob {
                    return true;
                }
                index += 2;
                continue;
            }
            if ch == '"' && next == '"' {
                index += 1;
                if st.record_char('"', false) {
                    return true;
                }
                index += 1;
                continue;
            }
            if ch == '"' {
                quote = None;
                index += 1;
                continue;
            }
            if st.record_char(ch, false) {
                return true;
            }
            index += 1;
            continue;
        }
        if ch == '`' {
            index += 1;
            if st.record_char(next, false) {
                return true;
            }
            index += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            index += 1;
            continue;
        }
        if st.record_char(ch, ch == '*' || ch == '?' || ch == '[') {
            return true;
        }
        index += 1;
    }
    false
}

fn is_static_bash_word(raw: &str) -> bool {
    struct State {
        segment_started: bool,
        segment_leading_dot: bool,
        segment_glob: bool,
        has_ansi_escape: bool,
        has_unquoted_glob: bool,
    }
    impl State {
        fn record_char(&mut self, ch: char, unquoted_glob: bool) -> bool {
            if unquoted_glob {
                self.has_unquoted_glob = true;
            }
            if self.has_ansi_escape && self.has_unquoted_glob {
                return false;
            }
            if ch == '/' {
                self.segment_started = false;
                self.segment_leading_dot = false;
                self.segment_glob = false;
                return true;
            }
            if !self.segment_started {
                self.segment_started = true;
                self.segment_leading_dot = ch == '.';
            }
            if unquoted_glob {
                self.segment_glob = true;
            }
            !(self.segment_leading_dot && self.segment_glob)
        }
    }
    fn dollar_expansion_follows(cs: &[char], index: usize) -> bool {
        // `$` followed by [A-Za-z_0-9@*#?$!({[-] or "\\\n"
        let next = cs.get(index + 1).copied().unwrap_or('\0');
        if "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_0123456789@*#?$!({[-".contains(next) {
            return true;
        }
        cs.get(index + 1) == Some(&'\\') && cs.get(index + 2) == Some(&'\n')
    }
    let cs: Vec<char> = raw.chars().collect();
    let mut st = State {
        segment_started: false,
        segment_leading_dot: false,
        segment_glob: false,
        has_ansi_escape: false,
        has_unquoted_glob: false,
    };
    let mut quote: Option<&'static str> = None;
    let mut braces: Vec<bool> = Vec::new();
    let mut index = 0usize;
    while index < cs.len() {
        let ch = cs[index];
        let next = cs.get(index + 1).copied().unwrap_or('\0');
        if quote == Some("'") {
            if ch == '\'' {
                quote = None;
                index += 1;
                continue;
            }
            if !st.record_char(ch, false) {
                return false;
            }
            index += 1;
            continue;
        }
        if quote == Some("$'") {
            if ch == '\\' {
                st.has_ansi_escape = true;
                if st.has_unquoted_glob {
                    return false;
                }
                index += 2;
                continue;
            }
            if ch == '\'' {
                quote = None;
                index += 1;
                continue;
            }
            if !st.record_char(ch, false) {
                return false;
            }
            index += 1;
            continue;
        }
        if quote == Some("\"") {
            if ch == '\\' && "$`\"\\\n".contains(next) {
                index += 1;
                if next != '\n' && !st.record_char(next, false) {
                    return false;
                }
                index += 1;
                continue;
            }
            if ch == '"' {
                quote = None;
                index += 1;
                continue;
            }
            if ch == '`'
                || (ch == '$'
                    && ("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_0123456789@*#?$!({[-".contains(next)
                        || (cs.get(index + 1) == Some(&'\\') && cs.get(index + 2) == Some(&'\n'))))
            {
                return false;
            }
            if !st.record_char(ch, false) {
                return false;
            }
            index += 1;
            continue;
        }
        if ch == '\\' {
            index += 1;
            if next != '\n' && !st.record_char(next, false) {
                return false;
            }
            index += 1;
            continue;
        }
        if ch == '\'' {
            quote = Some("'");
            index += 1;
            continue;
        }
        if ch == '"' {
            quote = Some("\"");
            index += 1;
            continue;
        }
        if ch == '$' && next == '\'' {
            quote = Some("$'");
            index += 2;
            continue;
        }
        if ch == '$' && next == '"' {
            quote = Some("\"");
            index += 2;
            continue;
        }
        if ch == '`' || ((ch == '<' || ch == '>' || ch == '=') && next == '(') || (ch == '$' && dollar_expansion_follows(&cs, index)) {
            return false;
        }
        if ch == '{' {
            braces.push(false);
            if !st.record_char(ch, false) {
                return false;
            }
            index += 1;
            continue;
        }
        if !braces.is_empty() && (ch == ',' || (ch == '.' && next == '.')) {
            if let Some(last) = braces.last_mut() {
                *last = true;
            }
        }
        if ch == '}' && !braces.is_empty() {
            if braces.pop() == Some(true) {
                return false;
            }
            if !st.record_char(ch, false) {
                return false;
            }
            index += 1;
            continue;
        }
        if !st.record_char(ch, ch == '*' || ch == '?' || ch == '[') {
            return false;
        }
        index += 1;
    }
    quote.is_none()
}

struct DirectoryArgs {
    directories: Vec<String>,
    complete: bool,
}

fn directory_args(command: &[Part], powershell: bool, cwd: &str, shell: &str, home: Option<&str>) -> DirectoryArgs {
    let head = command.first().map(|p| p.text.to_ascii_lowercase()).unwrap_or_default();
    if head == "popd" || head == "pop-location" {
        return DirectoryArgs {
            directories: Vec::new(),
            complete: false,
        };
    }
    if !powershell {
        let mut end_of_options = false;
        let operands: Vec<&Part> = command
            .iter()
            .skip(1)
            .filter(|part| {
                if end_of_options {
                    return true;
                }
                if part.text == "--" {
                    end_of_options = true;
                    return false;
                }
                if part.text == "-" {
                    return true;
                }
                !part.text.starts_with('-')
            })
            .collect();
        if operands.is_empty() {
            return DirectoryArgs {
                directories: Vec::new(),
                complete: false,
            };
        }
        let mut directories = Vec::new();
        for part in &operands {
            let resolved = if part.text == "-" {
                None
            } else {
                directory_argument(&part.text, false, cwd, shell, part.unquoted_tilde, home)
            };
            if let Some(value) = resolved {
                directories.push(value);
            }
        }
        let complete = directories.len() == operands.len();
        return DirectoryArgs { directories, complete };
    }
    let mut directories = Vec::new();
    let mut path_flag = false;
    let mut literal_flag = false;
    let mut end_of_parameters = false;
    let mut saw_operand = false;
    let mut complete = true;
    for part in command.iter().skip(1) {
        if !end_of_parameters && part.text == "--" {
            end_of_parameters = true;
            continue;
        }
        if path_flag {
            saw_operand = true;
            let value = if !literal_flag && (has_powershell_dot_wildcard(&part.raw) || part.text == "-" || part.text == "+") {
                None
            } else {
                directory_argument(&part.text, true, cwd, shell, false, home)
            };
            match value {
                Some(v) if !v.is_empty() => directories.push(v),
                _ => complete = false,
            }
            path_flag = false;
            literal_flag = false;
            continue;
        }
        if !end_of_parameters && part.part_type == PartType::CommandParameter {
            if powershell_stack_flag(&part.text) {
                complete = false;
                return DirectoryArgs { directories, complete };
            }
            literal_flag = powershell_literal_flag(&part.text);
            path_flag = literal_flag || powershell_path_flag(&part.text);
            continue;
        }
        saw_operand = true;
        let value = if has_powershell_dot_wildcard(&part.raw) || (!end_of_parameters && (part.raw == "-" || part.raw == "+")) {
            None
        } else {
            directory_argument(&part.text, true, cwd, shell, false, home)
        };
        match value {
            Some(v) if !v.is_empty() => directories.push(v),
            _ => complete = false,
        }
    }
    DirectoryArgs {
        directories,
        complete: saw_operand && complete,
    }
}

fn unwrap_directory_command<'a>(raw_words: &[String], parts: &'a [Part], powershell: bool) -> Option<&'a [Part]> {
    let head = if powershell {
        raw_words.first().map(|w| w.to_ascii_lowercase()).unwrap_or_default()
    } else {
        raw_words.first().cloned().unwrap_or_default()
    };
    if CWD.contains(&head.as_str()) {
        return Some(parts);
    }
    if powershell {
        return None;
    }
    let mut index = 0usize;
    while raw_words.get(index).map(String::as_str) == Some("builtin") || raw_words.get(index).map(String::as_str) == Some("command") {
        let wrapper = raw_words[index].clone();
        index += 1;
        while raw_words.get(index).is_some_and(|w| w.starts_with('-')) {
            let flag = raw_words[index].clone();
            index += 1;
            if flag == "--" {
                break;
            }
            if wrapper == "command" && command_v_flag(&flag) {
                return None;
            }
        }
    }
    if index > 0 && raw_words.get(index).is_some_and(|w| CWD.contains(&w.as_str())) {
        Some(&parts[index.min(parts.len())..])
    } else {
        None
    }
}

/// /^-[p]*[vV]/
fn command_v_flag(flag: &str) -> bool {
    let cs: Vec<char> = flag.chars().collect();
    if cs.first() != Some(&'-') {
        return false;
    }
    let mut i = 1;
    while i < cs.len() && cs[i] == 'p' {
        i += 1;
    }
    matches!(cs.get(i), Some('v' | 'V'))
}

/// /^-[A-Za-z_?][\w?-]*(?::|$)/
fn powershell_command_parameter(raw: &str) -> bool {
    let cs: Vec<char> = raw.chars().collect();
    if cs.first() != Some(&'-') || cs.len() < 2 {
        return false;
    }
    if !(cs[1].is_ascii_alphabetic() || cs[1] == '_' || cs[1] == '?') {
        return false;
    }
    let mut i = 2;
    while i < cs.len() && (cs[i].is_ascii_alphanumeric() || matches!(cs[i], '_' | '?' | '-')) {
        i += 1;
    }
    i == cs.len() || cs[i] == ':'
}

fn prefix(tokens: &[String]) -> Vec<String> {
    const TWO_WORD: &[&str] = &[
        "bazel",
        "brew",
        "bun",
        "cargo",
        "cdk",
        "cf",
        "cmake",
        "composer",
        "consul",
        "crictl",
        "deno",
        "docker",
        "eksctl",
        "firebase",
        "flyctl",
        "git",
        "go",
        "gradle",
        "helm",
        "heroku",
        "hugo",
        "ip",
        "kind",
        "kubectl",
        "kustomize",
        "make",
        "mc",
        "minikube",
        "mongosh",
        "mysql",
        "mvn",
        "ng",
        "npm",
        "npx",
        "nvm",
        "nx",
        "openssl",
        "pip",
        "pipenv",
        "pnpm",
        "poetry",
        "podman",
        "psql",
        "pulumi",
        "python",
        "pyenv",
        "rake",
        "rbenv",
        "redis-cli",
        "rustup",
        "serverless",
        "skaffold",
        "sls",
        "sst",
        "swift",
        "systemctl",
        "terraform",
        "tmux",
        "turbo",
        "ufw",
        "vault",
        "vercel",
        "volta",
        "wp",
        "yarn",
    ];
    const THREE_WORD: &[&str] = &["aws", "az", "doctl", "gcloud", "gh", "sfdx"];
    const THREE_PAIR: &[&str] = &[
        "bun run",
        "bun x",
        "cargo add",
        "cargo run",
        "consul kv",
        "deno task",
        "docker builder",
        "docker compose",
        "docker container",
        "docker image",
        "docker network",
        "docker volume",
        "eksctl create",
        "git config",
        "git remote",
        "git stash",
        "ip addr",
        "ip link",
        "ip netns",
        "ip route",
        "kind create",
        "kubectl kustomize",
        "kubectl rollout",
        "mc admin",
        "npm exec",
        "npm init",
        "npm run",
        "npm view",
        "openssl req",
        "openssl x509",
        "pnpm dlx",
        "pnpm exec",
        "pnpm run",
        "podman container",
        "podman image",
        "pulumi stack",
        "terraform workspace",
        "vault auth",
        "vault kv",
        "yarn dlx",
        "yarn run",
    ];
    let head = tokens.first().cloned().unwrap_or_default();
    if tokens.len() > 1 {
        let pair = format!("{head} {}", tokens[1]);
        if THREE_PAIR.contains(&pair.as_str()) {
            return tokens.iter().take(3).cloned().collect();
        }
    }
    if THREE_WORD.contains(&head.as_str()) {
        return tokens.iter().take(3).cloned().collect();
    }
    if TWO_WORD.contains(&head.as_str()) {
        return tokens.iter().take(2).cloned().collect();
    }
    tokens.iter().take(1).cloned().collect()
}

fn slice_chars(value: &str, start: usize, end: usize) -> String {
    let cs: Vec<char> = value.chars().collect();
    let s = start.min(cs.len());
    let e = end.min(cs.len()).max(s);
    cs[s..e].iter().collect()
}

fn char_at(value: &str, index: usize) -> Option<char> {
    value.chars().nth(index)
}

fn powershell_save(item: &ScannedCommand, selected_len: usize, conventional: &str) -> String {
    let Some(word_ends) = &item.word_ends else {
        return conventional.to_string();
    };
    if selected_len == 0 {
        return conventional.to_string();
    }
    let Some(&end) = word_ends.get(selected_len - 1) else {
        return conventional.to_string();
    };
    if crate::permission_policy::wildcard_match(&item.resource, conventional, false) {
        return conventional.to_string();
    }
    if char_at(&item.resource, end) == Some('(') {
        return format!("{}(*", slice_chars(&item.resource, 0, end));
    }
    let resource_chars: Vec<char> = item.resource.chars().collect();
    let boundary = word_ends
        .iter()
        .copied()
        .find(|&value| value >= end && (value >= resource_chars.len() || resource_chars.get(value).is_some_and(|c| c.is_whitespace())))
        .unwrap_or(end);
    let tail: String = resource_chars.iter().skip(boundary).collect();
    // /^\s+(?:`(?:\r\n|\r|\n)\s*)?/
    let tcs: Vec<char> = tail.chars().collect();
    let mut sep_len = 0usize;
    while sep_len < tcs.len() && tcs[sep_len].is_whitespace() {
        sep_len += 1;
    }
    if sep_len > 0 && tcs.get(sep_len) == Some(&'`') {
        let mut j = sep_len + 1;
        if tcs.get(j) == Some(&'\r') && tcs.get(j + 1) == Some(&'\n') {
            j += 2;
        } else if matches!(tcs.get(j), Some('\r' | '\n')) {
            j += 1;
        } else {
            j = sep_len;
        }
        if j > sep_len {
            while j < tcs.len() && tcs[j].is_whitespace() {
                j += 1;
            }
            sep_len = j;
        }
    }
    let separator: String = if sep_len > 0 {
        tcs[..sep_len].iter().collect()
    } else {
        " ".to_string()
    };
    format!("{}{}*", slice_chars(&item.resource, 0, boundary), separator)
}

pub fn scan(command: &str, shell: &str, cwd: &str, home: Option<&str>) -> Result<ParseResult, OpaqueError> {
    let powershell = is_powershell_shell(shell);
    let scanned = if powershell {
        shell_scan::scan_powershell(command)
    } else {
        shell_scan::scan(command, dialect_for_shell(shell))
    };
    let items = match scanned {
        ScanResult::Opaque(reason) => return Err(OpaqueError { reason }),
        ScanResult::Scanned(items) => items,
    };
    let mut output = ParseResult::default();
    for item in items {
        if item.declaration {
            continue;
        }
        if let Some(prefix_end) = item.redirect_prefix_end {
            let head = slice_chars(&item.resource, 0, prefix_end);
            let next = char_at(&item.resource, prefix_end);
            let separator = if matches!(next, Some('\t' | '\n')) {
                next.unwrap().to_string()
            } else {
                " ".to_string()
            };
            output.commands.push(ParsedCommand {
                resource: item.resource.clone(),
                save: format!("{head}{separator}*"),
            });
            continue;
        }
        let words: Vec<String> = match item.redirect_word_count {
            Some(count) => item.raw_words.iter().take(count).cloned().collect(),
            None => item.raw_words.clone(),
        };
        if powershell
            && item.statement_head
            && words.first().is_some_and(|w| {
                let lower = w.to_ascii_lowercase();
                lower.starts_with("foreach") && (lower.chars().count() == 7 || char_at(&lower, 7) == Some('-'))
            })
            && words.len() > 1
            && words.iter().skip(1).all(|w| w.starts_with('{'))
        {
            continue;
        }
        let parts: Vec<Part> = if powershell {
            let mut out = Vec::new();
            for (index, raw) in words.iter().enumerate() {
                let decoded = item.words.get(index).map(String::as_str).unwrap_or(raw.as_str());
                let text = if !raw.contains("`$") && (raw.contains('\'') || raw.contains('"') || raw.contains('`')) {
                    decoded.to_string()
                } else {
                    raw.replace("`$", "\0")
                };
                if !powershell_command_parameter(raw) {
                    out.push(Part {
                        part_type: PartType::Word,
                        text,
                        raw: raw.clone(),
                        unquoted_tilde: false,
                    });
                    continue;
                }
                if let Some(cidx) = text.chars().position(|c| c == ':') {
                    let text_slice: Vec<char> = text.chars().collect();
                    let raw_slice: Vec<char> = raw.chars().collect();
                    let raw_colon_idx = raw.chars().position(|c| c == ':');
                    let has_more = cidx + 1 < text_slice.len();
                    if has_more {
                        out.push(Part {
                            part_type: PartType::CommandParameter,
                            text: text_slice[..cidx].iter().collect(),
                            raw: match raw_colon_idx {
                                Some(rc) => raw_slice[..rc].iter().collect(),
                                None => raw.clone(),
                            },
                            unquoted_tilde: false,
                        });
                        out.push(Part {
                            part_type: PartType::Word,
                            text: text_slice[cidx + 1..].iter().collect(),
                            raw: match raw_colon_idx {
                                Some(rc) => raw_slice[rc + 1..].iter().collect(),
                                None => raw.clone(),
                            },
                            unquoted_tilde: false,
                        });
                    } else {
                        out.push(Part {
                            part_type: PartType::CommandParameter,
                            text: text_slice[..cidx].iter().collect(),
                            raw: raw.clone(),
                            unquoted_tilde: false,
                        });
                    }
                    continue;
                }
                out.push(Part {
                    part_type: PartType::CommandParameter,
                    text,
                    raw: raw.clone(),
                    unquoted_tilde: false,
                });
            }
            out
        } else {
            item.raw_words
                .iter()
                .enumerate()
                .map(|(index, raw)| {
                    let word = item.words.get(index).cloned().unwrap_or_else(|| raw.clone());
                    let text = if is_static_bash_word(raw) {
                        word.replace('$', "\0")
                    } else {
                        "$".to_string()
                    };
                    Part {
                        part_type: PartType::Word,
                        text,
                        raw: raw.clone(),
                        unquoted_tilde: raw.starts_with('~'),
                    }
                })
                .collect()
        };
        let directory_words: &[String] = if powershell { &words } else { &item.raw_words };
        if let Some(directory_command) = unwrap_directory_command(directory_words, &parts, powershell) {
            let is_full = std::ptr::eq(directory_command, parts.as_slice());
            let resolved = directory_args(directory_command, powershell, cwd, shell, home);
            output.directories.extend(resolved.directories);
            if is_full && resolved.complete {
                continue;
            }
        }
        let selected = prefix(&words);
        let conventional = format!("{} *", selected.join(" "));
        let save = if powershell {
            powershell_save(&item, selected.len(), &conventional)
        } else {
            conventional
        };
        output.commands.push(ParsedCommand {
            resource: item.resource,
            save,
        });
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// Shell permission request derivation (upstream shell/permissions.ts)
// ---------------------------------------------------------------------------

/// One permission request derived from a shell command. `save: None` models
/// upstream's `undefined` (no "always" pattern, e.g. opaque commands or
/// one-time automation approvals).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellPermissionRequest {
    pub action: String,
    pub resources: Vec<String>,
    pub save: Option<Vec<String>>,
    /// Scanner reason for an unanalyzable command (`shell` request metadata).
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellPermissionOutcome {
    Requests(Vec<ShellPermissionRequest>),
    Opaque { reason: String },
}

/// Upstream `ShellPermissions.UnverifiableError.message`.
#[must_use]
pub fn unverifiable_message(reason: &str) -> String {
    format!(
        "Portable shell scanner cannot analyze command: {reason}. A shell deny rule is configured and the command cannot be checked against it; rewrite it without eval or other dynamic execution."
    )
}

fn is_within(root: &str, path: &str) -> bool {
    if root == "/" {
        return path.starts_with('/');
    }
    let root = root.trim_end_matches('/');
    path == root || path.starts_with(&format!("{root}/"))
}

fn dir_glob(directory: &str) -> String {
    if directory == "/" {
        "/*".to_string()
    } else {
        format!("{directory}/*")
    }
}

fn project_save_root(directory: &str) -> String {
    // Upstream `Project.root` searches upward for a project marker; a `.git`
    // directory or file at or above the directory is the closest match.
    let mut cursor = std::path::Path::new(directory).to_path_buf();
    loop {
        if cursor.join(".git").exists() {
            return posix_normalize(&cursor.to_string_lossy());
        }
        match cursor.parent() {
            Some(parent) if parent != cursor.as_path() => cursor = parent.to_path_buf(),
            _ => break,
        }
    }
    posix_normalize(directory)
}

fn absolute_for(base: &str, value: &str) -> String {
    let value = value.replace('\\', "/");
    if value.starts_with('/') {
        posix_normalize(&value)
    } else {
        let base = base.replace('\\', "/");
        posix_normalize(&format!("{base}/{value}"))
    }
}

/// Resolve the effective shell working directory from a session directory and
/// optional `workdir`/`cwd` tool argument (upstream `FileAccess.resolve`).
#[must_use]
pub fn resolve_shell_cwd(session_cwd: &str, workdir: Option<&str>) -> String {
    let base = absolute_for("/", session_cwd);
    match workdir {
        Some(value) if !value.is_empty() => {
            let expanded = if value == "~" {
                default_home().unwrap_or_else(|| value.to_string())
            } else if let Some(rest) = value.strip_prefix("~/") {
                match default_home() {
                    Some(home) => format!("{home}/{rest}"),
                    None => value.to_string(),
                }
            } else {
                value.to_string()
            };
            absolute_for(&base, &expanded)
        }
        _ => base,
    }
}

struct ExternalTarget {
    resource: String,
    save: String,
}

fn external_boundary(directory: &str) -> ExternalTarget {
    let directory = posix_normalize(&directory.replace('\\', "/"));
    let resource = dir_glob(&directory);
    let root = project_save_root(&directory);
    let save = if root == directory { resource.clone() } else { dir_glob(&root) };
    ExternalTarget { resource, save }
}

/// Derive the permission requests for one shell call, mirroring upstream
/// `ShellPermissions.requests`: parse in the selected shell dialect, resolve
/// directory operands relative to the target cwd, emit one
/// `external_directory` request for every target outside the session
/// workspace (deduplicated by resource), then the `shell` request with the
/// scanner's per-command resources/saves (or the whole command for `once`).
///
/// `target` is the command's absolute working directory (already resolved
/// through [`resolve_shell_cwd`]); `session_cwd` is the session location
/// directory and `project_root` an optional additional internal boundary.
#[must_use]
pub fn permission_requests(
    command: &str,
    program: &str,
    target: &str,
    session_cwd: &str,
    project_root: Option<&str>,
    once: bool,
) -> ShellPermissionOutcome {
    let target = absolute_for("/", target);
    let session_cwd = absolute_for("/", session_cwd);
    let home = default_home();
    let parsed = match scan(command, program, &target, home.as_deref()) {
        Ok(parsed) => parsed,
        Err(error) => return ShellPermissionOutcome::Opaque { reason: error.reason },
    };
    let project_root = project_root.map(|root| absolute_for("/", root));
    let internal = |path: &str| -> bool {
        is_within(&session_cwd, path) || project_root.as_deref().is_some_and(|root| root != "/" && is_within(root, path))
    };
    let mut externals: Vec<ExternalTarget> = Vec::new();
    let mut push_external = |path: &str| {
        if internal(path) {
            return;
        }
        let boundary = external_boundary(path);
        if !externals.iter().any(|existing| existing.resource == boundary.resource) {
            externals.push(boundary);
        }
    };
    // The target itself carries an external boundary when the shell's cwd is
    // outside the session workspace (e.g. an external `workdir`).
    push_external(&target);
    for directory in &parsed.directories {
        let resolved = absolute_for(&target, directory);
        push_external(&resolved);
    }
    let mut requests: Vec<ShellPermissionRequest> = Vec::new();
    if !externals.is_empty() {
        let resources = externals.iter().map(|item| item.resource.clone()).collect();
        let save = if once {
            None
        } else {
            Some(externals.iter().map(|item| item.save.clone()).collect())
        };
        requests.push(ShellPermissionRequest {
            action: "external_directory".to_string(),
            resources,
            save,
            reason: None,
        });
    }
    if !parsed.commands.is_empty() || once {
        let resources = if parsed.commands.is_empty() {
            vec![command.to_string()]
        } else {
            parsed.commands.iter().map(|item| item.resource.clone()).collect()
        };
        let save = if once {
            None
        } else {
            Some(parsed.commands.iter().map(|item| item.save.clone()).collect())
        };
        requests.push(ShellPermissionRequest {
            action: "shell".to_string(),
            resources,
            save,
            reason: None,
        });
    }
    ShellPermissionOutcome::Requests(requests)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_bash(command: &str) -> Result<ParseResult, OpaqueError> {
        scan(command, "/bin/bash", "/workspace", Some("/home/testuser"))
    }

    fn commands(result: &ParseResult) -> Vec<(&str, &str)> {
        result
            .commands
            .iter()
            .map(|item| (item.resource.as_str(), item.save.as_str()))
            .collect()
    }

    #[test]
    fn scans_lists_prefixes_redirects_and_declarations() {
        let result = scan_bash("git status && npm run test -- --watch").expect("parsed");
        assert_eq!(
            commands(&result),
            vec![("git status", "git status *"), ("npm run test -- --watch", "npm run test *")]
        );
        assert!(result.directories.is_empty());

        let heredoc = scan_bash("cat <<'EOF'\nstatic body\nEOF").expect("heredoc");
        assert_eq!(commands(&heredoc), vec![("cat <<'EOF'\nstatic body\nEOF", "cat *")]);

        let redirects = scan_bash("printf ok && git status > output").expect("redirects");
        assert_eq!(
            commands(&redirects),
            vec![("printf ok", "printf *"), ("git status > output", "git status *")]
        );

        let commandless = scan_bash("FOO=bar > output; printf done").expect("commandless");
        assert_eq!(
            commands(&commandless),
            vec![("FOO=bar > output", "FOO=bar > *"), ("printf done", "printf *")]
        );

        let declarations = scan_bash("export X=$(printf hello); printf %s \"$X\" > marker").expect("decl");
        assert_eq!(
            commands(&declarations),
            vec![("printf hello", "printf *"), ("printf %s \"$X\" > marker", "printf *"),]
        );

        let zsh = scan(
            ">> ~/.zshrc <<< 'x'; export -p > ~/.bashrc",
            "/bin/zsh",
            "/workspace",
            Some("/home/testuser"),
        )
        .expect("zsh redirects");
        assert_eq!(
            commands(&zsh),
            vec![(">> ~/.zshrc <<< 'x'", ">> *"), ("export -p > ~/.bashrc", "export *"),]
        );
    }

    #[test]
    fn reports_upstream_opaque_reasons() {
        assert_eq!(
            scan_bash("alias p=true; printf hello > marker").unwrap_err().reason,
            "dynamic-execution"
        );
        assert_eq!(scan_bash("echo \"unterminated").unwrap_err().reason, "unterminated-quote");
        assert_eq!(scan_bash("printf done &&").unwrap_err().reason, "invalid-structure");
        assert_eq!(scan_bash("cat >").unwrap_err().reason, "invalid-redirect");
        assert_eq!(scan_bash("echo \\").unwrap_err().reason, "unterminated-escape");
        assert_eq!(
            scan("Write-Output \"unterminated", "pwsh", "/workspace", Some("/home/testuser"))
                .unwrap_err()
                .message(),
            "Portable shell scanner cannot analyze command: unterminated-quote"
        );
        assert_eq!(
            scan("git 12>bar", "pwsh", "/workspace", Some("/home/testuser")).unwrap_err().reason,
            "invalid-redirect"
        );
        assert_eq!(
            scan("Write-Output `", "pwsh", "/workspace", Some("/home/testuser"))
                .unwrap_err()
                .reason,
            "unterminated-escape"
        );
    }

    #[test]
    fn extracts_bash_and_powershell_directory_targets() {
        let result = scan_bash("cd 'src dir' && git status").expect("cd");
        assert_eq!(commands(&result), vec![("git status", "git status *")]);
        assert_eq!(result.directories, vec!["src dir"]);

        let home = scan("cd ~/src", "/bin/bash", "/workspace", Some("/home/testuser")).expect("home");
        assert_eq!(home.directories, vec!["/home/testuser/src"]);

        let tilde_forms = scan(
            "cd ~+/../outside && cd ~- && cd ~+1 && cd ~0",
            "/bin/bash",
            "/workspace",
            Some("/home/testuser"),
        )
        .expect("tilde");
        assert_eq!(tilde_forms.directories, vec!["/outside"]);
        assert_eq!(
            commands(&tilde_forms),
            vec![("cd ~-", "cd *"), ("cd ~+1", "cd *"), ("cd ~0", "cd *")]
        );

        let unknown = scan("cd ~/src && cd '~'", "sh", "/workspace", None).expect("unknown home");
        assert_eq!(unknown.directories, vec!["~/src", "./~"]);

        let power = scan(
            "Set-Location -LiteralPath '..\\outside'; Get-ChildItem",
            "pwsh",
            "C:\\workspace",
            Some("/home/testuser"),
        )
        .expect("pwsh dir");
        assert_eq!(power.directories, vec!["..\\outside"]);

        let automatic = scan(
            "Set-Location \"$PWD/src\"; Set-Location $PSHOME",
            "/usr/local/bin/pwsh",
            "/workspace",
            Some("/home/testuser"),
        )
        .expect("ps vars");
        assert_eq!(automatic.directories, vec!["/workspace/src", "/usr/local/bin"]);

        let inline = scan(
            "Set-Location -LITERALPATH:C:\\outside; Set-Location -Path -- -/../../outside2; Set-Location '-outside'",
            "pwsh",
            "/workspace",
            Some("/home/testuser"),
        )
        .expect("inline flags");
        assert_eq!(inline.directories, vec!["C:\\outside", "-/../../outside2", "-outside"]);
    }

    #[test]
    fn scans_powershell_resources_and_prefixes() {
        let result = scan(
            "Get-ChildItem; Write-Output 'done'",
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            "C:\\workspace",
            Some("/home/testuser"),
        )
        .expect("pwsh");
        assert_eq!(
            commands(&result),
            vec![("Get-ChildItem", "Get-ChildItem *"), ("Write-Output 'done'", "Write-Output *"),]
        );

        let methods = scan(
            "[IO.File]::Delete(\"C:\\\\victim\"); $proc.Kill(); \"x\" >> ~/.bashrc",
            "pwsh",
            "C:\\workspace",
            Some("/home/testuser"),
        )
        .expect("methods");
        assert_eq!(
            commands(&methods),
            vec![
                ("[IO.File]::Delete(\"C:\\\\victim\")", "[IO.File]::Delete(*"),
                ("$proc.Kill()", "$proc.Kill(*"),
                ("\"x\" >> ~/.bashrc", "\"x\" *"),
            ]
        );

        let invocation = scan("& $Command value", "pwsh", "/workspace", Some("/home/testuser")).expect("invocation");
        assert_eq!(commands(&invocation), vec![("& $Command value", "& $Command *")]);
    }

    #[test]
    fn permission_requests_match_shell_scanner_contract() {
        let parsed = permission_requests(
            "printf ok && git status > output",
            "/bin/bash",
            "/tmp/workspace",
            "/tmp/workspace",
            None,
            false,
        );
        match parsed {
            ShellPermissionOutcome::Requests(requests) => {
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].action, "shell");
                assert_eq!(requests[0].resources, vec!["printf ok", "git status > output"]);
                assert_eq!(
                    requests[0].save.as_deref(),
                    Some(&["printf *".to_string(), "git status *".to_string()][..])
                );
            }
            other => panic!("expected requests, got {other:?}"),
        }

        let external = permission_requests(
            "cd /tmp/outside && pwd",
            "/bin/bash",
            "/tmp/workspace",
            "/tmp/workspace",
            None,
            false,
        );
        match external {
            ShellPermissionOutcome::Requests(requests) => {
                assert_eq!(requests.len(), 2);
                assert_eq!(requests[0].action, "external_directory");
                assert_eq!(requests[0].resources, vec!["/tmp/outside/*"]);
                assert_eq!(requests[0].save.as_deref(), Some(&["/tmp/outside/*".to_string()][..]));
                assert_eq!(requests[1].action, "shell");
                assert_eq!(requests[1].resources, vec!["pwd"]);
                assert_eq!(requests[1].save.as_deref(), Some(&["pwd *".to_string()][..]));
            }
            other => panic!("expected external requests, got {other:?}"),
        }

        let opaque = permission_requests(
            "alias p=true; printf hello > marker",
            "/bin/bash",
            "/tmp/workspace",
            "/tmp/workspace",
            None,
            false,
        );
        assert_eq!(
            opaque,
            ShellPermissionOutcome::Opaque {
                reason: "dynamic-execution".to_string()
            }
        );

        let once = permission_requests("printf ok", "/bin/bash", "/tmp/workspace", "/tmp/workspace", None, true);
        match once {
            ShellPermissionOutcome::Requests(requests) => {
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].resources, vec!["printf ok"]);
                assert_eq!(requests[0].save, None);
            }
            other => panic!("expected one-time request, got {other:?}"),
        }
    }
}

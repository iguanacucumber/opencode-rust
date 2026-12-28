//! Native `patch` tool implementation (upstream
//! `packages/util/src/patch.ts` + `packages/core/src/tool/plugin/patch.ts`):
//! lark-style multi-file Add/Delete/Update/Move hunks with BOM preservation
//! and upstream-compatible metadata/diff shapes.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Upstream `packages/core/src/tool/patch-grammar.txt`, exposed on the
/// `patch` tool definition as `freeform: {type: "lark", grammar}`.
pub const PATCH_GRAMMAR: &str = r#"start: begin_patch hunk+ end_patch
begin_patch: "*** Begin Patch" LF
end_patch: "*** End Patch" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: "*** Add File: " filename LF add_line+
delete_hunk: "*** Delete File: " filename LF
update_hunk: "*** Update File: " filename LF change_move? change?

filename: /(.+)/
add_line: "+" /(.*)/ LF -> line

change_move: "*** Move to: " filename LF
change: (change_context | change_line)+ eof_line?
change_context: ("@@" | "@@ " /(.+)/) LF
change_line: ("+" | "-" | " ") /(.*)/ LF
eof_line: "*** End of File" LF

%import common.LF
"#;

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
enum NewLine {
    Context(usize),
    Added(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdateFileChunk {
    old_lines: Vec<String>,
    new_lines: Vec<NewLine>,
    change_context: Option<String>,
    end_of_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Hunk {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_path: Option<String>,
        chunks: Vec<UpdateFileChunk>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParseError {
    Boundary {
        first: bool,
    },
    InvalidHunk {
        line: String,
        line_number: usize,
        reason: Option<String>,
    },
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Boundary { first } => write!(
                f,
                "The {} line of the patch must be '{}'",
                if *first { "first" } else { "last" },
                if *first { "*** Begin Patch" } else { "*** End Patch" }
            ),
            ParseError::InvalidHunk { line, line_number, reason } => {
                if let Some(reason) = reason {
                    write!(f, "Invalid hunk at line {line_number}: {reason}")
                } else {
                    write!(
                        f,
                        "Invalid hunk at line {line_number}: '{line}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
                    )
                }
            }
        }
    }
}

fn invalid(line: &str, line_number: usize, reason: Option<String>) -> ParseError {
    ParseError::InvalidHunk {
        line: line.to_string(),
        line_number,
        reason,
    }
}

fn strip_heredoc(input: &str) -> String {
    let after_cat = if let Some(rest) = input.strip_prefix("cat") {
        if rest.starts_with(char::is_whitespace) {
            rest.trim_start()
        } else {
            input
        }
    } else {
        input
    };
    let Some(after_open) = after_cat.strip_prefix("<<") else {
        return input.to_string();
    };
    let bytes = after_open.as_bytes();
    let mut index = 0usize;
    let quote = if matches!(bytes.first(), Some(b'\'') | Some(b'"')) {
        let q = bytes[0];
        index = 1;
        Some(q)
    } else {
        None
    };
    let word_start = index;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    if index == word_start {
        return input.to_string();
    }
    let word = &after_open[word_start..index];
    if let Some(q) = quote {
        if bytes.get(index) == Some(&q) {
            index += 1;
        } else {
            return input.to_string();
        }
    }
    let rest = &after_open[index..];
    let Some(newline) = rest.find('\n') else {
        return input.to_string();
    };
    if !rest[..newline].trim().is_empty() {
        return input.to_string();
    }
    let body_and_end = &rest[newline + 1..];
    let Some(last_newline) = body_and_end.rfind('\n') else {
        return input.to_string();
    };
    if body_and_end[last_newline + 1..].trim() == word {
        body_and_end[..last_newline].to_string()
    } else {
        input.to_string()
    }
}

fn is_boundary(line: &str) -> bool {
    line == "*** End Patch"
        || line.starts_with("*** Add File: ")
        || line.starts_with("*** Delete File: ")
        || line.starts_with("*** Update File: ")
}

pub(crate) fn parse(patch_text: &str) -> Result<Vec<Hunk>, ParseError> {
    let stripped = strip_heredoc(patch_text.trim());
    let lines: Vec<String> = stripped
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();
    let begin = lines.first().is_some_and(|line| line.trim() == "*** Begin Patch");
    let end = lines
        .last()
        .and_then(|line| (line.trim() == "*** End Patch").then(|| lines.len() - 1));
    if !begin {
        return Err(ParseError::Boundary { first: true });
    }
    let Some(end) = end else {
        return Err(ParseError::Boundary { first: false });
    };
    let begin_index = 0usize;
    if begin_index >= end {
        return Err(ParseError::Boundary { first: false });
    }
    let mut hunks = Vec::new();
    let mut index = begin_index + 1;
    while index < end {
        let line = &lines[index];
        let header = line.trim();
        if index == begin_index + 1 && header.starts_with("*** Environment ID:") && !header["*** Environment ID:".len()..].trim().is_empty()
        {
            index += 1;
            continue;
        }
        if let Some(rest) = header.strip_prefix("*** Add File: ") {
            let path = rest.trim().to_string();
            let (contents, next) = parse_add(&lines, index + 1, end, &path)?;
            hunks.push(Hunk::Add { path, contents });
            index = next;
            continue;
        }
        if let Some(rest) = header.strip_prefix("*** Delete File: ") {
            let path = rest.trim().to_string();
            if index + 1 < end {
                let next = lines[index + 1].trim();
                if !is_boundary(next) {
                    if next.starts_with("*** ") {
                        return Err(invalid(next, index + 2, None));
                    }
                    return Err(invalid(
                        next,
                        index + 2,
                        Some(format!(
                            "Unexpected line after Delete File '{path}': '{next}'. Delete hunks do not contain body lines"
                        )),
                    ));
                }
            }
            hunks.push(Hunk::Delete { path });
            index += 1;
            continue;
        }
        if let Some(rest) = header.strip_prefix("*** Update File: ") {
            let path = rest.trim().to_string();
            let mut next = index + 1;
            while lines.get(next).is_some_and(|line| line.trim_end() == "*** End of File") {
                next += 1;
            }
            let move_line = lines.get(next).map(|line| line.trim_end()).unwrap_or("");
            let mut move_path = None;
            if move_line == "*** Move to:" || move_line.starts_with("*** Move to: ") {
                let destination = move_line.get("*** Move to: ".len()..).unwrap_or("").trim().to_string();
                if destination.is_empty() {
                    return Err(invalid(
                        lines.get(next).map(|line| line.trim()).unwrap_or(""),
                        next + 1,
                        Some(format!("Move destination for '{path}' must not be empty")),
                    ));
                }
                move_path = Some(destination);
                next += 1;
            }
            let (chunks, parsed_next) = parse_update(&lines, next, end, &path, index)?;
            hunks.push(Hunk::Update { path, move_path, chunks });
            index = parsed_next;
            continue;
        }
        return Err(invalid(header, index + 1, None));
    }
    Ok(hunks)
}

fn parse_add(lines: &[String], start: usize, end: usize, path: &str) -> Result<(String, usize), ParseError> {
    let mut content = String::new();
    let mut index = start;
    while index < end && !is_boundary(lines[index].trim()) {
        let line = &lines[index];
        if !line.starts_with('+') {
            let trimmed = line.trim();
            return Err(invalid(
                trimmed,
                index + 1,
                Some(format!(
                    "Invalid Add File line for '{path}': expected a line starting with '+', got '{trimmed}'"
                )),
            ));
        }
        content.push_str(&line[1..]);
        content.push('\n');
        index += 1;
    }
    Ok((content, index))
}

fn parse_update(
    lines: &[String],
    start: usize,
    end: usize,
    path: &str,
    hunk_index: usize,
) -> Result<(Vec<UpdateFileChunk>, usize), ParseError> {
    let mut chunks: Vec<UpdateFileChunk> = Vec::new();
    let mut index = start;
    let mut after_end_of_file = false;
    while index < end {
        let line = &lines[index];
        let update_line = line.trim_end();
        if after_end_of_file {
            if update_line.is_empty() {
                index += 1;
                continue;
            }
            if update_line == "@@" || update_line.starts_with("@@ ") {
                after_end_of_file = false;
            } else if is_boundary(update_line) {
                break;
            } else {
                return Err(invalid(
                    line,
                    index + 1,
                    Some(format!("Expected update hunk to start with a @@ context marker, got: '{line}'")),
                ));
            }
        }
        if update_line == "*** End of File" {
            if let Some(chunk) = chunks.last_mut() {
                if chunk.old_lines.is_empty() && chunk.new_lines.is_empty() {
                    return Err(invalid(
                        update_line,
                        index + 1,
                        Some("Update hunk does not contain any lines".to_string()),
                    ));
                }
                chunk.end_of_file = true;
                after_end_of_file = true;
            }
            index += 1;
            continue;
        }
        if is_boundary(update_line) {
            break;
        }
        if update_line == "@@" || update_line.starts_with("@@ ") {
            if let Some(previous) = chunks.last() {
                if previous.old_lines.is_empty() && previous.new_lines.is_empty() {
                    return Err(invalid(
                        line,
                        index + 1,
                        Some(format!(
                            "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                        )),
                    ));
                }
            }
            chunks.push(UpdateFileChunk {
                old_lines: Vec::new(),
                new_lines: Vec::new(),
                change_context: if update_line == "@@" {
                    None
                } else {
                    Some(update_line["@@ ".len()..].to_string())
                },
                end_of_file: false,
            });
            index += 1;
            continue;
        }
        if chunks.is_empty() {
            chunks.push(UpdateFileChunk {
                old_lines: Vec::new(),
                new_lines: Vec::new(),
                change_context: None,
                end_of_file: false,
            });
        }
        let chunk = chunks.last_mut().expect("chunk exists");
        if line.is_empty() || line.starts_with(' ') {
            chunk.new_lines.push(NewLine::Context(chunk.old_lines.len()));
            chunk.old_lines.push(line.strip_prefix(' ').unwrap_or(line).to_string());
            index += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix('-') {
            chunk.old_lines.push(rest.to_string());
            index += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            chunk.new_lines.push(NewLine::Added(rest.to_string()));
            index += 1;
            continue;
        }
        let populated = !chunk.old_lines.is_empty() || !chunk.new_lines.is_empty();
        let reason = if populated {
            format!("Expected update hunk to start with a @@ context marker, got: '{line}'")
        } else {
            format!(
                "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
            )
        };
        return Err(invalid(line, index + 1, Some(reason)));
    }
    if chunks.is_empty() {
        return Err(invalid(
            lines.get(hunk_index).map(|line| line.trim()).unwrap_or(""),
            hunk_index + 1,
            Some(format!("Update file hunk for path '{path}' is empty")),
        ));
    }
    let last = chunks.last().expect("chunk exists");
    if last.old_lines.is_empty() && last.new_lines.is_empty() {
        let line = lines.get(index).map(|line| line.trim()).unwrap_or("");
        let reason = if line == "*** End Patch" {
            "Update hunk does not contain any lines".to_string()
        } else {
            format!(
                "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
            )
        };
        return Err(invalid(line, index + 1, Some(reason)));
    }
    Ok((chunks, index))
}

pub(crate) fn split_bom(text: &str) -> (String, bool) {
    let stripped = text.trim_start_matches('\u{FEFF}');
    (stripped.to_string(), stripped.len() != text.len())
}

pub(crate) fn join_bom(text: &str, bom: bool) -> String {
    let (stripped, _) = split_bom(text);
    if bom { format!("\u{FEFF}{stripped}") } else { stripped }
}

#[derive(Clone, Copy)]
enum Compare {
    Exact,
    Rstrip,
    Trim,
    Normalized,
}

fn compare(left: &str, right: &str, mode: Compare) -> bool {
    // Source lines retain the CR of CRLF for lossless context copies.
    let left = left.strip_suffix('\r').unwrap_or(left);
    match mode {
        Compare::Exact => left == right,
        Compare::Rstrip => left.trim_end() == right.trim_end(),
        Compare::Trim => left.trim() == right.trim(),
        Compare::Normalized => crate::tools::normalize_for_match(left.trim()) == crate::tools::normalize_for_match(right.trim()),
    }
}

fn matches_at(lines: &[String], pattern: &[String], offset: usize, mode: Compare) -> bool {
    pattern
        .iter()
        .enumerate()
        .all(|(index, line)| compare(&lines[offset + index], line, mode))
}

fn seek(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return None;
    }
    let modes = [Compare::Exact, Compare::Rstrip, Compare::Trim, Compare::Normalized];
    if eof {
        if lines.len() < pattern.len() {
            return None;
        }
        let offset = lines.len() - pattern.len();
        if offset < start {
            return None;
        }
        for mode in modes {
            if matches_at(lines, pattern, offset, mode) {
                return Some(offset);
            }
        }
        return None;
    }
    if lines.len() < pattern.len() {
        return None;
    }
    for mode in modes {
        for offset in start..=lines.len() - pattern.len() {
            if matches_at(lines, pattern, offset, mode) {
                return Some(offset);
            }
        }
    }
    None
}

fn compute_replacements(
    lines: &[String],
    path: &str,
    chunks: &[UpdateFileChunk],
    crlf: bool,
) -> Result<Vec<(usize, usize, Vec<String>)>, String> {
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut line_index = 0usize;
    for chunk in chunks {
        if let Some(context) = chunk.change_context.as_deref() {
            let found = seek(lines, &[context.to_string()], line_index, false)
                .ok_or_else(|| format!("Failed to find context '{context}' in {path}"))?;
            line_index = found + 1;
        }
        let mut old_lines = chunk.old_lines.as_slice();
        let mut found = if old_lines.is_empty() {
            Some(lines.len())
        } else {
            seek(lines, old_lines, line_index, chunk.end_of_file)
        };
        if found.is_none() && old_lines.last().is_some_and(String::is_empty) {
            old_lines = &old_lines[..old_lines.len() - 1];
            found = seek(lines, old_lines, line_index, chunk.end_of_file);
        }
        if found.is_none() && chunk.old_lines.iter().all(|line| line.is_empty()) {
            let expected = if chunk.old_lines.len() == 1 {
                "an expected blank line".to_string()
            } else {
                format!("{} consecutive blank lines", chunk.old_lines.len())
            };
            return Err(format!("Failed to find {expected} in {path}"));
        }
        let Some(found) = found else {
            return Err(format!("Failed to find expected lines in {path}:\n{}", chunk.old_lines.join("\n")));
        };
        // A fuzzy match locates the hunk, but must never rewrite context.
        // A missing trailing blank context line may have been dropped above.
        let matched = &lines[found..found + old_lines.len()];
        let new_lines = chunk
            .new_lines
            .iter()
            .filter_map(|line| match line {
                NewLine::Context(index) => matched.get(*index).cloned(),
                NewLine::Added(text) if crlf => Some(format!("{text}\r")),
                NewLine::Added(text) => Some(text.clone()),
            })
            .collect();
        replacements.push((found, old_lines.len(), new_lines));
        if !old_lines.is_empty() {
            line_index = found + old_lines.len();
        }
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    Ok(replacements)
}

pub(crate) fn derive(path: &str, chunks: &[UpdateFileChunk], original: &str) -> Result<(String, bool), String> {
    let (source_text, source_bom) = split_bom(original);
    let mut lines: Vec<String> = source_text.split('\n').map(str::to_string).collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let crlf = crate::tools::line_ending(&source_text, "\n") == "\r\n";
    let replacements = compute_replacements(&lines, path, chunks, crlf)?;
    for (start, remove, insert) in replacements.into_iter().rev() {
        let end = (start + remove).min(lines.len());
        lines.splice(start..end, insert);
    }
    lines.push(String::new());
    let joined = lines.join("\n");
    let (next_text, next_bom) = split_bom(&joined);
    Ok((next_text, source_bom || next_bom))
}

fn trim_diff(diff: &str) -> String {
    let lines: Vec<&str> = diff.split('\n').collect();
    let mut indent = usize::MAX;
    for line in &lines {
        if (line.starts_with('+') || line.starts_with('-') || line.starts_with(' ')) && !line.starts_with("---") && !line.starts_with("+++")
        {
            let value = &line[1..];
            if !value.trim().is_empty() {
                let count = value.chars().take_while(|c| *c == ' ' || *c == '\t').count();
                indent = indent.min(count);
            }
        }
    }
    if indent == usize::MAX || indent == 0 {
        return diff.to_string();
    }
    lines
        .iter()
        .map(|line| {
            if (line.starts_with('+') || line.starts_with('-') || line.starts_with(' '))
                && !line.starts_with("---")
                && !line.starts_with("+++")
            {
                let value = &line[1..];
                let byte_cut = value.char_indices().nth(indent).map(|(index, _)| index).unwrap_or(value.len());
                format!("{}{}", &line[..1], &value[byte_cut..])
            } else {
                (*line).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn whole_diff(source: &str, before: &str, after: &str) -> (String, u64, u64) {
    let header = format!("Index: {source}\n{}\n--- {source}\n+++ {source}\n", "=".repeat(67));
    let added = before.is_empty();
    let text = if added { after } else { before };
    if text.is_empty() {
        return (header, 0, 0);
    }
    let sign = if added { '+' } else { '-' };
    let ended = text.ends_with('\n');
    let body = if ended { &text[..text.len() - 1] } else { text };
    let count = 1 + body.matches('\n').count() as u64;
    let range = if added {
        format!("@@ -0,0 +1,{count} @@")
    } else {
        format!("@@ -1,{count} +0,0 @@")
    };
    let body_with_sign = body.replace('\n', &format!("\n{sign}"));
    let patch = format!(
        "{header}{range}\n{sign}{body_with_sign}\n{}",
        if ended { "" } else { "\\ No newline at end of file\n" }
    );
    (patch, if added { count } else { 0 }, if added { 0 } else { count })
}

fn structured_diff(source: &str, before: &str, after: &str) -> (String, u64, u64) {
    let header = format!("Index: {source}\n{}\n--- {source}\n+++ {source}\n", "=".repeat(67));
    let mut before_lines: Vec<&str> = before.split('\n').collect();
    let mut after_lines: Vec<&str> = after.split('\n').collect();
    if before.ends_with('\n') && before_lines.last() == Some(&"") {
        before_lines.pop();
    }
    if after.ends_with('\n') && after_lines.last() == Some(&"") {
        after_lines.pop();
    }
    let shared = before_lines.len().min(after_lines.len());
    let mut prefix = 0usize;
    while prefix < shared && before_lines[prefix] == after_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < shared - prefix && before_lines[before_lines.len() - 1 - suffix] == after_lines[after_lines.len() - 1 - suffix] {
        suffix += 1;
    }
    let old_mid = &before_lines[prefix..before_lines.len() - suffix];
    let new_mid = &after_lines[prefix..after_lines.len() - suffix];
    let additions = new_mid.len() as u64;
    let deletions = old_mid.len() as u64;
    let mut body: Vec<String> = Vec::new();
    for line in old_mid {
        body.push(format!("-{line}"));
    }
    for line in new_mid {
        body.push(format!("+{line}"));
    }
    if body.is_empty() {
        return (header, 0, 0);
    }
    // A zero-length range points to the line before the insertion/deletion.
    let old_start = prefix + usize::from(!old_mid.is_empty());
    let new_start = prefix + usize::from(!new_mid.is_empty());
    let range = format!("@@ -{old_start},{deletions} +{new_start},{additions} @@");
    (format!("{header}{range}\n{}\n", body.join("\n")), additions, deletions)
}

fn file_diff(source: &str, file: &str, before: &str, after: &str, status: &str) -> Value {
    let (patch, additions, deletions) = if before.is_empty() || after.is_empty() {
        whole_diff(source, before, after)
    } else {
        structured_diff(source, before, after)
    };
    json!({
        "file": file,
        "patch": trim_diff(&patch),
        "status": status,
        "additions": additions,
        "deletions": deletions,
    })
}

#[derive(Debug, Clone)]
struct Target {
    path: PathBuf,
    resource: String,
}

fn same_target(left: &Path, right: &Path) -> bool {
    left == right || matches!((left.canonicalize(), right.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn target_for(cwd: &Path, given: &str) -> Target {
    let path = crate::tools::resolve(cwd, given);
    let resource = crate::tools::resource_name(cwd, &path, given);
    Target { path, resource }
}

fn error_string(error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        "file does not exist".to_string()
    } else {
        error.to_string()
    }
}

fn read_text_for_update(target: &Target) -> Result<String, String> {
    if target.path.is_dir() {
        return Err(format!(
            "Failed to read file to update {}: path is a directory",
            target.path.display()
        ));
    }
    let bytes = std::fs::read(&target.path)
        .map_err(|error| format!("Failed to read file to update {}: {}", target.path.display(), error_string(&error)))?;
    String::from_utf8(bytes).map_err(|_| format!("Failed to read file to update {}: file is not valid UTF-8.", target.path.display()))
}

fn read_text_for_delete(target: &Target) -> Result<String, String> {
    if target.path.is_dir() {
        return Err(format!("Failed to delete {}: path is a directory", target.resource));
    }
    let bytes = std::fs::read(&target.path).map_err(|error| format!("Failed to delete {}: {}", target.resource, error_string(&error)))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Clone)]
enum PreparedKind {
    Add,
    Delete,
    Update { move_target: Option<Target> },
}

#[derive(Clone)]
struct Prepared {
    kind: PreparedKind,
    target: Target,
    content: String,
    before: String,
    after: String,
}

impl Prepared {
    fn status(&self) -> &'static str {
        match self.kind {
            PreparedKind::Add => "added",
            PreparedKind::Delete => "deleted",
            PreparedKind::Update { .. } => "modified",
        }
    }

    fn result_resource(&self) -> String {
        match &self.kind {
            PreparedKind::Update {
                move_target: Some(move_target),
            } => move_target.resource.clone(),
            _ => self.target.resource.clone(),
        }
    }

    fn diff_source(&self) -> String {
        self.target.path.display().to_string()
    }
}

#[derive(Debug)]
pub(crate) struct PatchOutcome {
    pub text: String,
    pub metadata: Value,
}

fn failure(operation: String, completed: &[String]) -> String {
    if completed.is_empty() {
        operation
    } else {
        format!("{operation}. Completed before failure: {}", completed.join(", "))
    }
}

pub(crate) fn apply(cwd: &Path, patch_text: &str) -> Result<PatchOutcome, String> {
    if patch_text.is_empty() {
        return Err("patchText is required".to_string());
    }
    let hunks = parse(patch_text).map_err(|error| format!("patch verification failed: {error}"))?;
    if hunks.is_empty() {
        return Err("patch rejected: empty patch".to_string());
    }
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());

    let mut prepared: Vec<Prepared> = Vec::new();
    let mut updates: std::collections::HashMap<PathBuf, Option<String>> = std::collections::HashMap::new();
    for hunk in &hunks {
        match hunk {
            Hunk::Add { path, contents } => {
                let target = target_for(cwd, path);
                let (after, _) = split_bom(contents);
                prepared.push(Prepared {
                    kind: PreparedKind::Add,
                    target: target.clone(),
                    content: contents.clone(),
                    before: String::new(),
                    after,
                });
                updates.insert(target.path, Some(contents.clone()));
            }
            Hunk::Delete { path } => {
                let target = target_for(cwd, path);
                let previous = updates.get(&target.path).cloned();
                let before = match previous {
                    Some(Some(content)) => split_bom(&content).0,
                    Some(None) => {
                        return Err(format!(
                            "patch verification failed: Failed to delete {}: file does not exist",
                            target.resource
                        ));
                    }
                    None => split_bom(&read_text_for_delete(&target).map_err(|error| format!("patch verification failed: {error}"))?).0,
                };
                prepared.push(Prepared {
                    kind: PreparedKind::Delete,
                    target: target.clone(),
                    content: String::new(),
                    before,
                    after: String::new(),
                });
                updates.insert(target.path, None);
            }
            Hunk::Update { path, move_path, chunks } => {
                let target = target_for(cwd, path);
                let previous = updates.get(&target.path).cloned();
                let original = match previous {
                    Some(Some(content)) => content,
                    Some(None) => {
                        return Err(format!(
                            "patch verification failed: Failed to read file to update {}: file does not exist",
                            target.path.display()
                        ));
                    }
                    None => read_text_for_update(&target).map_err(|error| format!("patch verification failed: {error}"))?,
                };
                let before = split_bom(&original).0;
                let (content, bom) = derive(path, chunks, &original).map_err(|error| format!("patch verification failed: {error}"))?;
                let next = join_bom(&content, bom);
                let move_target = move_path.as_deref().map(|destination| target_for(cwd, destination));
                let move_target = move_target.filter(|candidate| !same_target(&candidate.path, &target.path));
                if let Some(move_target) = &move_target {
                    updates.insert(target.path.clone(), None);
                    updates.insert(move_target.path.clone(), Some(next.clone()));
                } else {
                    updates.insert(target.path.clone(), Some(next.clone()));
                }
                prepared.push(Prepared {
                    kind: PreparedKind::Update { move_target },
                    target,
                    content: next,
                    before,
                    after: content,
                });
            }
        }
    }

    let mut completed: Vec<String> = Vec::new();
    for change in &prepared {
        let target = match &change.kind {
            PreparedKind::Update {
                move_target: Some(move_target),
            } => move_target,
            _ => &change.target,
        };
        if matches!(change.kind, PreparedKind::Delete) {
            if let Err(error) = std::fs::remove_file(&change.target.path) {
                return Err(failure(
                    format!("Failed to delete {}: {}", change.target.resource, error_string(&error)),
                    &completed,
                ));
            }
        } else {
            if change.target.path.is_file() {
                let _ = crate::tools::snapshot_before_write_in(cwd, &change.target.path);
            } else if target.path.is_file() {
                let _ = crate::tools::snapshot_before_write_in(cwd, &target.path);
            }
            if let Some(parent) = target.path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    return Err(failure(
                        format!("Failed to write {}: {}", target.resource, error_string(&error)),
                        &completed,
                    ));
                }
            }
            if let Err(error) = std::fs::write(&target.path, change.content.as_bytes()) {
                return Err(failure(
                    format!("Failed to write {}: {}", target.resource, error_string(&error)),
                    &completed,
                ));
            }
        }
        if let PreparedKind::Update {
            move_target: Some(move_target),
        } = &change.kind
            // Parent directories created during this patch can reveal a self-move.
            && !same_target(&change.target.path, &move_target.path)
        {
            if let Err(error) = std::fs::remove_file(&change.target.path) {
                return Err(failure(
                    format!(
                        "Wrote {} but failed to remove {}: {}",
                        move_target.resource,
                        change.target.resource,
                        error_string(&error)
                    ),
                    &completed,
                ));
            }
        }
        completed.push(target.resource.clone());
    }

    let files: Vec<Value> = prepared
        .iter()
        .map(|change| {
            file_diff(
                &change.diff_source(),
                &change.result_resource(),
                &change.before,
                &change.after,
                change.status(),
            )
        })
        .collect();
    let lines: Vec<String> = prepared
        .iter()
        .map(|change| {
            let prefix = match change.kind {
                PreparedKind::Add => "A",
                PreparedKind::Delete => "D",
                PreparedKind::Update { .. } => "M",
            };
            format!("{prefix} {}", change.result_resource())
        })
        .collect();
    let text = format!("Success. Updated the following files:\n{}", lines.join("\n"));
    Ok(PatchOutcome {
        text,
        metadata: json!({"files": files}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-patch-test-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, text).expect("write fixture");
    }

    #[test]
    fn sequential_add_update_delete_and_metadata() {
        let dir = temp_dir("seq");
        write(&dir, "update.txt", "before\n");
        write(&dir, "remove.txt", "remove\n");
        let outcome = apply(
            &dir,
            "*** Begin Patch\n*** Add File: nested/new.txt\n+created\n*** Update File: update.txt\n@@\n-before\n+after\n*** Delete File: remove.txt\n*** End Patch",
        )
        .expect("patch applies");
        assert_eq!(
            outcome.text,
            "Success. Updated the following files:\nA nested/new.txt\nM update.txt\nD remove.txt"
        );
        assert_eq!(std::fs::read_to_string(dir.join("nested/new.txt")).unwrap(), "created\n");
        assert_eq!(std::fs::read_to_string(dir.join("update.txt")).unwrap(), "after\n");
        assert!(!dir.join("remove.txt").exists());
        let files = outcome.metadata["files"].as_array().expect("files");
        assert_eq!(files.len(), 3);
        assert_eq!(files[0]["file"], "nested/new.txt");
        assert_eq!(files[0]["status"], "added");
        assert_eq!(files[0]["additions"], 1);
        assert_eq!(files[0]["deletions"], 0);
        assert!(files[0]["patch"].as_str().unwrap().contains("+created"));
        assert_eq!(files[1]["file"], "update.txt");
        assert_eq!(files[1]["status"], "modified");
        assert_eq!(files[1]["additions"], 1);
        assert_eq!(files[1]["deletions"], 1);
        assert!(files[1]["patch"].as_str().unwrap().contains("-before\n+after"));
        assert_eq!(files[2]["file"], "remove.txt");
        assert_eq!(files[2]["status"], "deleted");
        assert_eq!(files[2]["additions"], 0);
        assert_eq!(files[2]["deletions"], 1);
        assert!(files[2]["patch"].as_str().unwrap().contains("-remove"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_blank_lines_and_empty_file_diff_shapes() {
        let dir = temp_dir("add");
        apply(
            &dir,
            "*** Begin Patch\n*** Add File: notes.md\n+# Title\n+\n*** Add File: blank.txt\n+\n*** End Patch",
        )
        .expect("patch applies");
        assert_eq!(std::fs::read_to_string(dir.join("notes.md")).unwrap(), "# Title\n\n");
        assert_eq!(std::fs::read_to_string(dir.join("blank.txt")).unwrap(), "\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_heredoc_and_reports_boundary_and_empty_errors() {
        let dir = temp_dir("parse");
        let hunks = parse("<<EOF\n*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch\nEOF").expect("heredoc parses");
        assert_eq!(hunks.len(), 1);
        assert_eq!(
            parse("invalid patch").unwrap_err().to_string(),
            "The first line of the patch must be '*** Begin Patch'"
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Add File: foo\n+hello").unwrap_err().to_string(),
            "The last line of the patch must be '*** End Patch'"
        );
        for text in [
            "*** Begin Patch\n*** End Patch",
            " *** Begin Patch \n *** End Patch ",
            "<<EOF\n*** Begin Patch\n*** End Patch\nEOF",
            "*** Begin Patch\n*** Environment ID: remote\n*** End Patch",
        ] {
            assert_eq!(apply(&dir, text).unwrap_err(), "patch rejected: empty patch");
        }
        assert_eq!(apply(&dir, "").unwrap_err(), "patchText is required");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_errors_leave_file_unchanged() {
        let dir = temp_dir("errors");
        write(&dir, "unchanged.txt", "line1\nline2\n");
        let error = apply(
            &dir,
            "*** Begin Patch\n*** Update File: unchanged.txt\n@@\n-missing\n+changed\n*** End Patch",
        )
        .lookup_err();
        assert_eq!(
            error,
            "patch verification failed: Failed to find expected lines in unchanged.txt:\nmissing"
        );
        assert_eq!(std::fs::read_to_string(dir.join("unchanged.txt")).unwrap(), "line1\nline2\n");
        assert_eq!(
            apply(&dir, "*** Begin Patch\n*** Delete File: missing.txt\n*** End Patch").unwrap_err(),
            "patch verification failed: Failed to delete missing.txt: file does not exist"
        );
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        assert_eq!(
            apply(&dir, "*** Begin Patch\n*** Update File: nested\n@@\n-old\n+new\n*** End Patch").unwrap_err(),
            format!(
                "patch verification failed: Failed to read file to update {}: path is a directory",
                dir.join("nested").display()
            )
        );
        assert_eq!(
            apply(
                &dir,
                &format!(
                    "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
                    dir.join("missing.txt").display()
                )
            )
            .unwrap_err(),
            format!(
                "patch verification failed: Failed to read file to update {}: file does not exist",
                dir.join("missing.txt").display()
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    trait ExpectErr {
        fn lookup_err(self) -> String;
    }
    impl ExpectErr for Result<PatchOutcome, String> {
        fn lookup_err(self) -> String {
            self.err().expect("patch fails")
        }
    }

    #[test]
    fn move_through_parent_alias_keeps_the_updated_file() {
        let dir = temp_dir("alias");
        std::fs::create_dir(dir.join("nested")).unwrap();
        write(&dir, "same.txt", "before\n");
        apply(
            &dir,
            "*** Begin Patch\n*** Update File: same.txt\n*** Move to: nested/../same.txt\n@@\n-before\n+after\n*** End Patch",
        )
        .expect("self move applies");
        assert_eq!(std::fs::read_to_string(dir.join("same.txt")).unwrap(), "after\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fuzzy_context_keeps_original_whitespace_and_typography() {
        let dir = temp_dir("context");
        write(&dir, "file.txt", "  “Title”  \r\nold\n  end  \n");
        apply(
            &dir,
            "*** Begin Patch\n*** Update File: file.txt\n@@\n \"Title\"\n-old\n+new\n end\n*** End Patch",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("file.txt")).unwrap(),
            "  “Title”  \r\nnew\n  end  \n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_preserves_windows_line_endings_and_bom() {
        let dir = temp_dir("crlf");
        write(&dir, "file.txt", "\u{FEFF}first\r\nold\r\nlast\r\n");
        let outcome = apply(
            &dir,
            "*** Begin Patch\n*** Update File: file.txt\n@@\n first\n-old\n+new\n+extra\n last\n*** End Patch",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("file.txt")).unwrap(),
            "\u{FEFF}first\r\nnew\r\nextra\r\nlast\r\n"
        );
        assert_eq!(outcome.metadata["files"][0]["additions"], 2);
        assert_eq!(outcome.metadata["files"][0]["deletions"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_ranges_match_only_the_emitted_lines() {
        for (before, after, range) in [
            ("a\nb\nc\n", "a\nx\nc\n", "@@ -2,1 +2,1 @@"),
            ("a\nc\n", "a\nb\nc\n", "@@ -1,0 +2,1 @@"),
            ("a\nb\nc\n", "a\nc\n", "@@ -2,1 +1,0 @@"),
            ("a\n", "b\na\n", "@@ -0,0 +1,1 @@"),
        ] {
            let (diff, _, _) = structured_diff("file", before, after);
            assert!(diff.contains(range), "{diff}");
        }
    }

    #[test]
    fn move_update_self_move_and_multi_hunk_moves() {
        let dir = temp_dir("moves");
        write(&dir, "same.txt", "before\n");
        write(&dir, "old.txt", "a\nb\nc\n");
        apply(
            &dir,
            &[
                "*** Begin Patch",
                "*** Update File: same.txt",
                "*** Move to: ./same.txt",
                "@@",
                "-before",
                "+after",
                "*** Update File: old.txt",
                "@@",
                "-a",
                "+A",
                "*** Update File: old.txt",
                "*** Move to: moved.txt",
                "@@",
                "-b",
                "+B",
                "*** Update File: moved.txt",
                "@@",
                "-c",
                "+C",
                "*** End Patch",
            ]
            .join("\n"),
        )
        .expect("moves apply");
        assert_eq!(std::fs::read_to_string(dir.join("same.txt")).unwrap(), "after\n");
        assert!(!dir.join("old.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("moved.txt")).unwrap(), "A\nB\nC\n");

        write(&dir, "src.txt", "old content\n");
        let outcome = apply(
            &dir,
            "*** Begin Patch\n*** Update File: src.txt\n*** Move to: renamed/dir/src.txt\n@@\n-old content\n+new content\n*** End Patch",
        )
        .expect("move applies");
        assert_eq!(
            outcome.metadata["files"][0]["patch"]
                .as_str()
                .unwrap()
                .contains(&format!("Index: {}", dir.join("src.txt").display())),
            true
        );
        assert_eq!(outcome.metadata["files"][0]["file"], "renamed/dir/src.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bom_and_invalid_utf8_semantics() {
        let dir = temp_dir("bom");
        write(&dir, "example.cs", "\u{FEFF}using System;\n\nclass Test {}\n");
        apply(
            &dir,
            "*** Begin Patch\n*** Update File: example.cs\n@@\n class Test {}\n+class Next {}\n*** End Patch",
        )
        .expect("bom patch applies");
        let written = std::fs::read_to_string(dir.join("example.cs")).unwrap();
        assert_eq!(written, "\u{FEFF}using System;\n\nclass Test {}\nclass Next {}\n");
        let outcome = apply(
            &dir,
            "*** Begin Patch\n*** Update File: example.cs\n@@\n class Next {}\n+class Last {}\n*** End Patch",
        )
        .expect("bom patch applies again");
        let patch = outcome.metadata["files"][0]["patch"].as_str().unwrap();
        assert!(patch.contains("+class Last {}"));
        assert!(!patch.contains('\u{FEFF}'));

        let latin1 = [
            b'/', b'/', b' ', b'J', b'o', b's', 0xe9, b'\n', b'i', b'n', b't', b' ', b'M', b'A', b'X', b' ', b'=', b' ', b'1', b'0', b';',
            b'\n',
        ];
        std::fs::write(dir.join("Invoice.java"), latin1).unwrap();
        std::fs::write(dir.join("Old.java"), latin1).unwrap();
        let error = apply(
            &dir,
            "*** Begin Patch\n*** Update File: Invoice.java\n@@\n-int MAX = 10;\n+int MAX = 25;\n*** End Patch",
        )
        .unwrap_err();
        assert!(
            error.contains(&format!(
                "patch verification failed: Failed to read file to update {}: file is not valid UTF-8.",
                dir.join("Invoice.java").display()
            )),
            "{error}"
        );
        apply(&dir, "*** Begin Patch\n*** Delete File: Old.java\n*** End Patch").expect("delete invalid utf8 allowed");
        assert!(!dir.join("Old.java").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn insert_only_chunk_and_replace_file_with_directory() {
        let dir = temp_dir("insert");
        write(&dir, "insert-only.txt", "alpha\nomega\n");
        apply(
            &dir,
            "*** Begin Patch\n*** Update File: insert-only.txt\n@@\n alpha\n+beta\n omega\n*** End Patch",
        )
        .expect("insert applies");
        assert_eq!(
            std::fs::read_to_string(dir.join("insert-only.txt")).unwrap(),
            "alpha\nbeta\nomega\n"
        );
        write(&dir, "parent", "before\n");
        apply(
            &dir,
            "*** Begin Patch\n*** Delete File: parent\n*** Add File: parent/child.txt\n+after\n*** End Patch",
        )
        .expect("replace file with dir applies");
        assert_eq!(std::fs::read_to_string(dir.join("parent/child.txt")).unwrap(), "after\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Middle-truncation of tool output with a saved full copy (upstream
//! `packages/core/src/tool-output.ts`, v2.6.6).

use serde_json::{Value, json};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_LINES: usize = 2_000;
pub const MAX_BYTES: usize = 50 * 1024;
pub const DIRECTORY: &str = "tool-output";

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_lines: MAX_LINES,
            max_bytes: MAX_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Truncated {
    pub text: String,
    pub truncated: bool,
    pub output_path: Option<PathBuf>,
    pub failure: Option<String>,
}

impl Truncated {
    pub fn metadata(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("truncated".to_string(), json!(self.truncated));
        if let Some(path) = &self.output_path {
            map.insert("outputPath".to_string(), json!(path.display().to_string()));
        }
        Value::Object(map)
    }
}

/// Configured `tool_output` limits from the merged config for `directory`.
pub fn limits_for(directory: &str) -> Limits {
    let cfg = crate::config::base_config_for_shared(directory);
    let section = cfg.get("tool_output");
    let get = |key: &str| {
        section
            .and_then(|value| value.get(key))
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .and_then(|value| usize::try_from(value).ok())
    };
    Limits {
        max_lines: get("max_lines").unwrap_or(MAX_LINES),
        max_bytes: get("max_bytes").unwrap_or(MAX_BYTES),
    }
}

pub fn count_lines(text: &str) -> usize {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    memchr::memchr_iter(b'\n', bytes).count() + usize::from(!bytes.ends_with(b"\n"))
}

pub fn newlines_in(bytes: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', bytes).count()
}

/// Find a UTF-8 character crossing `cut`; a valid prefix at a live EOF has
/// no end yet. Mirrors upstream `splitCharacter`.
pub fn split_character(bytes: &[u8], cut: usize, running: bool) -> Option<(usize, Option<usize>)> {
    if cut == 0 {
        return None;
    }
    let lower = cut.saturating_sub(3);
    let mut start = cut - 1;
    loop {
        let lead = bytes[start];
        if lead & 0xc0 != 0x80 {
            if !(0xc2..=0xf4).contains(&lead) {
                return None;
            }
            let width = if lead < 0xe0 {
                2
            } else if lead < 0xf0 {
                3
            } else {
                4
            };
            let end = start + width;
            if end <= cut {
                return None;
            }
            if end <= bytes.len() {
                if std::str::from_utf8(&bytes[start..end]).is_ok() {
                    return Some((start, Some(end)));
                }
                return None;
            }
            if running {
                let prefix_end = bytes.len();
                if std::str::from_utf8(&bytes[start..prefix_end])
                    .map(|text| !text.is_empty())
                    .unwrap_or(false)
                    || std::str::from_utf8(&bytes[start..prefix_end]).is_ok()
                {
                    return Some((start, None));
                }
            }
            return None;
        }
        if start == lower {
            return None;
        }
        start -= 1;
    }
}

pub fn format_size(bytes: usize) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        if bytes == 1 {
            "1 byte".to_string()
        } else {
            format!("{bytes} bytes")
        }
    } else if kb > 1024.0 {
        format!("{:.1} MB", kb / 1024.0)
    } else {
        format!("{} KB", kb.round() as i64)
    }
}

pub struct Ends<'a> {
    pub start: &'a [u8],
    pub end: &'a [u8],
    pub end_cuts_line: bool,
    pub cut: usize,
}

fn snap_start(bytes: &[u8], bound: usize, whole: bool, tail_start: usize) -> usize {
    if whole {
        return bound;
    }
    if bytes.get(bound) == Some(&b'\n') && bound + 1 < tail_start {
        return bound + 1;
    }
    let line_end = memchr::memrchr(b'\n', &bytes[..bound]).map_or(0, |position| position + 1);
    if line_end > bound / 2 {
        return line_end;
    }
    if bound > 0 && bytes[bound - 1] == b'\r' && bytes.get(bound) == Some(&b'\n') {
        return bound - 1;
    }
    split_character(bytes, bound, false).map_or(bound, |(start, _)| start)
}

fn start_end(bytes: &[u8], limit: usize, count: Option<usize>, whole: bool, tail_start: usize) -> usize {
    let bound = limit.min(bytes.len());
    if bound == 0 {
        return 0;
    }
    let Some(count) = count else {
        return snap_start(bytes, bound, whole, tail_start);
    };
    let mut end = 0usize;
    for _ in 0..count {
        let next = memchr::memchr(b'\n', &bytes[end..]).map(|offset| end + offset);
        match next {
            Some(next) if next < bound => end = next + 1,
            _ => return snap_start(bytes, bound, whole, tail_start),
        }
    }
    end
}

fn snap_end(bytes: &[u8], min_from: usize) -> usize {
    if min_from == 0 || bytes[min_from - 1] == b'\n' {
        return min_from;
    }
    let line_start = memchr::memchr(b'\n', &bytes[min_from..]).map_or(0, |position| min_from + position + 1);
    if line_start > 0 && line_start < bytes.len() && (line_start - min_from) < (bytes.len() - min_from) / 2 {
        return line_start;
    }
    split_character(bytes, min_from, false).map_or(min_from, |(_, end)| end.unwrap_or(min_from))
}

fn end_start(bytes: &[u8], from: usize, count: Option<usize>) -> usize {
    let min_from = from.min(bytes.len());
    if count == Some(0) || min_from >= bytes.len() {
        return bytes.len();
    }
    let Some(count) = count else {
        return snap_end(bytes, min_from);
    };
    let mut start = bytes.len() - usize::from(bytes.last() == Some(&b'\n'));
    for _ in 0..count {
        let previous = if start > 0 {
            memchr::memrchr(b'\n', &bytes[..start]).map(|position| position as isize)
        } else {
            None
        };
        if previous.is_none() || previous.is_some_and(|position| position < min_from as isize - 1) {
            return snap_end(bytes, min_from);
        }
        start = previous.unwrap_or(0) as usize;
    }
    start + 1
}

pub fn keep_ends<'a>(
    head: &'a [u8],
    tail: &'a [u8],
    tail_from: usize,
    size: usize,
    max_bytes: usize,
    max_lines: Option<usize>,
) -> Ends<'a> {
    let head_size = size.min(max_bytes.div_ceil(2));
    let tail_start = size.saturating_sub(max_bytes / 2);
    let start_len = start_end(
        head,
        head_size,
        max_lines.map(|lines| lines.div_ceil(2)),
        head_size == size,
        tail_start,
    );
    let start = &head[..start_len.min(head.len())];
    let from = end_start(tail, tail_start.saturating_sub(tail_from), max_lines.map(|lines| lines / 2));
    let end = &tail[from.min(tail.len())..];
    let end_cuts_line = !end.is_empty() && tail_from + from > 0 && tail.get(from.saturating_sub(1)).is_some_and(|byte| *byte != b'\n');
    let cut = size.saturating_sub(start.len() + end.len());
    Ends {
        start,
        end,
        end_cuts_line,
        cut,
    }
}

pub fn cut_note(ends: &Ends<'_>, total: Option<usize>, saved: &str) -> String {
    let size = format_size(ends.cut);
    let Some(total) = total else {
        return format!("[{size} cut; {saved}]");
    };
    let first = newlines_in(ends.start) + 1;
    let end_lines = newlines_in(ends.end) + usize::from(!ends.end.is_empty() && ends.end.last() != Some(&b'\n'));
    let last = total.saturating_sub(end_lines) + usize::from(ends.end_cuts_line);
    let partly = (!ends.start.is_empty() && ends.start.last() != Some(&b'\n')) || ends.end_cuts_line;
    let range = if first == last {
        format!("line {first}")
    } else {
        format!("lines {first}-{last}")
    };
    format!(
        "[{}{} of {} cut ({}); {}]",
        if partly { "part of " } else { "" },
        range,
        total,
        size,
        saved
    )
}

fn tool_file_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    let timestamp = crate::types::now_ms().max(0) as u64;
    let time = (timestamp << 12).wrapping_add(counter) & 0xffff_ffff_ffff;
    let mut bytes = [0u8; 14];
    let _ = crate::types::read_urandom(&mut bytes);
    let mut suffix = String::with_capacity(14);
    for byte in bytes {
        suffix.push(CHARS[(byte as usize) % 62] as char);
    }
    format!("tool_{time:012x}{suffix}")
}

/// Save the complete output and render the head + cut note + tail preview.
pub fn truncate_to(text: &str, limits: &Limits, data_root: &std::path::Path) -> Truncated {
    truncate_to_options(text, Some(limits.max_lines), limits.max_bytes, data_root)
}

/// [`truncate_to`] with optional line cap (`None` disables line capping, as
/// upstream `maxLines: null` for Code Mode shell output re-reads).
pub fn truncate_to_options(text: &str, max_lines: Option<usize>, max_bytes: usize, data_root: &std::path::Path) -> Truncated {
    let total_lines = count_lines(text);
    if max_lines.is_none_or(|max_lines| total_lines <= max_lines) && text.len() <= max_bytes {
        return Truncated {
            text: text.to_owned(),
            truncated: false,
            output_path: None,
            failure: None,
        };
    }
    let directory = data_root.join(DIRECTORY);
    let path = directory.join(tool_file_name());
    let failure = std::fs::create_dir_all(&directory)
        .and_then(|_| {
            let mut file = std::fs::File::create(&path)?;
            file.write_all(text.as_bytes())
        })
        .err()
        .map(|error| error.to_string());
    let saved = match &failure {
        None => format!("full output saved to {}", path.display()),
        Some(error) => format!("full output could not be saved: {error}"),
    };
    let bytes = text.as_bytes();
    let ends = keep_ends(bytes, bytes, 0, bytes.len(), max_bytes, max_lines);
    let parts = [
        String::from_utf8_lossy(ends.start).into_owned(),
        cut_note(&ends, Some(total_lines), &saved),
        String::from_utf8_lossy(ends.end).into_owned(),
    ];
    let shown = parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| {
            let trimmed = part.strip_suffix("\r\n").or_else(|| part.strip_suffix('\n')).unwrap_or(part);
            trimmed.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Truncated {
        text: shown,
        truncated: true,
        output_path: failure.is_none().then_some(path),
        failure,
    }
}

pub fn truncate(text: &str, directory: &str) -> Truncated {
    truncate_to(text, &limits_for(directory), &crate::session::global_data_root())
}

/// Model-facing text of [`truncate`] (upstream `ToolOutput.truncateText`).
pub fn truncate_text(text: &str, directory: &str) -> String {
    truncate(text, directory).text
}

fn mime_extension(mime: &str) -> String {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let extension = match base.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "application/zip" => "zip",
        _ => "",
    };
    if extension.is_empty() {
        String::new()
    } else {
        format!(".{extension}")
    }
}

/// Save bytes the model cannot receive inline into the retained tool-output
/// directory (upstream `ToolOutput.save(bytes, extension)`).
pub fn save(bytes: &[u8], extension: &str) -> Result<PathBuf, String> {
    let directory = crate::session::global_data_root().join(DIRECTORY);
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let path = directory.join(format!("{}{}", tool_file_name(), extension));
    std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
    Ok(path)
}

/// Save a `data:<mime>;base64,...` attachment and return its path.
pub fn save_data_uri(uri: &str, mime_hint: Option<&str>) -> Result<PathBuf, String> {
    let rest = uri.strip_prefix("data:").unwrap_or(uri);
    let (mime, encoded) = rest
        .split_once(";base64,")
        .unwrap_or((mime_hint.unwrap_or("application/octet-stream"), rest));
    let bytes = crate::session::base64_decode(encoded).ok_or_else(|| "invalid base64 attachment".to_string())?;
    save(&bytes, &mime_extension(mime_hint.unwrap_or(mime)))
}

pub fn truncate_with_limits(text: &str, limits: &Limits) -> Truncated {
    truncate_to(text, limits, &crate::session::global_data_root())
}

/// Apply truncation to a tool result text and merge its metadata into
/// `existing` (when present).
pub fn apply_to_metadata(text: String, directory: &str, existing: Option<Value>) -> (String, Option<Value>) {
    let limits = limits_for(directory);
    let result = if count_lines(&text) <= limits.max_lines && text.len() <= limits.max_bytes {
        Truncated {
            text,
            truncated: false,
            output_path: None,
            failure: None,
        }
    } else {
        truncate_to(&text, &limits, &crate::session::global_data_root())
    };
    let mut metadata = match existing {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let prior_truncated = metadata.get("truncated").and_then(Value::as_bool).unwrap_or(false);
    metadata.insert("truncated".to_string(), json!(result.truncated || prior_truncated));
    if let Some(path) = result.output_path {
        metadata.insert("outputPath".to_string(), json!(path.display().to_string()));
    }
    let metadata = if metadata.is_empty() { None } else { Some(Value::Object(metadata)) };
    (result.text, metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opencode-tool-output-{name}-{}", crate::types::gen_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keeps_start_and_end_lines_around_one_cut_marker() {
        let root = temp_root("lines");
        let lines: Vec<String> = (1..=100).map(|index| format!("line {index}")).collect();
        let full = lines.join("\n");
        let result = truncate_to(
            &full,
            &Limits {
                max_lines: 10,
                max_bytes: 100_000,
            },
            &root,
        );
        assert!(result.truncated);
        let path = result.output_path.expect("saved path");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
        let cut = lines[5..95].join("\n").len() + 1;
        let expected = [
            lines[..5].join("\n"),
            format!("[lines 6-95 of 100 cut ({cut} bytes); full output saved to {}]", path.display()),
            lines[95..].join("\n"),
        ]
        .join("\n\n");
        assert_eq!(result.text, expected);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn cuts_single_long_line_on_utf8_boundaries() {
        let root = temp_root("bytes");
        let limits = Limits {
            max_lines: 100,
            max_bytes: 1_000,
        };
        let long = truncate_to(&format!("{}{}", "a".repeat(3000), "b".repeat(3000)), &limits, &root);
        assert!(long.text.starts_with(&format!(
            "{}\n\n[part of line 1 of 1 cut (5 KB); full output saved to ",
            "a".repeat(500)
        )));
        assert!(long.text.ends_with(&"b".repeat(500)));
        let emoji = truncate_to(&"😀".repeat(1000), &limits, &root);
        assert!(
            emoji
                .text
                .starts_with(&format!("{}\n\n[part of line 1 of 1 cut (3 KB);", "😀".repeat(125)))
        );
        assert!(emoji.text.ends_with(&"😀".repeat(125)));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn handles_small_limits_and_crlf() {
        let root = temp_root("small");
        let zero = truncate_to(
            "secret",
            &Limits {
                max_lines: 0,
                max_bytes: 1_000,
            },
            &root,
        );
        assert!(zero.text.starts_with("[line 1 of 1 cut (6 bytes); full output saved to "));
        let two = truncate_to(
            "one\ntwo\nthree",
            &Limits {
                max_lines: 2,
                max_bytes: 1_000,
            },
            &root,
        );
        assert!(two.text.starts_with("one\n\n[line 2 of 3 cut (4 bytes);"));
        assert!(two.text.ends_with("\n\nthree"));
        let crlf = truncate_to(
            "one\r\ntwo\r\nthree\r\nfour",
            &Limits {
                max_lines: 2,
                max_bytes: 1_000,
            },
            &root,
        );
        assert!(crlf.text.starts_with("one\n\n[lines 2-3 of 4 cut (12 bytes);"));
        assert!(crlf.text.ends_with("\n\nfour"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn keep_ends_without_max_lines_ignores_line_limit_and_cuts_on_bytes() {
        let mut full = String::new();
        for i in 1..=5_000 {
            full.push_str(&format!("l{i:04}\n"));
        }
        let bytes = full.as_bytes();
        let max_bytes = 13_200usize;
        let tail_from = bytes.len() - max_bytes / 2 - 3;
        let ends = keep_ends(
            &bytes[..max_bytes / 2 + 3],
            &bytes[tail_from..],
            tail_from,
            bytes.len(),
            max_bytes,
            None,
        );
        assert_eq!(newlines_in(ends.start), 1_100);
        assert_eq!(newlines_in(ends.end), 1_100);
        assert!(!ends.end_cuts_line);
    }
}

//! Port of upstream v2.6 `core/src/session/asset.ts` + `util/src/media.ts`
//! for the session asset index (`GET /api/experimental/session/:id/asset`).
//!
//! Scans durable messages, extracts the image/video/audio/document drafts
//! they show (attachments, tool files, documents read/written, generated
//! notices, completed reply mentions), checks local files, resolves stored
//! blob ids, and persists rows in `session_asset` with upstream diff
//! semantics. The route and event hooks share [`sync_session_assets`].

use crate::session::{Engine, lock_unpoisoned};
use crate::storage::{SessionAssetDiff, SessionAssetRow};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const SLOTS: i64 = 1_000_000;
const GENERATORS: &[&str] = &[
    "generate_image",
    "experimental_image_generate",
    "generate_video",
    "experimental_video_generate",
];

const ASSET_EXTENSIONS: &[(&str, &str)] = &[
    (".avif", "image/avif"),
    (".bmp", "image/bmp"),
    (".gif", "image/gif"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".ico", "image/x-icon"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
    (".webp", "image/webp"),
    (".avi", "video/x-msvideo"),
    (".m4v", "video/mp4"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp4", "video/mp4"),
    (".ogv", "video/ogg"),
    (".webm", "video/webm"),
    (".aac", "audio/aac"),
    (".aif", "audio/aiff"),
    (".aiff", "audio/aiff"),
    (".caf", "audio/x-caf"),
    (".flac", "audio/flac"),
    (".m4a", "audio/mp4"),
    (".mp3", "audio/mpeg"),
    (".oga", "audio/ogg"),
    (".ogg", "audio/ogg"),
    (".opus", "audio/ogg"),
    (".wav", "audio/wav"),
    (".weba", "audio/webm"),
    (".doc", "application/msword"),
    (".docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    (".epub", "application/epub+zip"),
    (".key", "application/vnd.apple.keynote"),
    (".numbers", "application/vnd.apple.numbers"),
    (".odp", "application/vnd.oasis.opendocument.presentation"),
    (".ods", "application/vnd.oasis.opendocument.spreadsheet"),
    (".odt", "application/vnd.oasis.opendocument.text"),
    (".pages", "application/vnd.apple.pages"),
    (".pdf", "application/pdf"),
    (".ppt", "application/vnd.ms-powerpoint"),
    (".pptx", "application/vnd.openxmlformats-officedocument.presentationml.presentation"),
    (".rtf", "application/rtf"),
    (".xls", "application/vnd.ms-excel"),
    (".xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
    (".zip", "application/zip"),
];

fn is_document_mime(mime: &str) -> bool {
    if matches!(
        mime,
        "application/x-iwork-pages-sffpages"
            | "application/x-iwork-numbers-sffnumbers"
            | "application/x-iwork-keynote-sffkey"
            | "application/x-iwork-keynote-sffkeynote"
            | "application/x-zip-compressed"
            | "text/rtf"
    ) {
        return true;
    }
    ASSET_EXTENSIONS
        .iter()
        .any(|(_, candidate)| candidate.starts_with("application/") && *candidate == mime)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Posix,
    Win,
}

fn flavor_for(path: &str) -> Flavor {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'/' || bytes[2] == b'\\');
    if drive || path.starts_with("\\\\") {
        Flavor::Win
    } else {
        Flavor::Posix
    }
}

fn is_separator(flavor: Flavor, ch: char) -> bool {
    ch == '/' || (flavor == Flavor::Win && ch == '\\')
}

fn is_absolute(flavor: Flavor, path: &str) -> bool {
    match flavor {
        Flavor::Posix => path.starts_with('/'),
        Flavor::Win => {
            let b = path.as_bytes();
            (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')) || path.starts_with("\\\\")
        }
    }
}

fn basename(flavor: Flavor, path: &str) -> String {
    let trimmed = path.trim_end_matches(|c| is_separator(flavor, c));
    if trimmed.is_empty() {
        return String::new();
    }
    let idx = trimmed.char_indices().rev().find(|(_, c)| is_separator(flavor, *c)).map(|(i, _)| i);
    match idx {
        Some(i) => trimmed[i + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

fn extname(flavor: Flavor, path: &str) -> String {
    let base = basename(flavor, path);
    let Some(idx) = base.rfind('.') else {
        return String::new();
    };
    if idx == 0 {
        return String::new();
    }
    base[idx..].to_string()
}

fn normalize_posix(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                    } else if !absolute {
                        parts.push("..");
                    }
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if absolute {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn normalize(flavor: Flavor, path: &str) -> String {
    match flavor {
        Flavor::Posix => normalize_posix(path),
        Flavor::Win => {
            let drive = {
                let b = path.as_bytes();
                if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                    Some(&path[..2])
                } else {
                    None
                }
            };
            let rest = drive.map(|_| &path[2..]).unwrap_or(path);
            let absolute = rest.starts_with('/') || rest.starts_with('\\');
            let mut parts: Vec<&str> = Vec::new();
            for segment in rest.split(['/', '\\']) {
                match segment {
                    "" | "." => {}
                    ".." => {
                        if let Some(last) = parts.last() {
                            if *last != ".." {
                                parts.pop();
                            } else if !absolute {
                                parts.push("..");
                            }
                        } else if !absolute {
                            parts.push("..");
                        }
                    }
                    other => parts.push(other),
                }
            }
            let joined = parts.join("\\");
            match drive {
                Some(drive) => format!("{drive}{}{joined}", if absolute || joined.is_empty() { "\\" } else { "" }),
                None => {
                    if absolute {
                        format!("\\{joined}")
                    } else if joined.is_empty() {
                        ".".to_string()
                    } else {
                        joined
                    }
                }
            }
        }
    }
}

fn resolve_path(flavor: Flavor, directory: &str, file: &str) -> String {
    if is_absolute(flavor, file) {
        normalize(flavor, file)
    } else {
        let sep = if flavor == Flavor::Win { "\\" } else { "/" };
        normalize(
            flavor,
            &format!("{}{sep}{file}", directory.trim_end_matches(|c| is_separator(flavor, c))),
        )
    }
}

fn join_path(flavor: Flavor, base: &str, rest: &str) -> String {
    let rest = rest.trim_start_matches(|c| is_separator(flavor, c));
    let sep = if flavor == Flavor::Win { "\\" } else { "/" };
    let base_trimmed = base.trim_end_matches(|c| is_separator(flavor, c));
    if rest.is_empty() {
        normalize(flavor, base_trimmed)
    } else {
        normalize(flavor, &format!("{base_trimmed}{sep}{rest}"))
    }
}

fn relative_path(flavor: Flavor, from: &str, to: &str) -> String {
    match flavor {
        Flavor::Posix => {
            let from_n = normalize_posix(from);
            let to_n = normalize_posix(to);
            let from_abs = from_n.starts_with('/');
            let to_abs = to_n.starts_with('/');
            if from_abs != to_abs {
                return to_n;
            }
            let from_parts: Vec<&str> = from_n.split('/').filter(|s| !s.is_empty()).collect();
            let to_parts: Vec<&str> = to_n.split('/').filter(|s| !s.is_empty()).collect();
            let mut common = 0;
            while common < from_parts.len() && common < to_parts.len() && from_parts[common] == to_parts[common] {
                common += 1;
            }
            let mut out: Vec<String> = Vec::new();
            for _ in common..from_parts.len() {
                out.push("..".to_string());
            }
            for part in &to_parts[common..] {
                out.push((*part).to_string());
            }
            if out.is_empty() { ".".to_string() } else { out.join("/") }
        }
        Flavor::Win => {
            let from_n = normalize_path_win_relative_input(from);
            let to_n = normalize(flavor, to);
            let from_parts: Vec<&str> = from_n.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
            let to_parts: Vec<&str> = to_n.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
            let mut common = 0;
            while common < from_parts.len() && common < to_parts.len() && from_parts[common] == to_parts[common] {
                common += 1;
            }
            let mut out: Vec<String> = Vec::new();
            for _ in common..from_parts.len() {
                out.push("..".to_string());
            }
            for part in &to_parts[common..] {
                out.push((*part).to_string());
            }
            if out.is_empty() { ".".to_string() } else { out.join("\\") }
        }
    }
}

fn normalize_path_win_relative_input(input: &str) -> String {
    normalize(Flavor::Win, input)
}

fn network_path(file: &str) -> bool {
    file.starts_with("//") || file.starts_with("\\\\")
}

fn reachable(file: &str, directory: &str, flavor: Flavor) -> bool {
    if !network_path(file) {
        return true;
    }
    let relative = relative_path(flavor, directory, file);
    network_path(directory) && !relative.starts_with("..") && !is_absolute(flavor, &relative)
}

fn asset_mime(name: &str, flavor: Flavor) -> Option<&'static str> {
    let ext = extname(flavor, name).to_ascii_lowercase();
    ASSET_EXTENSIONS
        .iter()
        .find(|(extension, _)| *extension == ext)
        .map(|(_, mime)| *mime)
}

fn asset_type(mime: &str, name: Option<&str>) -> Option<&'static str> {
    let core = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if core.starts_with("image/") {
        return Some("image");
    }
    if core.starts_with("video/") {
        return Some("video");
    }
    if core.starts_with("audio/") {
        return Some("audio");
    }
    if is_document_mime(&core) {
        return Some("document");
    }
    if !core.is_empty() && core != "application/octet-stream" {
        return None;
    }
    let sniffed = name.and_then(|name| asset_mime(name, flavor_for(name)))?;
    asset_type(sniffed, None)
}

fn is_media_ref(uri: &str) -> bool {
    match uri.strip_prefix("media:") {
        Some(hash) => hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        None => false,
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn file_url_path(mention: &str) -> Option<String> {
    if !mention.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:")) {
        return None;
    }
    if mention.contains('#') {
        return None;
    }
    let rest = &mention[5..];
    let raw_path = if let Some(after) = rest.strip_prefix("//") {
        after.strip_prefix('/').map(|p| format!("/{p}"))?
    } else {
        rest.to_string()
    };
    let path_only = raw_path.split('?').next().unwrap_or("");
    let decoded = percent_decode(path_only)?;
    let decoded = if decoded.len() >= 4
        && decoded.starts_with('/')
        && decoded.as_bytes()[1].is_ascii_alphabetic()
        && decoded.as_bytes()[2] == b':'
        && (decoded.as_bytes()[3] == b'/' || decoded.as_bytes()[3] == b'\\')
    {
        decoded[1..].to_string()
    } else {
        decoded
    };
    Some(decoded)
}

fn local_file(uri: &str, directory: &str) -> Option<String> {
    let path = file_url_path(uri)?;
    Some(resolve_path(flavor_for(directory), directory, &path))
}

fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let cleaned: String = input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_' | '='))
        .collect();
    crate::session::base64_decode(&cleaned).unwrap_or_default()
}

fn data_uri_base64(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    if header.ends_with(";base64") && !payload.is_empty() {
        Some(payload)
    } else {
        None
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn has_asset_extension(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    for (ext, _) in ASSET_EXTENSIONS {
        let mut search = 0;
        while let Some(rel) = lower[search..].find(ext) {
            let idx = search + rel;
            let after = lower[idx + ext.len()..].chars().next();
            if !after.is_some_and(is_word_char) {
                return true;
            }
            search = idx + 1;
            if search >= lower.len() {
                break;
            }
        }
    }
    false
}

fn strip_fenced_code(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in text.split('\n') {
        if let Some((ch, count)) = fence {
            let run = line.chars().take_while(|c| *c == ch).count();
            if run >= count {
                fence = None;
            }
            continue;
        }
        let mut chars = line.chars();
        if let Some(first) = chars.next()
            && (first == '`' || first == '~')
        {
            let run = 1 + chars.take_while(|c| *c == first).count();
            if run >= 3 {
                fence = Some((first, run));
                continue;
            }
        }
        out.push(line);
    }
    out.join("\n")
}

fn is_sentence_punct(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | ';' | ':' | '!' | '?' | '。' | '、' | '，' | '．' | '；' | '：' | '！' | '？' | '…'
    )
}

fn word_text(raw: &str) -> String {
    let mut text = raw.to_string();
    // Strip a trailing sentence-punctuation run unless the run is preceded
    // by punctuation (upstream lookbehind).
    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    while end > 0 && is_sentence_punct(chars[end - 1]) {
        end -= 1;
    }
    if end < chars.len() && (end == 0 || !is_sentence_punct(chars[end - 1])) {
        text = chars[..end].iter().collect();
    }
    // Strip a closing emphasis-star run not preceded by a star.
    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    while end > 0 && chars[end - 1] == '*' {
        end -= 1;
    }
    if end < chars.len() && (end == 0 || chars[end - 1] != '*') {
        text = chars[..end].iter().collect();
    }
    // Strip an opening emphasis-star run unless a glob follows.
    let chars: Vec<char> = text.chars().collect();
    let mut start = 0;
    while start < chars.len() && chars[start] == '*' {
        start += 1;
    }
    if start > 0 && start < chars.len() && !matches!(chars[start], '*' | '/' | '.' | '\\') {
        text = chars[start..].iter().collect();
    }
    // Strip a leading key=value flag name.
    if let Some(eq) = text.find('=') {
        let key = &text[..eq];
        if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            text = text[eq + 1..].to_string();
        }
    }
    text
}

fn balanced_paren(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'(') {
        return None;
    }
    let mut i = start + 1;
    while i < chars.len() {
        let ch = chars[i];
        if ch == ')' {
            return Some(i + 1);
        }
        if ch.is_whitespace() || matches!(ch, '`' | '"' | '\'' | '(' | '[' | ']' | '<' | '>') {
            return None;
        }
        i += 1;
    }
    None
}

fn is_word_plain(ch: char) -> bool {
    !ch.is_whitespace() && !matches!(ch, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>')
}

fn scan_word_match(chars: &[char], start: usize) -> Option<(String, usize)> {
    let n = chars.len();
    let mut i = start;
    let mut leading = false;
    if chars[i] == '(' {
        if balanced_paren(chars, i).is_none() {
            return None;
        }
        leading = true;
        i += 1;
    }
    let content_start = i;
    let mut last = i;
    while i < n {
        let ch = chars[i];
        if ch == '(' {
            if let Some(end) = balanced_paren(chars, i) {
                i = end;
                last = i;
                continue;
            }
            break;
        }
        if is_word_plain(ch) {
            i += 1;
            last = i;
            continue;
        }
        break;
    }
    if last == content_start && !leading {
        return None;
    }
    if last == content_start {
        // A bare `()`/balanced-paren-only match is valid content.
        if leading {
            let inner_start = start + 1;
            if let Some(end) = balanced_paren(chars, start) {
                if inner_start < end {
                    let content: String = chars[inner_start..end - 1].iter().collect();
                    return Some((word_text(&content), end));
                }
            }
        }
        return None;
    }
    let mut end = last;
    if end < n && chars[end] == ')' {
        end += 1;
    }
    let content: String = chars[content_start..last].iter().collect();
    let _ = leading;
    Some((word_text(&content), end))
}

fn scan_word_matches_in(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '(' || is_word_plain(chars[i]) {
            if let Some((word, end)) = scan_word_match(&chars, i) {
                if !word.is_empty() {
                    out.push(word);
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn push_span(out: &mut Vec<String>, span: &str, backtick: bool) {
    let span = span.trim();
    if span.is_empty() {
        return;
    }
    if span.chars().any(char::is_whitespace) {
        out.push(span.to_string());
        out.extend(scan_word_matches_in(span));
    } else if backtick {
        out.push(span.to_string());
    } else {
        let word = word_text(span);
        if !word.is_empty() {
            out.push(word);
        }
    }
}

fn decode_link_target(target: &str) -> String {
    if target.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:")) {
        target.to_string()
    } else {
        percent_decode(target).unwrap_or_else(|| target.to_string())
    }
}

fn parse_link(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '[' | ']' => break,
            _ => i += 1,
        }
    }
    if chars.get(i) != Some(&']') || chars.get(i + 1) != Some(&'(') {
        return None;
    }
    let target_start = i + 2;
    if chars.get(target_start) == Some(&'<') {
        let mut j = target_start + 1;
        while j < chars.len() && chars[j] != '>' {
            if chars[j] == '<' {
                return None;
            }
            j += 1;
        }
        if chars.get(j) != Some(&'>') || j == target_start + 1 {
            return None;
        }
        if chars.get(j + 1) != Some(&')') {
            return None;
        }
        let target: String = chars[target_start + 1..j].iter().collect();
        return Some((decode_link_target(target.trim()), j + 2));
    }
    let mut p = target_start;
    let mut out = String::new();
    while p < chars.len() {
        let ch = chars[p];
        if ch == '(' {
            p += 1;
            let inner_start = p;
            while p < chars.len() && chars[p] != ')' && chars[p] != '(' {
                p += 1;
            }
            if chars.get(p) != Some(&')') {
                return None;
            }
            out.push('(');
            out.extend(chars[inner_start..p].iter());
            out.push(')');
            p += 1;
        } else if ch == ')' {
            let target = out.trim();
            return Some((decode_link_target(target), p + 1));
        } else {
            out.push(ch);
            p += 1;
        }
    }
    None
}

/// Port of upstream `mentions(line)` (media.ts): link targets, backtick /
/// quote spans, and bare words, with decoded targets and punctuation rules.
fn scan_mentions(line: &str) -> Vec<String> {
    if !has_asset_extension(line) && !line.contains("/`") && !line.contains("\\`") {
        return Vec::new();
    }
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '`' {
                j += 1;
            }
            if j > i + 1 && j < chars.len() {
                let span: String = chars[i + 1..j].iter().collect();
                push_span(&mut out, &span, true);
                i = j + 1;
                continue;
            }
        }
        if ch == '"' || ch == '\'' {
            let prev_boundary = i == 0 || !is_word_char(chars[i - 1]);
            if prev_boundary {
                let mut j = i + 1;
                while j < chars.len() && chars[j] != ch {
                    j += 1;
                }
                let next_boundary = j + 1 >= chars.len() || !is_word_char(chars[j + 1]);
                if j > i + 1 && j < chars.len() && next_boundary {
                    let span: String = chars[i + 1..j].iter().collect();
                    push_span(&mut out, &span, false);
                    i = j + 1;
                    continue;
                }
            }
        }
        if ch == '[' {
            if let Some((target, end)) = parse_link(&chars, i) {
                if !target.is_empty() {
                    out.push(target);
                }
                i = end;
                continue;
            }
        }
        if ch == '(' || is_word_plain(ch) {
            if let Some((word, end)) = scan_word_match(&chars, i) {
                if !word.is_empty() {
                    out.push(word);
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn mention_path(mention: &str, flavor: Flavor, home: Option<&str>) -> Option<String> {
    if mention.contains('*') || mention.contains('?') || mention.starts_with('@') || mention.starts_with('-') {
        return None;
    }
    let file = if mention.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:")) {
        file_url_path(mention)?
    } else {
        mention.to_string()
    };
    if file.is_empty() || network_path(&file) {
        return None;
    }
    let b = file.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\') {
        return (flavor == Flavor::Win).then_some(file);
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() {
        let rest = &file[1..];
        if let Some(colon) = rest.find(':')
            && rest[..colon]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        {
            return None;
        }
    }
    if file == "~" || file.starts_with("~/") || (flavor == Flavor::Win && file.starts_with("~\\")) {
        let home = home?;
        return Some(join_path(flavor, home, &file[1..]));
    }
    Some(file)
}

struct Mention {
    text: String,
    mime: &'static str,
    candidates: Vec<String>,
}

fn split_stitched_parts(file: &str) -> Vec<String> {
    let stripped = {
        let b = file.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            &file[2..]
        } else {
            file
        }
    };
    stripped
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .map(str::to_string)
        .collect()
}

fn join_parts(flavor: Flavor, directory: &str, parts: &[String]) -> String {
    let sep = if flavor == Flavor::Win { "\\" } else { "/" };
    let base = directory.trim_end_matches(|c| is_separator(flavor, c));
    if parts.is_empty() {
        normalize(flavor, base)
    } else {
        normalize(flavor, &format!("{base}{sep}{}", parts.join(sep)))
    }
}

fn stitched(file: &str, directory: &str, flavor: Flavor) -> Vec<String> {
    let relative = relative_path(flavor, directory, file);
    if is_absolute(flavor, file) && !relative.starts_with("..") && !is_absolute(flavor, &relative) {
        return Vec::new();
    }
    let parts = split_stitched_parts(file);
    let dir_base = basename(flavor, directory);
    let project = if parts.len() > 1 {
        parts[..parts.len() - 1].iter().rposition(|part| *part == dir_base)
    } else {
        None
    };
    let mut out = Vec::new();
    if is_absolute(flavor, file) {
        out.push(join_parts(flavor, directory, &parts));
    }
    if let Some(index) = project {
        out.push(join_parts(flavor, directory, &parts[index + 1..]));
    }
    out
}

fn mentioned_assets(texts: &[String], directory: &str, home: Option<&str>) -> Vec<Vec<Mention>> {
    let flavor = flavor_for(directory);
    let mut folder: Option<String> = None;
    texts
        .iter()
        .map(|text| {
            let cleaned = strip_fenced_code(text);
            let mut found: Vec<Mention> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for line in cleaned.split('\n') {
                for mention in scan_mentions(line) {
                    let Some(file) = mention_path(&mention, flavor, home) else {
                        continue;
                    };
                    let Some(mime) = asset_mime(&file, flavor) else {
                        if is_absolute(flavor, &file) && (mention.ends_with('/') || mention.ends_with('\\')) {
                            folder = Some(file);
                        }
                        continue;
                    };
                    if network_path(&file) {
                        continue;
                    }
                    let mut candidates: Vec<String> = Vec::new();
                    if let Some(folder) = &folder {
                        if !is_absolute(flavor, &file) {
                            candidates.push(join_path(flavor, folder, &file));
                        }
                    }
                    candidates.push(resolve_path(flavor, directory, &file));
                    candidates.extend(stitched(&file, directory, flavor));
                    let mut deduped: Vec<String> = Vec::new();
                    for candidate in candidates {
                        if !deduped.contains(&candidate) {
                            deduped.push(candidate);
                        }
                    }
                    if seen.insert(file) {
                        found.push(Mention {
                            text: mention,
                            mime,
                            candidates: deduped,
                        });
                    }
                }
            }
            found
        })
        .collect()
}

fn ordinal(part: i64, item: i64) -> i64 {
    part * SLOTS + item
}

struct Draft {
    slot: String,
    position: i64,
    source: &'static str,
    kind: &'static str,
    mime: String,
    name: Option<String>,
    call_id: Option<String>,
    hash: Option<String>,
    bytes: Option<usize>,
    candidates: Option<Vec<String>>,
    text: Option<String>,
}

fn json_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn generated_notice(text: &str, metadata: Option<&Value>) -> Vec<Draft> {
    let Some(metadata) = metadata else {
        return Vec::new();
    };
    let source = metadata.get("source").and_then(Value::as_str).unwrap_or("");
    if !GENERATORS.contains(&source) || metadata.get("state").and_then(Value::as_str) != Some("completed") {
        return Vec::new();
    }
    let images = parse_generated_images(text);
    let paths = if let Some(images) = images.clone() {
        images
    } else {
        parse_generated_videos(text)
    };
    if paths.is_empty() {
        return Vec::new();
    }
    let generated_images = images.is_some();
    paths
        .into_iter()
        .enumerate()
        .filter(|(_, file)| {
            let b = file.as_bytes();
            file.starts_with('/') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
        })
        .map(|(index, file)| {
            let named = asset_mime(&file, flavor_for(&file));
            let mime = match named {
                Some(m) if asset_type(m, None) != Some("document") => m.to_string(),
                _ => {
                    if generated_images {
                        "image/png".to_string()
                    } else {
                        "video/mp4".to_string()
                    }
                }
            };
            let kind = asset_type(&mime, None).unwrap_or("document");
            Draft {
                slot: format!("generated:{index}"),
                position: ordinal(0, index as i64),
                source: "generated",
                kind,
                mime,
                name: None,
                call_id: None,
                hash: None,
                bytes: None,
                candidates: Some(vec![file]),
                text: None,
            }
        })
        .collect()
}

fn parse_saved_prefix(line: &str) -> Option<usize> {
    // Returns the byte offset just after the `Saved ...: ` prefix (the
    // upstream regex is not anchored at line start).
    let saved = line.find("Saved ")?;
    let rest = &line[saved + 6..];
    if let Some(after) = rest.strip_prefix("image: ") {
        return Some(line.len() - after.len());
    }
    let digits_end = rest
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, c)| i + c.len_utf8())?;
    if digits_end == 0 {
        return None;
    }
    let after_digits = &rest[digits_end..];
    if let Some(after_images) = after_digits.strip_prefix(" images: ") {
        return Some(line.len() - after_images.len());
    }
    if let Some(after_of) = after_digits.strip_prefix(" of ") {
        let total_end = after_of
            .char_indices()
            .take_while(|(_, c)| c.is_ascii_digit())
            .last()
            .map(|(i, c)| i + c.len_utf8())?;
        if total_end == 0 {
            return None;
        }
        if let Some(after_images) = after_of[total_end..].strip_prefix(" images: ") {
            return Some(line.len() - after_images.len());
        }
    }
    None
}

fn parse_generated_images(text: &str) -> Option<Vec<String>> {
    for line in text.split('\n') {
        let Some(prefix_end) = parse_saved_prefix(line) else {
            continue;
        };
        let rest = &line[prefix_end..];
        let mut search = 0;
        while let Some(rel) = rest[search..].find(" (") {
            let open = search + rel;
            let path = &rest[..open];
            if path.is_empty() {
                search = open + 2;
                continue;
            }
            let after_open = &rest[open + 2..];
            let Some(close_rel) = after_open.find(')') else {
                break;
            };
            let model = &after_open[..close_rel];
            if !model.is_empty() && !model.contains('(') && !model.contains('\r') && !model.contains('\n') {
                let after_close = &after_open[close_rel + 1..];
                if after_close == "." || after_close.starts_with("; stopped at ") {
                    return Some(path.split(", ").map(str::to_string).collect());
                }
            }
            search = open + 2;
        }
    }
    None
}

fn parse_generated_videos(text: &str) -> Vec<String> {
    for line in text.split('\n') {
        let Some(saved) = line.find("Saved ") else {
            continue;
        };
        let after_saved = &line[saved + 6..];
        let rest = if let Some(after) = after_saved.strip_prefix("video: ") {
            Some(after)
        } else {
            let digits_end = after_saved
                .char_indices()
                .take_while(|(_, c)| c.is_ascii_digit())
                .last()
                .map(|(i, c)| i + c.len_utf8());
            match digits_end {
                Some(end) if end > 0 => after_saved[end..].strip_prefix(" videos: "),
                _ => None,
            }
        };
        if let Some(rest) = rest
            && let Some(paths) = rest.strip_suffix('.')
            && !paths.is_empty()
        {
            return paths.split(", ").map(str::to_string).collect();
        }
    }
    Vec::new()
}

fn is_generator_name(name: &str) -> bool {
    GENERATORS.contains(&name)
}

fn parse_attachments(metadata: Option<&Value>, directory: &str, out: &mut Vec<Draft>) {
    let Some(entries) = metadata.and_then(|m| m.get("attachments")).and_then(Value::as_array) else {
        return;
    };
    let flavor = flavor_for(directory);
    for (index, entry) in entries.iter().enumerate() {
        let (Some(name), Some(mime), Some(path)) = (json_str(entry, "name"), json_str(entry, "mime"), json_str(entry, "path")) else {
            continue;
        };
        let named = if mime == "text/plain" { asset_mime(name, flavor) } else { None };
        let final_mime = match named {
            Some("application/rtf") => "application/rtf",
            Some("image/svg+xml") => "image/svg+xml",
            _ => mime,
        };
        let Some(kind) = asset_type(final_mime, Some(name)) else {
            continue;
        };
        out.push(Draft {
            slot: format!("attachment:{index}"),
            position: ordinal(1, index as i64),
            source: "user",
            kind,
            mime: final_mime.to_string(),
            name: Some(name.to_string()),
            call_id: None,
            hash: None,
            bytes: None,
            candidates: Some(vec![resolve_path(flavor, directory, path)]),
            text: None,
        });
    }
}

fn message_drafts(message: &Value, directory: &str, home: Option<&str>) -> Vec<Draft> {
    let ty = message.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "user" {
        let mut out = Vec::new();
        if let Some(files) = message.get("files").and_then(Value::as_array) {
            for (index, file) in files.iter().enumerate() {
                let Some(mime) = json_str(file, "mime") else {
                    continue;
                };
                let name = json_str(file, "name").map(str::to_string);
                let Some(kind) = asset_type(mime, name.as_deref()) else {
                    continue;
                };
                let (hash, bytes) = if let Some(uri) = json_str(file, "uri") {
                    if let Some(hash) = uri.strip_prefix("media:") {
                        (hash.to_string(), None)
                    } else {
                        continue;
                    }
                } else if let Some(data) = json_str(file, "data") {
                    let bytes = decode_base64_lenient(data);
                    (crate::storage::sha256_hex(&bytes), Some(bytes.len()))
                } else {
                    continue;
                };
                let from = file
                    .get("source")
                    .filter(|source| source.get("type").and_then(Value::as_str) == Some("uri"))
                    .and_then(|source| source.get("uri").and_then(Value::as_str))
                    .and_then(|uri| local_file(uri, directory));
                out.push(Draft {
                    slot: format!("file:{index}"),
                    position: ordinal(0, index as i64),
                    source: "user",
                    kind,
                    mime: mime.to_string(),
                    name,
                    call_id: None,
                    hash: Some(hash),
                    bytes,
                    candidates: from.map(|path| vec![path]),
                    text: None,
                });
            }
        }
        parse_attachments(message.get("metadata"), directory, &mut out);
        return out;
    }
    if ty == "synthetic" {
        return generated_notice(message.get("text").and_then(Value::as_str).unwrap_or(""), message.get("metadata"));
    }
    if ty != "assistant" {
        return Vec::new();
    }
    let flavor = flavor_for(directory);
    let resolve_name = |name: &str| -> Option<String> {
        if name == "~" || name.starts_with("~/") || (flavor == Flavor::Win && name.starts_with("~\\")) {
            let home = home?;
            return Some(join_path(flavor, home, &name[1..]));
        }
        if is_env_path(name) || name.contains("://") {
            return None;
        }
        Some(resolve_path(flavor, directory, name))
    };
    let empty_content = Vec::new();
    let content = message.get("content").and_then(Value::as_array).unwrap_or(&empty_content);
    let mut out: Vec<Draft> = Vec::new();
    for (at, part) in content.iter().enumerate() {
        if part.get("type").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(state) = part.get("state") else {
            continue;
        };
        if state.get("status").and_then(Value::as_str) != Some("completed") {
            continue;
        }
        let input = state.get("input");
        let named = ["path", "filePath", "file_path"]
            .iter()
            .find_map(|key| input.and_then(|input| input.get(*key)).and_then(Value::as_str));
        let part_name = part.get("name").and_then(Value::as_str).unwrap_or("");
        let part_id = part.get("id").and_then(Value::as_str).unwrap_or("");
        let source = if is_generator_name(part_name) { "generated" } else { "tool" };
        let empty_items = Vec::new();
        let items = state.get("content").and_then(Value::as_array).unwrap_or(&empty_items);
        let nested: Vec<(usize, String, String)> = if part_name == "execute" {
            state
                .pointer("/metadata/toolCalls")
                .and_then(Value::as_array)
                .map(|calls| {
                    calls
                        .iter()
                        .enumerate()
                        .filter_map(|(index, call)| {
                            let tool = call.get("tool").and_then(Value::as_str)?;
                            if tool != "read" && tool != "write" {
                                return None;
                            }
                            if call.get("status").and_then(Value::as_str) != Some("completed") {
                                return None;
                            }
                            let path = call.pointer("/input/path").and_then(Value::as_str)?;
                            Some((index, tool.to_string(), path.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let reads: HashSet<String> = nested
            .iter()
            .filter(|(_, tool, _)| tool == "read")
            .map(|(_, _, path)| path.clone())
            .collect();
        let direct = if part_name == "read" { named.and_then(resolve_name) } else { None };
        let mut file_drafts: Vec<Draft> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if item.get("type").and_then(Value::as_str) != Some("file") {
                continue;
            }
            let mime = item.get("mime").and_then(Value::as_str).unwrap_or("");
            let name = item.get("name").and_then(Value::as_str).map(str::to_string);
            let Some(kind) = asset_type(mime, name.as_deref()) else {
                continue;
            };
            let target = if let Some(name) = &name {
                if reads.contains(name) { resolve_name(name) } else { direct.clone() }
            } else {
                direct.clone()
            };
            let mut draft = Draft {
                slot: format!("tool:{part_id}:{index}"),
                position: ordinal(at as i64, index as i64),
                source,
                kind,
                mime: mime.to_string(),
                name,
                call_id: Some(part_id.to_string()),
                hash: None,
                bytes: None,
                candidates: target.map(|path| vec![path]),
                text: None,
            };
            let Some(uri) = item.get("uri").and_then(Value::as_str) else {
                continue;
            };
            if is_media_ref(uri) {
                draft.hash = Some(uri["media:".len()..].to_string());
            } else if let Some(payload) = data_uri_base64(uri) {
                let bytes = decode_base64_lenient(payload);
                draft.hash = Some(crate::storage::sha256_hex(&bytes));
                draft.bytes = Some(bytes.len());
            } else if let Some(file) = local_file(uri, directory) {
                draft.candidates = Some(vec![file]);
            } else {
                continue;
            }
            file_drafts.push(draft);
        }
        let path_draft = |tool: &str, path: &str, index: Option<usize>| -> Option<Draft> {
            let mime = asset_mime(path, flavor)?;
            let kind = asset_type(mime, None)?;
            if tool == "read" && kind != "document" {
                return None;
            }
            let target = resolve_name(path)?;
            let base_slot = if tool == "read" {
                format!("read:{part_id}")
            } else {
                format!("written:{part_id}")
            };
            let slot = match index {
                Some(index) => format!("{base_slot}:{index}"),
                None => base_slot,
            };
            Some(Draft {
                slot,
                position: ordinal(at as i64, items.len() as i64 + index.unwrap_or(0) as i64),
                source: if tool == "read" { "tool" } else { "written" },
                kind,
                mime: mime.to_string(),
                name: None,
                call_id: Some(part_id.to_string()),
                hash: None,
                bytes: None,
                candidates: Some(vec![target]),
                text: None,
            })
        };
        if part_name == "execute" {
            let returned: HashSet<String> = file_drafts.iter().filter_map(|draft| draft.name.clone()).collect();
            out.extend(file_drafts);
            for (index, tool, path) in nested {
                if tool == "read" && returned.contains(&path) {
                    continue;
                }
                if let Some(draft) = path_draft(&tool, &path, Some(index)) {
                    out.push(draft);
                }
            }
        } else if let Some(named) = named
            && part_name == "write"
        {
            out.extend(file_drafts);
            if let Some(draft) = path_draft("write", named, None) {
                out.push(draft);
            }
        } else if let Some(named) = named
            && part_name == "read"
            && file_drafts.is_empty()
        {
            if let Some(draft) = path_draft("read", named, None) {
                out.push(draft);
            }
        } else {
            out.extend(file_drafts);
        }
    }
    if message
        .get("time")
        .and_then(|time| time.get("completed"))
        .filter(|v| !v.is_null())
        .is_none()
    {
        return out;
    }
    let mut texts: Vec<String> = Vec::new();
    let mut text_positions: Vec<usize> = Vec::new();
    for (at, part) in content.iter().enumerate() {
        if part.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = part.get("text").and_then(Value::as_str)
        {
            texts.push(text.to_string());
            text_positions.push(at);
        }
    }
    let mention_groups = mentioned_assets(&texts, directory, home);
    for (part_index, mentions) in mention_groups.into_iter().enumerate() {
        let at = text_positions[part_index];
        for (index, mention) in mentions.into_iter().enumerate() {
            let Some(kind) = asset_type(mention.mime, None) else {
                continue;
            };
            out.push(Draft {
                slot: format!("text:{part_index}:{index}"),
                position: ordinal(at as i64, index as i64),
                source: "reply",
                kind,
                mime: mention.mime.to_string(),
                name: None,
                call_id: None,
                hash: None,
                bytes: None,
                candidates: Some(mention.candidates),
                text: Some(mention.text),
            });
        }
    }
    out
}

fn is_machine_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    let rest: Vec<char> = chars.collect();
    if rest.is_empty() || rest.len() > 62 {
        return false;
    }
    rest.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-') && name != "local"
}

fn is_env_path(name: &str) -> bool {
    let Some(colon) = name.find(':') else {
        return false;
    };
    if colon <= 1 {
        return false;
    }
    let prefix = &name[..colon];
    let rest = &name[colon + 1..];
    if rest.starts_with("//") {
        return false;
    }
    let reserved = prefix == "local"
        || (prefix.starts_with("wrk_")
            && prefix.len() > 4
            && prefix[4..].chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    let machine = is_machine_name(prefix);
    if !reserved && !machine {
        return false;
    }
    let rooted = rest.starts_with('/')
        || rest.starts_with('~')
        || (machine
            && (rest.starts_with('\\') || {
                let b = rest.as_bytes();
                b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
            }));
    rooted
}

fn extract_drafts(message: &Value, directory: &str, home: Option<&str>) -> Vec<Draft> {
    let flavor = flavor_for(directory);
    message_drafts(message, directory, home)
        .into_iter()
        .filter_map(|mut draft| {
            let Some(candidates) = &draft.candidates else {
                return Some(draft);
            };
            let filtered: Vec<String> = candidates
                .iter()
                .filter(|candidate| reachable(candidate, directory, flavor))
                .cloned()
                .collect();
            if !filtered.is_empty() {
                draft.candidates = Some(filtered);
                Some(draft)
            } else if draft.hash.is_some() {
                draft.candidates = None;
                Some(draft)
            } else {
                None
            }
        })
        .collect()
}

fn find_file(candidates: &[String]) -> Option<(String, i64)> {
    for candidate in candidates {
        if let Ok(metadata) = std::fs::metadata(candidate)
            && metadata.is_file()
        {
            return Some((candidate.clone(), metadata.len() as i64));
        }
    }
    None
}

/// Fields shared by the upstream `SessionAsset.Info` wire shape.
pub(crate) fn asset_info(row: &SessionAssetRow) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("id".into(), json!(row.id));
    out.insert("sessionID".into(), json!(row.session_id));
    out.insert("messageID".into(), json!(row.message_id));
    if let Some(call_id) = &row.call_id {
        out.insert("callID".into(), json!(call_id));
    }
    out.insert("source".into(), json!(row.source));
    out.insert("type".into(), json!(row.kind));
    out.insert("mime".into(), json!(row.mime));
    if let Some(name) = &row.name {
        out.insert("name".into(), json!(name));
    }
    out.insert("key".into(), json!(row.key));
    if let Some(blob_id) = &row.blob_id {
        out.insert("blobID".into(), json!(blob_id));
    }
    if let Some(path) = &row.path {
        out.insert("path".into(), json!(path));
    }
    if let Some(environment_id) = &row.environment_id {
        out.insert("environmentID".into(), json!(environment_id));
    }
    if let Some(bytes) = row.bytes {
        out.insert("bytes".into(), json!(bytes));
    }
    if let (Some(width), Some(height)) = (row.width, row.height) {
        out.insert("size".into(), json!({"width": width, "height": height}));
    }
    if let Some(duration_ms) = row.duration_ms {
        out.insert("durationMs".into(), json!(duration_ms));
    }
    if let Some(text) = &row.text {
        out.insert("text".into(), json!(text));
    }
    out.insert("time".into(), json!({"created": row.time_created, "updated": row.time_updated}));
    Value::Object(out)
}

fn asset_boundary_seq(engine: &Engine, session_id: &str) -> Option<i64> {
    let (_, _, revert_message_id) = engine.db.session_asset_context(session_id).ok()??;
    let message_id = revert_message_id?;
    engine.db.message_seq(session_id, &message_id).ok().flatten()
}

fn publish_asset_diff(engine: &Engine, session_id: &str, diff: &SessionAssetDiff) {
    let boundary = asset_boundary_seq(engine, session_id);
    let shown = |row: &SessionAssetRow| boundary.is_none_or(|boundary| row.seq < boundary);
    for row in diff.added.iter().filter(|row| shown(row)) {
        let data = json!({"asset": asset_info(row)});
        let envelope = engine.bus.envelope("session.asset.added", Some(session_id), data);
        engine.bus.publish(envelope);
    }
    for row in diff.updated.iter().filter(|row| shown(row)) {
        let data = json!({"asset": asset_info(row)});
        let envelope = engine.bus.envelope("session.asset.updated", Some(session_id), data);
        engine.bus.publish(envelope);
    }
    for row in diff.removed.iter().filter(|row| shown(row)) {
        let data = json!({"assetID": row.id});
        let envelope = engine.bus.envelope("session.asset.removed", Some(session_id), data);
        engine.bus.publish(envelope);
    }
}

/// Re-index a session into `session_asset`, resolve files/blobs, persist
/// row diffs, and publish visible `session.asset.*` events.
static ASSET_SYNC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn sync_session_assets(engine: &Engine, session_id: &str) -> anyhow::Result<()> {
    let _sync = ASSET_SYNC_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let Some((directory, workspace_id, _)) = engine.db.session_asset_context(session_id)? else {
        return Ok(());
    };
    let env_available = workspace_id.is_none();
    let env_id = workspace_id.clone().unwrap_or_else(|| "local".to_string());
    let messages = engine.db.session_asset_messages(session_id)?;
    let home = std::env::var("HOME").ok();
    let mut extracted: Vec<(String, i64, i64, String, Vec<Draft>)> = Vec::new();
    let mut hashes: HashSet<String> = HashSet::new();
    for (message_id, seq, created, message) in messages {
        let ty = message.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let drafts = extract_drafts(&message, &directory, home.as_deref());
        for draft in &drafts {
            if let Some(hash) = &draft.hash {
                hashes.insert(hash.clone());
            }
        }
        extracted.push((message_id, seq, created, ty, drafts));
    }
    let hash_list: Vec<String> = hashes.into_iter().collect();
    let blobs = engine.db.resolve_session_asset_blobs(&hash_list, session_id)?;
    let flavor = flavor_for(&directory);
    let mut next: Vec<SessionAssetRow> = Vec::new();
    let mut unchecked: HashSet<String> = HashSet::new();
    for (message_id, seq, created, ty, drafts) in extracted {
        let mut message_unchecked = false;
        let mut seen_keys: HashSet<String> = HashSet::new();
        for draft in drafts {
            let pending_home = ty == "assistant" && (workspace_id.is_some() || home.is_none());
            if pending_home {
                message_unchecked = true;
            }
            let file = match &draft.candidates {
                None => None,
                Some(candidates) => {
                    if env_available {
                        find_file(candidates)
                    } else {
                        message_unchecked = true;
                        None
                    }
                }
            };
            let key = if let Some((path, _)) = &file {
                format!("file:{env_id}:{path}")
            } else if let Some(hash) = &draft.hash {
                format!("sha256:{hash}")
            } else {
                continue;
            };
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            let blob = draft.hash.as_ref().and_then(|hash| blobs.get(hash));
            let bytes = blob
                .map(|blob| blob.bytes)
                .or_else(|| draft.bytes.map(|bytes| bytes as i64))
                .or_else(|| file.as_ref().map(|(_, bytes)| *bytes));
            let name = if draft.source == "tool" && draft.name.is_some() {
                draft.name.as_ref().map(|name| basename(flavor, name))
            } else {
                draft.name.clone()
            }
            .or_else(|| file.as_ref().map(|(path, _)| basename(flavor, path)));
            next.push(SessionAssetRow {
                id: format!("{message_id}:{}", draft.slot),
                session_id: session_id.to_string(),
                message_id: message_id.clone(),
                seq,
                position: draft.position,
                call_id: draft.call_id,
                source: draft.source.to_string(),
                kind: draft.kind.to_string(),
                mime: draft.mime,
                name,
                key,
                blob_id: blob.map(|blob| blob.id.clone()),
                path: file.as_ref().map(|(path, _)| path.clone()),
                environment_id: file.as_ref().map(|_| env_id.clone()),
                bytes,
                width: None,
                height: None,
                duration_ms: None,
                text: draft.text,
                time_created: created,
                time_updated: 0,
            });
        }
        if message_unchecked {
            unchecked.insert(message_id);
        }
    }
    let diff = engine.db.write_session_asset_rows(session_id, next, &unchecked)?;
    publish_asset_diff(engine, session_id, &diff);
    Ok(())
}

/// Reconcile only sessions a client has listed (upstream event follower
/// filter). Called from durable event emission and session moves.
pub(crate) fn reconcile_followed_session_assets(engine: &Engine, session_id: &str) {
    let followed = lock_unpoisoned(&engine.session_asset_followed).contains(session_id);
    if !followed {
        return;
    }
    if let Err(error) = sync_session_assets(engine, session_id) {
        tracing::warn!(%error, session_id, "could not index session assets");
    }
}

/// Mark a session followed and sync its index (route entry). Called with
/// the route's already-validated session id.
pub(crate) fn follow_and_sync_session_assets(engine: &Engine, session_id: &str) -> anyhow::Result<()> {
    lock_unpoisoned(&engine.session_asset_followed).insert(session_id.to_string());
    sync_session_assets(engine, session_id)
}

/// Visible rows for a session (staged revert hides its boundary message and
/// everything after it).
pub(crate) fn visible_session_assets(engine: &Engine, session_id: &str) -> anyhow::Result<Vec<SessionAssetRow>> {
    let rows = engine.db.list_session_asset_rows(session_id)?;
    let boundary = asset_boundary_seq(engine, session_id);
    Ok(match boundary {
        Some(boundary) => rows.into_iter().filter(|row| row.seq < boundary).collect(),
        None => rows,
    })
}

/// Test-only handle kept close to the extraction code: expose parser
/// helpers for unit verification.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_extension_and_type_matching() {
        assert_eq!(asset_mime("clip.MOV", Flavor::Posix), Some("video/quicktime"));
        assert_eq!(asset_mime("notes.md", Flavor::Posix), None);
        assert_eq!(asset_type("text/plain", Some("notes.md")), None);
        assert_eq!(asset_type("application/octet-stream", Some("shot.png")), Some("image"));
        assert_eq!(asset_type("image/png; charset=x", None), Some("image"));
        assert_eq!(asset_type("application/pdf", None), Some("document"));
    }

    #[test]
    fn mention_scanner_handles_spans_links_and_punctuation() {
        let directory = "/root/project";
        let out = mentioned_assets(
            &[
                "Rendered `clip.mp4` and `/out/still.png` (also `project/out/still.png`), not missing.mp4 or @shot.png.".to_string(),
                "Again: clip.mp4, in `/root/project/out/`".to_string(),
                "Then `extra.wav`".to_string(),
            ],
            directory,
            None,
        );
        let flat: Vec<(&str, &str)> = out
            .iter()
            .flat_map(|group| group.iter().map(|m| (m.text.as_str(), m.mime)))
            .collect();
        assert!(flat.contains(&("clip.mp4", "video/mp4")), "{flat:?}");
        assert!(flat.contains(&("extra.wav", "audio/wav")), "{flat:?}");
        assert!(flat.contains(&("missing.mp4", "video/mp4")), "{flat:?}");
        assert!(!flat.iter().any(|(text, _)| *text == "@shot.png"), "{flat:?}");
        assert!(
            out[0]
                .iter()
                .any(|m| m.text == "clip.mp4" && m.candidates.iter().any(|c| c == "/root/project/clip.mp4")),
            "{flat:?}"
        );
        assert!(
            out[0]
                .iter()
                .any(|m| m.text == "project/out/still.png" && m.candidates.iter().any(|c| c == "/root/project/out/still.png")),
            "{flat:?}"
        );
    }

    #[test]
    fn cold_workspace_and_compat_sql_updates_match_upstream() {
        let root = std::env::temp_dir().join(format!(
            "opencode-rust-asset-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("mkdir project");
        let shot = project.join("shot.png");
        std::fs::write(&shot, "image").expect("write shot");
        let db = std::sync::Arc::new(crate::storage::Db::in_memory().expect("in memory db"));
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let gif = "R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
        let shot_url = format!("file://{}", shot.display());
        let messages = |prefix: &str| {
            serde_json::json!([
                {
                    "id": format!("{prefix}_a"),
                    "type": "user",
                    "text": "Look",
                    "files": [{"data": png, "mime": "image/png", "source": {"type": "uri", "uri": shot_url}}],
                    "time": {"created": 100},
                },
                {
                    "id": format!("{prefix}_b"),
                    "type": "assistant",
                    "agent": "build",
                    "model": {"providerID": "test", "id": "test"},
                    "content": [
                        {
                            "type": "tool",
                            "id": format!("{prefix}_read"),
                            "name": "read",
                            "executed": true,
                            "state": {
                                "status": "completed",
                                "input": {"path": shot.display().to_string()},
                                "content": [{"type": "file", "uri": format!("data:image/gif;base64,{gif}"), "mime": "image/gif"}]
                            },
                            "time": {"created": 110, "ran": 111, "completed": 112}
                        },
                        {"type": "text", "text": "Read `shot.png`"}
                    ],
                    "finish": "stop",
                    "time": {"created": 110, "completed": 120},
                }
            ])
        };
        for (id, prefix) in [("ses_warm", "msg_w"), ("ses_cold", "msg_c")] {
            let info = serde_json::json!({
                "id": id,
                "projectID": "global",
                "title": "Cold",
                "directory": project.display().to_string(),
                "location": {"directory": project.display().to_string()},
                "time": {"created": 1, "updated": 1},
            });
            let payload = serde_json::json!({
                "info": info,
                "location": {"directory": project.display().to_string()},
                "messages": messages(prefix),
            });
            db.import_session_at(&payload, Some(&serde_json::json!({"directory": project.display().to_string()})))
                .expect("import");
        }
        let make_engine = |db: std::sync::Arc<crate::storage::Db>| {
            let registry = crate::providers::Registry {
                providers: Vec::new(),
                infos: Vec::new(),
                models: std::sync::RwLock::new(Vec::new()),
            };
            Engine::new(
                std::sync::Arc::new(registry),
                crate::events::EventBus::new(),
                db,
                root.display().to_string(),
            )
        };
        let engine = make_engine(db.clone());
        follow_and_sync_session_assets(&engine, "ses_warm").expect("warm before sync");
        let before = engine.db.list_session_asset_rows("ses_warm").expect("before rows");
        let summary: Vec<(String, String)> = before.iter().map(|row| (row.id.clone(), row.key.clone())).collect();
        let file_key = format!("file:local:{}", shot.display());
        assert_eq!(
            summary,
            vec![
                ("msg_w_a:file:0".to_string(), file_key.clone()),
                ("msg_w_b:tool:msg_w_read:0".to_string(), file_key.clone()),
            ]
        );
        let bytes = before.iter().find(|row| row.id == "msg_w_b:tool:msg_w_read:0").unwrap().bytes;
        assert_eq!(bytes, Some(43), "tool file keeps inline gif bytes");

        // Upstream cold test edits the upstream-shaped SQLite tables directly.
        {
            let conn = engine.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE session_v2 SET workspace_id = ? WHERE id IN (?, ?)",
                rusqlite::params!["wrk_missing", "ses_warm", "ses_cold"],
            )
            .expect("update workspace_id compat view");
            conn.execute("DELETE FROM session_part WHERE message_id = ?", ["msg_w_b"])
                .expect("delete session_part compat view");
            conn.execute("DELETE FROM session_message WHERE id = ?", ["msg_w_b"])
                .expect("delete session_message compat view");
            let workspace: Option<String> = conn
                .query_row("SELECT workspace_id FROM sessions WHERE id = 'ses_warm'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(workspace.as_deref(), Some("wrk_missing"));
            conn.execute(
                "UPDATE session_v2 SET directory = ? WHERE id = ?",
                rusqlite::params!["/tmp/moved-dir", "ses_warm"],
            )
            .expect("update directory compat view");
            let dir: String = conn
                .query_row("SELECT directory FROM sessions WHERE id = 'ses_warm'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(dir, "/tmp/moved-dir");
        }

        // Restart: fresh Engine over the same DB.
        let engine = make_engine(db.clone());
        follow_and_sync_session_assets(&engine, "ses_warm").expect("warm after restart");
        follow_and_sync_session_assets(&engine, "ses_cold").expect("cold after restart");
        let warm_after: Vec<(String, String)> = engine
            .db
            .list_session_asset_rows("ses_warm")
            .unwrap()
            .iter()
            .map(|row| (row.id.clone(), row.key.clone()))
            .collect();
        assert_eq!(warm_after, vec![("msg_w_a:file:0".to_string(), file_key)]);
        let cold_rows = engine.db.list_session_asset_rows("ses_cold").unwrap();
        let cold_summary: Vec<(String, String)> = cold_rows.iter().map(|row| (row.id.clone(), row.key.clone())).collect();
        assert_eq!(
            cold_summary,
            vec![
                (
                    "msg_c_a:file:0".to_string(),
                    "sha256:431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460".to_string()
                ),
                (
                    "msg_c_b:tool:msg_c_read:0".to_string(),
                    "sha256:b1442e85b03bdcaf66dc58c7abb98745dd2687d86350be9a298a1d9382ac849b".to_string()
                ),
            ]
        );

        // Direct staged revert update hides at/after the boundary; clearing
        // makes rows visible again without asset events.
        {
            let conn = engine.db.conn.lock().unwrap();
            conn.execute(
                "UPDATE session_v2 SET revert = ? WHERE id = 'ses_cold'",
                [r#"{"messageID":"msg_c_a"}"#],
            )
            .expect("update revert compat view");
        }
        assert!(visible_session_assets(&engine, "ses_cold").unwrap().is_empty());
        {
            let conn = engine.db.conn.lock().unwrap();
            conn.execute("UPDATE session_v2 SET revert = NULL WHERE id = 'ses_cold'", [])
                .expect("clear revert compat view");
        }
        assert_eq!(visible_session_assets(&engine, "ses_cold").unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn media_test_mentions_and_generated_notices() {
        let files = |text: &str, directory: &str, home: &str| -> Vec<(String, Vec<String>)> {
            mentioned_assets(&[text.to_string()], directory, Some(home))[0]
                .iter()
                .map(|mention| (mention.text.clone(), mention.candidates.clone()))
                .collect()
        };
        assert_eq!(
            files(
                "Saved `out/a.png`, then out/a.png again, [the clip](renders/clip.mp4) and voice.mp3. Not notes.md.",
                "/work/app",
                "/home/me"
            ),
            vec![
                ("out/a.png".into(), vec!["/work/app/out/a.png".into()]),
                ("renders/clip.mp4".into(), vec!["/work/app/renders/clip.mp4".into()]),
                ("voice.mp3".into(), vec!["/work/app/voice.mp3".into()]),
            ]
        );
        assert_eq!(
            files("`/out/a.png` and `app/out/b.png` and `/tmp/app/c.png`", "/work/app", "/home/me"),
            vec![
                ("/out/a.png".into(), vec!["/out/a.png".into(), "/work/app/out/a.png".into()]),
                (
                    "app/out/b.png".into(),
                    vec!["/work/app/app/out/b.png".into(), "/work/app/out/b.png".into()]
                ),
                (
                    "/tmp/app/c.png".into(),
                    vec!["/tmp/app/c.png".into(), "/work/app/tmp/app/c.png".into(), "/work/app/c.png".into()]
                ),
            ]
        );
        assert_eq!(
            files(
                "`@shot.png` `-o.mp4` `*.png` https://x.dev/a.png media:abc.png //host/a.png `gpu:/a.png` file:///work/app/ok.png",
                "/work/app",
                "/home/me"
            ),
            vec![("file:///work/app/ok.png".into(), vec!["/work/app/ok.png".into()])]
        );
        let generated = generated_notice(
            "Image request finished. Saved 2 images: /tmp/a.png, /tmp/b.png (test/image).",
            Some(&json!({"source": "generate_image", "state": "completed"})),
        );
        assert_eq!(
            generated.iter().map(|d| d.slot.as_str()).collect::<Vec<_>>(),
            vec!["generated:0", "generated:1"]
        );
        assert_eq!(generated[0].kind, "image");
        let video = generated_notice(
            "Video request finished. Saved video: /tmp/a.mp4.",
            Some(&json!({"source": "generate_video", "state": "completed"})),
        );
        assert_eq!(video.len(), 1);
        assert_eq!(video[0].kind, "video");
        assert_eq!(video[0].mime, "video/mp4");
    }

    #[test]
    fn fenced_code_is_skipped() {
        let out = mentioned_assets(&["```sh\nopen fenced.png\n```\nReal `ok.png`".to_string()], "/root/project", None);
        let text: Vec<&str> = out[0].iter().map(|m| m.text.as_str()).collect();
        assert_eq!(text, vec!["ok.png"]);
    }

    #[test]
    fn multibyte_mentions_do_not_panic() {
        let out = mentioned_assets(&["`日本語.png` [x](ééé.png) file:`日本.png`".to_string()], "/root/project", None);
        assert!(out.len() == 1);
    }
}

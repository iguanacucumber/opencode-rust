//! Full JS plugin host extensions over `plugin_rpc`:
//! TypeScript source stripping, local npm/package resolution + shims,
//! plugin tools/commands/hooks/artifacts, and a scoped Effect emulation.
//!
//! This module is intentionally independent of `plugin_rpc`'s engine
//! wiring: `plugin_rpc` calls [`transpile_typescript`], [`resolve_shim`],
//! [`shim_source`], [`resolve_bare_import`], [`resolve_plugin_spec`],
//! [`directory_entrypoint`], [`HOST_PRELUDE`], [`handle_host_request`]
//! and [`settle_effect_value`] from its location thread. The public
//! `plugin_*` functions at the bottom are the Rust-side host API used by
//! session/route integration.

use rquickjs::{Ctx, Error as JsError, Function, Promise, Value};
use serde_json::Value as JsonValue;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Bounded TypeScript stripper
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TokKind {
    Ident,
    Number,
    Str,
    Template,
    Regex,
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn can_start_regex(prev: Option<&Tok>, src: &str) -> bool {
    let Some(prev) = prev else { return true };
    match prev.kind {
        TokKind::Punct => {
            let text = &src[prev.start..prev.end];
            !matches!(text, ")" | "]" | "}")
        }
        TokKind::Ident => matches!(
            &src[prev.start..prev.end],
            "return"
                | "case"
                | "throw"
                | "typeof"
                | "instanceof"
                | "in"
                | "of"
                | "delete"
                | "void"
                | "yield"
                | "await"
                | "new"
                | "else"
                | "do"
        ),
        _ => false,
    }
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!("unterminated block comment at byte {start}"));
            }
            continue;
        }
        let start = i;
        if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!("unterminated string literal at byte {start}"));
            }
            out.push(Tok {
                kind: TokKind::Str,
                start,
                end: i,
            });
            continue;
        }
        if b == b'`' {
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'`' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!("unterminated template literal at byte {start}"));
            }
            out.push(Tok {
                kind: TokKind::Template,
                start,
                end: i,
            });
            continue;
        }
        if b == b'/' && can_start_regex(out.last(), src) {
            i += 1;
            let mut in_class = false;
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == b'\n' {
                    break;
                }
                if c == b'[' {
                    in_class = true;
                } else if c == b']' {
                    in_class = false;
                } else if c == b'/' && !in_class {
                    i += 1;
                    while i < len && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!("unterminated regular expression at byte {start}"));
            }
            out.push(Tok {
                kind: TokKind::Regex,
                start,
                end: i,
            });
            continue;
        }
        if is_ident_start(b) {
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        if b.is_ascii_digit() || (b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                if (bytes[i] == b'e' || bytes[i] == b'E') && i + 1 < len && (bytes[i + 1] == b'+' || bytes[i + 1] == b'-') {
                    i += 1;
                }
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Number,
                start,
                end: i,
            });
            continue;
        }
        // Punctuation. Keep `<`/`>` single-character tokens so generic
        // angle matching is simple; multi-character operators that matter
        // to the stripper are emitted as one token.
        let rest = &src[i..];
        let multi = [
            ">>>=", "===", "!==", "**=", "&&=", "||=", "??=", "...", "=>", "?.", "??", "&&", "||", "==", "!=", "<=", ">=", "++", "--",
            "+=", "-=", "*=", "/=", "%=", "**", "<<", ">>",
        ];
        let mut matched = None;
        for candidate in multi {
            if rest.starts_with(candidate) {
                matched = Some(candidate.len());
                break;
            }
        }
        let width = matched.unwrap_or(1);
        i += width;
        out.push(Tok {
            kind: TokKind::Punct,
            start,
            end: i,
        });
    }
    Ok(out)
}

fn tok<'a>(src: &'a str, tokens: &[Tok], index: usize) -> &'a str {
    tokens.get(index).map(|token| &src[token.start..token.end]).unwrap_or("")
}

fn is_punct(src: &str, tokens: &[Tok], index: usize, text: &str) -> bool {
    tokens
        .get(index)
        .is_some_and(|token| token.kind == TokKind::Punct && &src[token.start..token.end] == text)
}

fn is_ident(src: &str, tokens: &[Tok], index: usize, text: &str) -> bool {
    tokens
        .get(index)
        .is_some_and(|token| token.kind == TokKind::Ident && &src[token.start..token.end] == text)
}

fn between_has_newline(src: &str, tokens: &[Tok], left: usize, right: usize) -> bool {
    if left >= tokens.len() || right >= tokens.len() || left >= right {
        return false;
    }
    src[tokens[left].end..tokens[right].start].contains('\n')
}

fn matching_bracket(src: &str, tokens: &[Tok], open_index: usize) -> Option<usize> {
    let open = tok(src, tokens, open_index);
    let close = match open {
        "(" => ")",
        "[" => "]",
        "{" => "}",
        _ => return None,
    };
    let mut depth = 0usize;
    for index in open_index..tokens.len() {
        if tokens[index].kind != TokKind::Punct {
            continue;
        }
        let text = tok(src, tokens, index);
        if text == open {
            depth += 1;
        } else if text == close {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn skip_angle(src: &str, tokens: &[Tok], start: usize) -> Option<usize> {
    if !is_punct(src, tokens, start, "<") {
        return None;
    }
    let mut depth = 0usize;
    for index in start..tokens.len() {
        if tokens[index].kind != TokKind::Punct {
            continue;
        }
        match tok(src, tokens, index) {
            "<" => depth += 1,
            ">" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            ";" => return None,
            _ => {}
        }
    }
    None
}

fn skip_balanced(src: &str, tokens: &[Tok], start: usize) -> Result<usize, String> {
    let open = tok(src, tokens, start);
    let close = match open {
        "(" => ")",
        "[" => "]",
        "{" => "}",
        "<" => ">",
        _ => return Ok(start + 1),
    };
    let mut depth = 0usize;
    for index in start..tokens.len() {
        if tokens[index].kind != TokKind::Punct {
            continue;
        }
        match tok(src, tokens, index) {
            text if text == open => depth += 1,
            text if text == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(index + 1);
                }
            }
            _ => {}
        }
    }
    Err(format!("unclosed `{open}` in TypeScript source"))
}

fn type_primary_end(src: &str, tokens: &[Tok], start: usize) -> Result<usize, String> {
    let len = tokens.len();
    let mut i = start;
    if i >= len {
        return Ok(i);
    }
    // Prefix modifiers / unary type operators.
    loop {
        let text = tok(src, tokens, i);
        if matches!(
            text,
            "keyof" | "typeof" | "readonly" | "infer" | "unique" | "asserts" | "abstract" | "new"
        ) && tokens[i].kind == TokKind::Ident
        {
            // `new` alone is not a type; only consume it before `(`.
            if text == "new" && !is_punct(src, tokens, i + 1, "(") {
                break;
            }
            i += 1;
            if text == "typeof" || text == "keyof" || text == "infer" {
                // `typeof import("x")` or `typeof ns.Member` — consume path.
                if is_ident(src, tokens, i, "import") && is_punct(src, tokens, i + 1, "(") {
                    i = skip_balanced(src, tokens, i + 1)?;
                }
                continue;
            }
            continue;
        }
        break;
    }
    if i >= len {
        return Ok(i);
    }
    let first = tok(src, tokens, i);
    if first == "{" || first == "[" || first == "(" || first == "<" {
        i = skip_balanced(src, tokens, i)?;
        if first == "(" && is_punct(src, tokens, i, "=>") {
            i += 1;
            i = skip_type(src, tokens, i)?;
        }
        if first == "<" {
            if is_punct(src, tokens, i, "(") {
                i = skip_balanced(src, tokens, i)?;
                if is_punct(src, tokens, i, "=>") {
                    i += 1;
                    i = skip_type(src, tokens, i)?;
                }
            }
        }
    } else if tokens[i].kind == TokKind::Ident
        || tokens[i].kind == TokKind::Str
        || tokens[i].kind == TokKind::Number
        || tokens[i].kind == TokKind::Template
        || tokens[i].kind == TokKind::Regex
    {
        i += 1;
        // Qualified names (`A.B.C`) and string import types.
        while is_punct(src, tokens, i, ".") && i + 1 < len {
            i += 2;
        }
        if is_punct(src, tokens, i, "<")
            && let Some(after) = skip_angle(src, tokens, i)
        {
            i = after;
        }
    } else if is_punct(src, tokens, i, "|") || is_punct(src, tokens, i, "&") {
        // Leading union/intersection is allowed in type positions.
        return type_primary_end(src, tokens, i + 1);
    } else if is_punct(src, tokens, i, "{") {
        i = skip_balanced(src, tokens, i)?;
    } else if is_punct(src, tokens, i, "?") || is_punct(src, tokens, i, ":") {
        // Operator token that cannot start a type; stop before it.
        return Ok(i);
    } else {
        return Ok(i);
    }
    // Postfix array / indexed-access suffixes.
    loop {
        if is_punct(src, tokens, i, "[") {
            i = skip_balanced(src, tokens, i)?;
        } else {
            break;
        }
    }
    Ok(i)
}

fn skip_type(src: &str, tokens: &[Tok], start: usize) -> Result<usize, String> {
    let len = tokens.len();
    let mut i = start;
    if i >= len {
        return Ok(i);
    }
    // Leading union/intersection.
    while is_punct(src, tokens, i, "|") || is_punct(src, tokens, i, "&") {
        i += 1;
    }
    let mut first = true;
    loop {
        let before = i;
        i = type_primary_end(src, tokens, i)?;
        if i == before {
            return Ok(i);
        }
        if first {
            first = false;
        }
        if is_punct(src, tokens, i, "|") || is_punct(src, tokens, i, "&") {
            i += 1;
            while is_punct(src, tokens, i, "|") || is_punct(src, tokens, i, "&") {
                i += 1;
            }
            continue;
        }
        break;
    }
    // Conditional type: T extends U ? X : Y
    if is_ident(src, tokens, i, "extends") {
        i += 1;
        i = skip_type(src, tokens, i)?;
        if is_punct(src, tokens, i, "?") {
            i += 1;
            i = skip_type(src, tokens, i)?;
            if is_punct(src, tokens, i, ":") {
                i += 1;
                i = skip_type(src, tokens, i)?;
            }
        }
    }
    Ok(i)
}

struct Edits {
    spans: Vec<(usize, usize, String)>,
}

impl Edits {
    fn new() -> Self {
        Self { spans: Vec::new() }
    }

    fn push(&mut self, start: usize, end: usize, text: String) {
        if start < end {
            self.spans.push((start, end, text));
        }
    }

    fn delete(&mut self, start: usize, end: usize) {
        self.push(start, end, String::new());
    }

    fn apply(mut self, src: &str) -> String {
        self.spans.sort_by_key(|(start, end, _)| (*start, *end));
        // Keep first (outer) edit on overlap; all callers mark removed
        // token ranges so inner constructs are not scanned twice.
        let mut chosen: Vec<(usize, usize, String)> = Vec::new();
        for span in self.spans {
            if let Some(last) = chosen.last() {
                if span.0 < last.1 {
                    continue;
                }
            }
            chosen.push(span);
        }
        let mut out = String::with_capacity(src.len());
        let mut cursor = 0usize;
        for (start, end, text) in chosen {
            if start > cursor {
                out.push_str(&src[cursor..start]);
            }
            out.push_str(&text);
            cursor = end;
        }
        if cursor < src.len() {
            out.push_str(&src[cursor..]);
        }
        out
    }
}

fn mark_removed(_src: &str, tokens: &[Tok], removed: &mut [bool], edits: &mut Edits, start: usize, end: usize) {
    if start >= end || end > tokens.len() {
        return;
    }
    for flag in removed.iter_mut().take(end).skip(start) {
        *flag = true;
    }
    edits.delete(tokens[start].start, tokens[end - 1].end);
}

fn statement_start(src: &str, tokens: &[Tok], removed: &[bool], index: usize) -> bool {
    let Some(prev) = (0..index).rev().find(|&i| !removed[i]) else {
        return true;
    };
    let prev_text = tok(src, tokens, prev);
    if matches!(prev_text, ";" | "{" | "}") {
        return true;
    }
    if matches!(prev_text, "export" | "default" | "declare" | "abstract" | "async") {
        return true;
    }
    if matches!(
        prev_text,
        "." | "?." | "(" | "[" | "," | "=" | ":" | "?" | "+" | "-" | "*" | "/" | "&&" | "||" | "=>"
    ) {
        return false;
    }
    between_has_newline(src, tokens, prev, index)
}

fn statement_end(tokens_len: usize, src: &str, tokens: &[Tok], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens_len {
        let text = tok(src, tokens, i);
        if tokens[i].kind == TokKind::Punct {
            match text {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    if depth == 0 {
                        return i;
                    }
                    depth -= 1;
                }
                ";" if depth == 0 => return i + 1,
                _ => {}
            }
        }
        i += 1;
    }
    i
}

fn import_statement_end(src: &str, tokens: &[Tok], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    let mut seen_string = false;
    while i < tokens.len() {
        let text = tok(src, tokens, i);
        if tokens[i].kind == TokKind::Punct {
            match text {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                ";" if depth == 0 => return i + 1,
                _ => {}
            }
        }
        if depth == 0 && tokens[i].kind == TokKind::Str {
            seen_string = true;
        }
        if seen_string && depth == 0 {
            if i + 1 >= tokens.len() || between_has_newline(src, tokens, i, i + 1) {
                return i + 1;
            }
            if is_punct(src, tokens, i + 1, ";") {
                return i + 2;
            }
            // `import x from "y" with { type: "json" }`
            if is_ident(src, tokens, i + 1, "with") || is_ident(src, tokens, i + 1, "assert") {
                return statement_end(tokens.len(), src, tokens, i + 1);
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

fn interface_or_type_end(src: &str, tokens: &[Tok], keyword_at: usize) -> Result<usize, String> {
    if is_ident(src, tokens, keyword_at, "interface") {
        let mut i = keyword_at + 1;
        let mut depth_angle = 0usize;
        while i < tokens.len() {
            if tokens[i].kind == TokKind::Punct {
                match tok(src, tokens, i) {
                    "<" => depth_angle += 1,
                    ">" => depth_angle = depth_angle.saturating_sub(1),
                    "{" if depth_angle == 0 => {
                        let end = skip_balanced(src, tokens, i)?;
                        return if is_punct(src, tokens, end, ";") { Ok(end + 1) } else { Ok(end) };
                    }
                    ";" => return Ok(i + 1),
                    _ => {}
                }
            }
            i += 1;
        }
        return Err("unterminated interface declaration".to_string());
    }
    // type alias: `type Name<...> = <type>;`
    let mut i = keyword_at + 1;
    if i >= tokens.len() || tokens[i].kind != TokKind::Ident {
        return Ok(keyword_at);
    }
    i += 1;
    if is_punct(src, tokens, i, "<") {
        i = skip_angle(src, tokens, i).ok_or_else(|| "unterminated type parameters".to_string())?;
    }
    if !is_punct(src, tokens, i, "=") {
        return Err(format!("unsupported type alias near `{}`", tok(src, tokens, keyword_at)));
    }
    i += 1;
    let end = skip_type(src, tokens, i)?;
    if is_punct(src, tokens, end, ";") { Ok(end + 1) } else { Ok(end) }
}

fn parse_enum(src: &str, tokens: &[Tok], enum_at: usize, include_prefix: Option<usize>) -> Result<(usize, String), String> {
    let mut i = enum_at + 1;
    let name = tok(src, tokens, i);
    if tokens.get(i).is_none_or(|t| t.kind != TokKind::Ident) {
        return Err("enum declaration is missing a name".to_string());
    }
    i += 1;
    if !is_punct(src, tokens, i, "{") {
        return Err(format!("enum {name} is missing its body"));
    }
    let close = matching_bracket(src, tokens, i).ok_or_else(|| format!("unclosed enum {name}"))?;
    let mut members: Vec<(String, String)> = Vec::new();
    let mut next_numeric = 0i64;
    let mut cursor = i + 1;
    while cursor < close {
        // Skip stray commas.
        if is_punct(src, tokens, cursor, ",") {
            cursor += 1;
            continue;
        }
        let member_tok = tokens[cursor];
        let member_name = if member_tok.kind == TokKind::Str {
            let raw = &src[member_tok.start + 1..member_tok.end - 1];
            raw.to_string()
        } else if member_tok.kind == TokKind::Ident {
            tok(src, tokens, cursor).to_string()
        } else {
            return Err(format!("unsupported enum member in {name}"));
        };
        cursor += 1;
        let value = if is_punct(src, tokens, cursor, "=") {
            cursor += 1;
            if cursor >= close {
                return Err(format!("enum member {member_name} is missing a value"));
            }
            let negative = is_punct(src, tokens, cursor, "-");
            if negative {
                cursor += 1;
            }
            let value_tok = tokens
                .get(cursor)
                .copied()
                .ok_or_else(|| format!("enum member {member_name} is missing a value"))?;
            let raw = &src[value_tok.start..value_tok.end];
            cursor += 1;
            match value_tok.kind {
                TokKind::Str => raw.to_string(),
                TokKind::Number => {
                    if negative {
                        format!("-{raw}")
                    } else {
                        raw.to_string()
                    }
                }
                _ => {
                    return Err(format!(
                        "unsupported enum initializer for {name}.{member_name}: only string and number literals are supported"
                    ));
                }
            }
        } else {
            let value = next_numeric.to_string();
            next_numeric += 1;
            value
        };
        if value_tok_is_number(&value) {
            if let Ok(parsed) = value.parse::<i64>() {
                next_numeric = parsed + 1;
            }
        }
        members.push((member_name, value));
        if is_punct(src, tokens, cursor, ",") {
            cursor += 1;
        } else if cursor < close {
            return Err(format!("expected comma between enum members in {name}"));
        }
    }
    let mut body = String::new();
    for (index, (member, value)) in members.iter().enumerate() {
        if index > 0 {
            body.push_str(", ");
        }
        let key = serde_json::to_string(member).unwrap_or_else(|_| format!("\"{member}\""));
        let rendered = if value.starts_with('\'') || value.starts_with('"') || value.parse::<f64>().is_ok() {
            value.clone()
        } else {
            serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
        };
        body.push_str(&format!("{key}: {rendered}"));
    }
    let _start = include_prefix.unwrap_or(enum_at);
    let replacement = format!("const {name} = Object.freeze({{ {body} }});");
    Ok((close + 1, replacement))
}

fn value_tok_is_number(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == '.' || c == '_' || c == 'x' || c == 'X' || c.is_ascii_hexdigit())
        && value.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '-')
}

fn strip_import_export_type_specifiers(src: &str, tokens: &[Tok], removed: &mut [bool], edits: &mut Edits, keyword_at: usize) {
    let brace_at = keyword_at + 1;
    if !is_punct(src, tokens, brace_at, "{") {
        return;
    }
    let Some(close) = matching_bracket(src, tokens, brace_at) else {
        return;
    };
    // Split top-level segments between braces.
    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut seg_start = brace_at + 1;
    let mut index = brace_at + 1;
    while index < close {
        if tokens[index].kind == TokKind::Punct {
            match tok(src, tokens, index) {
                "{" | "(" | "[" => depth += 1,
                "}" | ")" | "]" => depth = depth.saturating_sub(1),
                "," if depth == 0 => {
                    segments.push((seg_start, index));
                    seg_start = index + 1;
                }
                _ => {}
            }
        }
        index += 1;
    }
    if seg_start < close {
        segments.push((seg_start, close));
    }
    let mut kept: Vec<String> = Vec::new();
    let mut changed = false;
    for (start, end) in &segments {
        let mut first = *start;
        while first < *end && removed[first] {
            first += 1;
        }
        if first >= *end {
            continue;
        }
        // `type Foo` / `type Foo as Bar` — but not value named `type`
        // (e.g. `{ type as alias }`).
        let type_only = is_ident(src, tokens, first, "type")
            && first + 1 < *end
            && tokens[first + 1].kind == TokKind::Ident
            && !is_ident(src, tokens, first + 1, "as");
        if type_only {
            changed = true;
            continue;
        }
        let start_byte = tokens[first].start;
        let end_byte = tokens[*end - 1].end;
        kept.push(src[start_byte..end_byte].trim().to_string());
    }
    if !changed {
        return;
    }
    let replacement = format!("{{ {} }}", kept.join(", "));
    edits.push(tokens[brace_at].start, tokens[close].end, replacement);
    for flag in removed.iter_mut().take(close + 1).skip(brace_at) {
        *flag = true;
    }
}

fn var_annotation_pass(src: &str, tokens: &[Tok], removed: &mut [bool], edits: &mut Edits) {
    let len = tokens.len();
    let mut i = 0;
    while i < len {
        if removed[i] || !matches!(tok(src, tokens, i), "const" | "let" | "var") {
            i += 1;
            continue;
        }
        // Ignore `const` in `for`? We still want annotations in its
        // declarators, so just parse declarators until the loop/statement
        // boundary.
        let mut cursor = i + 1;
        loop {
            while cursor < len && removed[cursor] {
                cursor += 1;
            }
            if cursor >= len {
                break;
            }
            let binding_start = cursor;
            if is_punct(src, tokens, cursor, "{") || is_punct(src, tokens, cursor, "[") {
                if let Ok(after) = skip_balanced(src, tokens, cursor) {
                    cursor = after;
                } else {
                    break;
                }
            } else if tokens[cursor].kind == TokKind::Ident {
                cursor += 1;
            } else {
                break;
            }
            // Definite assignment assertion `let x!: T`.
            if is_punct(src, tokens, cursor, "!") {
                edits.delete(tokens[cursor].start, tokens[cursor].end);
                removed[cursor] = true;
                cursor += 1;
            }
            if is_punct(src, tokens, cursor, "?") && is_punct(src, tokens, cursor + 1, ":") {
                edits.delete(tokens[cursor].start, tokens[cursor].end);
                removed[cursor] = true;
                cursor += 1;
            }
            if is_punct(src, tokens, cursor, ":") {
                match skip_type(src, tokens, cursor + 1) {
                    Ok(end) if end > cursor + 1 => {
                        let start_byte = tokens[cursor].start;
                        // Trim the trailing type token only; leave
                        // whitespace after it intact.
                        let end_byte = tokens[end - 1].end;
                        edits.delete(start_byte, end_byte);
                        for flag in removed.iter_mut().take(end).skip(cursor) {
                            *flag = true;
                        }
                        cursor = end;
                    }
                    _ => break,
                }
            }
            // Skip initializer.
            if is_punct(src, tokens, cursor, "=") {
                let mut depth = 0usize;
                cursor += 1;
                while cursor < len {
                    if tokens[cursor].kind == TokKind::Punct {
                        match tok(src, tokens, cursor) {
                            "(" | "[" | "{" => depth += 1,
                            ")" | "]" | "}" => {
                                if depth == 0 {
                                    break;
                                }
                                depth -= 1;
                            }
                            "," | ";" if depth == 0 => break,
                            _ => {}
                        }
                    }
                    if depth == 0 && (is_ident(src, tokens, cursor, "of") || is_ident(src, tokens, cursor, "in")) {
                        break;
                    }
                    cursor += 1;
                }
            }
            if is_punct(src, tokens, cursor, ",") {
                cursor += 1;
                continue;
            }
            // `const a: T of` / `in` / `;` / `)` / newline boundary.
            let _ = binding_start;
            break;
        }
        i = cursor.max(i + 1);
    }
}

fn precompute_param_parens(src: &str, tokens: &[Tok], removed: &[bool]) -> Vec<bool> {
    let len = tokens.len();
    let mut is_param = vec![false; len];
    let controls = ["if", "for", "while", "switch", "with"];
    for index in 0..len {
        if removed[index] || !is_punct(src, tokens, index, "(") {
            continue;
        }
        // Previous significant token (excluding removed).
        let prev = (0..index).rev().find(|&i| !removed[i]);
        let prev_text = prev.map(|p| tok(src, tokens, p)).unwrap_or("");
        if controls.contains(&prev_text) {
            continue;
        }
        let Some(close) = matching_bracket(src, tokens, index) else {
            continue;
        };
        let mut after = close + 1;
        // Skip optional return type annotation.
        if is_punct(src, tokens, after, ":") {
            if let Ok(next) = skip_type(src, tokens, after + 1) {
                after = next;
            } else {
                continue;
            }
        }
        let after_text = tok(src, tokens, after);
        let looks_like_params = after_text == "=>" || after_text == "{";
        if !looks_like_params {
            continue;
        }
        // Avoid marking grouping parentheses in expressions that happen to
        // be followed by a block (invalid JS) or control statements.
        if prev_text == "function" || prev_text == "catch" || prev_text == "async" || after_text == "=>" || prev.is_some() {
            is_param[index] = true;
        }
    }
    is_param
}

fn strip_module_specifier_types(src: &str, tokens: &[Tok], removed: &mut [bool], edits: &mut Edits, start: usize, end: usize) {
    let mut i = start;
    while i < end && i < tokens.len() {
        if is_ident(src, tokens, i, "import") || is_ident(src, tokens, i, "export") {
            strip_import_export_type_specifiers(src, tokens, removed, edits, i);
        }
        i += 1;
    }
}

fn strip_ts_impl(source: &str) -> Result<String, String> {
    let tokens = lex(source)?;
    let len = tokens.len();
    let mut removed = vec![false; len];
    let mut edits = Edits::new();

    // Pass 1: whole TypeScript-only declarations, decorators, enums.
    let mut i = 0;
    while i < len {
        if removed[i] {
            i += 1;
            continue;
        }
        let text = tok(source, &tokens, i);
        // Decorators: remove `@name(.name)*(...)`; bounded but safe.
        if text == "@" {
            let start = i;
            let mut cursor = i + 1;
            if cursor < len && tokens[cursor].kind == TokKind::Ident {
                cursor += 1;
                while is_punct(source, &tokens, cursor, ".") && cursor + 1 < len {
                    cursor += 2;
                }
            } else {
                return Err("unsupported decorator syntax".to_string());
            }
            if is_punct(source, &tokens, cursor, "(") {
                cursor = skip_balanced(source, &tokens, cursor)?;
            }
            mark_removed(source, &tokens, &mut removed, &mut edits, start, cursor);
            i = cursor;
            continue;
        }
        // `export` forms.
        if text == "export" {
            let next = if removed.get(i + 1).copied().unwrap_or(false) {
                i + 2
            } else {
                i + 1
            };
            if is_ident(source, &tokens, next, "type") {
                if is_punct(source, &tokens, next + 1, "{") {
                    let end = statement_end(len, source, &tokens, i);
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                    i = end;
                    continue;
                }
                if let Ok(end) = interface_or_type_end(source, &tokens, next) {
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                    i = end;
                    continue;
                }
            }
            if is_ident(source, &tokens, next, "interface") {
                if let Ok(end) = interface_or_type_end(source, &tokens, next) {
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                    i = end;
                    continue;
                }
            }
            if is_ident(source, &tokens, next, "declare") {
                let end = statement_end(len, source, &tokens, i);
                mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                i = end;
                continue;
            }
            if is_ident(source, &tokens, next, "enum") {
                let (end, replacement) = parse_enum(source, &tokens, next, Some(i))?;
                edits.delete(tokens[i].start, tokens[end - 1].end);
                edits.push(tokens[i].start, tokens[i].end, replacement);
                for flag in removed.iter_mut().take(end).skip(i) {
                    *flag = true;
                }
                i = end;
                continue;
            }
            if is_punct(source, &tokens, next, "{") {
                strip_import_export_type_specifiers(source, &tokens, &mut removed, &mut edits, i);
            }
            i += 1;
            continue;
        }
        if text == "import" {
            if is_ident(source, &tokens, i + 1, "type") && !is_punct(source, &tokens, i + 1, "{") {
                let end = import_statement_end(source, &tokens, i);
                mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                i = end;
                continue;
            }
            if is_punct(source, &tokens, i + 1, "{") {
                strip_import_export_type_specifiers(source, &tokens, &mut removed, &mut edits, i);
            }
            i += 1;
            continue;
        }
        if text == "declare" && statement_start(source, &tokens, &removed, i) {
            // `declare module "x" { ... }` / `declare global { ... }` /
            // `declare const ...;` — remove entire declaration.
            let mut end = i + 1;
            let mut depth = 0usize;
            while end < len {
                if tokens[end].kind == TokKind::Punct {
                    match tok(source, &tokens, end) {
                        "(" | "[" | "{" => depth += 1,
                        ")" | "]" | "}" => depth = depth.saturating_sub(1),
                        ";" if depth == 0 => {
                            end += 1;
                            break;
                        }
                        _ => {}
                    }
                }
                // For block declarations, stop after the closing brace of
                // the declaration block at depth 0.
                if depth == 0 && end > i + 1 && is_punct(source, &tokens, end, "}") {
                    end += 1;
                    break;
                }
                end += 1;
            }
            mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
            i = end;
            continue;
        }
        if text == "interface" && statement_start(source, &tokens, &removed, i) {
            if let Ok(end) = interface_or_type_end(source, &tokens, i) {
                mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                i = end;
                continue;
            }
        }
        if text == "type" && statement_start(source, &tokens, &removed, i) && tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::Ident) {
            if let Ok(end) = interface_or_type_end(source, &tokens, i) {
                if end > i {
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                    i = end;
                    continue;
                }
            }
        }
        if text == "enum" || (text == "const" && is_ident(source, &tokens, i + 1, "enum")) {
            if text == "const" {
                let (end, replacement) = parse_enum(source, &tokens, i + 1, Some(i))?;
                edits.delete(tokens[i].start, tokens[end - 1].end);
                edits.push(tokens[i].start, tokens[i].end, replacement);
                for flag in removed.iter_mut().take(end).skip(i) {
                    *flag = true;
                }
                i = end;
                continue;
            }
            if statement_start(source, &tokens, &removed, i) {
                let (end, replacement) = parse_enum(source, &tokens, i, None)?;
                edits.delete(tokens[i].start, tokens[end - 1].end);
                edits.push(tokens[i].start, tokens[i].end, replacement);
                for flag in removed.iter_mut().take(end).skip(i) {
                    *flag = true;
                }
                i = end;
                continue;
            }
        }
        if text == "namespace" && statement_start(source, &tokens, &removed, i) {
            return Err("TypeScript namespace declarations are not supported by the bounded TS stripper".to_string());
        }
        i += 1;
    }

    // Pass 2: variable declaration annotations.
    var_annotation_pass(source, &tokens, &mut removed, &mut edits);

    // Pass 3: param list detection, generic params/arguments, `as`/
    // `satisfies`, annotations, return annotations, non-null `!`.
    let mut is_param = precompute_param_parens(source, &tokens, &removed);
    // Recompute after var pass only matters for removed tokens; a stale
    // true for a removed paren is harmless since scan skips removed.
    let mut close_to_open: Vec<Option<usize>> = vec![None; len];
    for index in 0..len {
        if removed[index] {
            continue;
        }
        if is_punct(source, &tokens, index, "(")
            && let Some(close) = matching_bracket(source, &tokens, index)
        {
            close_to_open[close] = Some(index);
        }
    }
    // Mark any param parens that became removed as false.
    for index in 0..len {
        if is_param[index] && removed[index] {
            is_param[index] = false;
        }
    }

    let expression_end = |tokens: &[Tok], removed: &[bool], index: usize| -> bool {
        let Some(prev) = (0..index).rev().find(|&i| !removed[i]) else {
            return false;
        };
        let token = tokens[prev];
        match token.kind {
            TokKind::Ident => {
                let text = tok(source, tokens, prev);
                !matches!(
                    text,
                    "return"
                        | "throw"
                        | "case"
                        | "delete"
                        | "void"
                        | "typeof"
                        | "new"
                        | "in"
                        | "of"
                        | "yield"
                        | "await"
                        | "else"
                        | "do"
                        | "const"
                        | "let"
                        | "var"
                        | "export"
                        | "import"
                        | "default"
                        | "extends"
                        | "implements"
                )
            }
            TokKind::Number | TokKind::Str | TokKind::Template | TokKind::Regex => true,
            TokKind::Punct => matches!(tok(source, tokens, prev), ")" | "]" | "}"),
        }
    };

    let import_export_ranges: Vec<(usize, usize)> = {
        let mut ranges = Vec::new();
        let mut index = 0;
        while index < len {
            if !removed[index] && is_ident(source, &tokens, index, "import") {
                let end = import_statement_end(source, &tokens, index);
                ranges.push((index, end));
                index = end.max(index + 1);
            } else if !removed[index]
                && is_ident(source, &tokens, index, "export")
                && (is_punct(source, &tokens, index + 1, "{")
                    || is_punct(source, &tokens, index + 1, "*")
                    || is_ident(source, &tokens, index + 1, "as"))
            {
                let end = if is_punct(source, &tokens, index + 1, "{") {
                    matching_bracket(source, &tokens, index + 1).map_or_else(
                        || statement_end(len, source, &tokens, index),
                        |close| import_statement_end(source, &tokens, close).max(close + 1),
                    )
                } else {
                    statement_end(len, source, &tokens, index)
                };
                ranges.push((index, end));
                index = end.max(index + 1);
            } else {
                index += 1;
            }
        }
        ranges
    };
    let in_import_export = |index: usize| import_export_ranges.iter().any(|(start, end)| index >= *start && index < *end);

    let mut stack: Vec<usize> = Vec::new();
    let mut param_default: Vec<bool> = vec![false; len];
    let mut i = 0;
    while i < len {
        if removed[i] {
            i += 1;
            continue;
        }
        let text = tok(source, &tokens, i);
        // Track bracket context.
        if tokens[i].kind == TokKind::Punct && matches!(text, "(" | "[" | "{") {
            stack.push(i);
            i += 1;
            continue;
        }
        if tokens[i].kind == TokKind::Punct && matches!(text, ")" | "]" | "}") {
            stack.pop();
            i += 1;
            continue;
        }
        // Top-level param context: mark default-expression mode on `=` and
        // reset on `,` at the direct paren level.
        let top_open = stack.last().copied();
        if let Some(open) = top_open
            && is_param.get(open).copied().unwrap_or(false)
        {
            if text == "=" {
                param_default[open] = true;
            } else if text == "," {
                param_default[open] = false;
            }
        }
        // Generic type parameters/arguments before a call/declaration.
        if text == "<" && !in_import_export(i) {
            if let Some(after) = skip_angle(source, &tokens, i) {
                let prev = (0..i).rev().find(|&p| !removed[p]);
                let prev_text = prev.map(|p| tok(source, &tokens, p)).unwrap_or("");
                let next_text = tok(source, &tokens, after);
                let adjacent_prev = prev.is_some_and(|p| tokens[p].end == tokens[i].start);
                let adjacent_next = after < len && tokens[after].start == tokens[after - 1].end;
                let prev_allows = matches!(
                    prev_text,
                    "=" | "(" | "," | "return" | "=>" | ":" | "function" | "class" | "async" | "extends"
                ) || (tokens.get(prev.unwrap_or(usize::MAX)).is_some_and(|p| p.kind == TokKind::Ident) && adjacent_prev);
                let next_allows = matches!(next_text, "(" | "{" | "extends" | "implements" | "=" | "=>")
                    && (adjacent_next || matches!(next_text, "extends" | "implements"));
                let contents_ok = (i + 1..after.saturating_sub(1)).all(|p| {
                    if removed[p] || tokens[p].kind != TokKind::Punct {
                        return true;
                    }
                    matches!(
                        tok(source, &tokens, p),
                        "," | "." | "<" | ">" | "?" | ":" | "|" | "&" | "(" | ")" | "[" | "]" | "{" | "}" | "=>" | "..." | ";"
                    )
                });
                if prev_allows && next_allows && contents_ok {
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, after);
                    i = after;
                    continue;
                }
            }
        }
        // `as` / `satisfies` assertions.
        if (is_ident(source, &tokens, i, "as") || is_ident(source, &tokens, i, "satisfies"))
            && !in_import_export(i)
            && expression_end(&tokens, &removed, i)
            && i + 1 < len
            && !removed[i + 1]
        {
            let next = &tokens[i + 1];
            let next_text = tok(source, &tokens, i + 1);
            let type_start = next.kind == TokKind::Ident
                || next.kind == TokKind::Str
                || next.kind == TokKind::Number
                || next.kind == TokKind::Template
                || matches!(next_text, "{" | "[" | "(" | "<");
            if type_start {
                if let Ok(end) = skip_type(source, &tokens, i + 1) {
                    if end > i + 1 {
                        mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                        i = end;
                        continue;
                    }
                }
            }
        }
        // Parameter type annotation (colon directly inside a param paren).
        if text == ":"
            && let Some(open) = top_open
            && is_param.get(open).copied().unwrap_or(false)
            && !param_default[open]
        {
            // Optional parameter `x?: T`: also remove the `?`.
            let prev = (0..i).rev().find(|&p| !removed[p]);
            if let Some(prev) = prev
                && is_punct(source, &tokens, prev, "?")
            {
                mark_removed(source, &tokens, &mut removed, &mut edits, prev, prev + 1);
            }
            if let Ok(end) = skip_type(source, &tokens, i + 1) {
                if end > i + 1 {
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                    i = end;
                    continue;
                }
            }
        }
        // Return type annotation after a parameter list.
        if text == ":"
            && i > 0
            && is_punct(source, &tokens, i - 1, ")")
            && close_to_open
                .get(i - 1)
                .and_then(|value| *value)
                .is_some_and(|open| is_param.get(open).copied().unwrap_or(false))
        {
            if let Ok(end) = skip_type(source, &tokens, i + 1) {
                if end > i + 1 {
                    mark_removed(source, &tokens, &mut removed, &mut edits, i, end);
                    i = end;
                    continue;
                }
            }
        }
        // Non-null assertion `expr!`.
        if text == "!" && expression_end(&tokens, &removed, i) {
            mark_removed(source, &tokens, &mut removed, &mut edits, i, i + 1);
            i += 1;
            continue;
        }
        i += 1;
    }

    // Remove leftover `is_param` entries pointing at removed tokens to
    // satisfy any later passes; currently only used above.
    for flag in &mut is_param {
        *flag = false;
    }

    // Strip `type` specifiers inside import/export clauses that were not
    // already handled (e.g. `export { type X }` without `export type`).
    strip_module_specifier_types(source, &tokens, &mut removed, &mut edits, 0, len);

    Ok(edits.apply(source))
}

/// Bounded TypeScript-to-JavaScript stripper for local plugin sources.
///
/// Supported: `type`/`interface` aliases, `import type`/`export type`,
/// inline `type` import/export specifiers, `as`/`satisfies` assertions,
/// variable/parameter/return annotations, optional/rest parameters,
/// generic type parameters and call type arguments, `declare` statements,
/// simple string/number `enum`s (transformed to frozen objects), and
/// decorator removal. Unsupported constructs (namespaces, computed enum
/// initializers, JSX, advanced TS-only syntax) return a clear error or are
/// left for the JS parser to reject loudly.
pub(crate) fn transpile_typescript(source: &str) -> Result<String, String> {
    strip_ts_impl(source)
}

// ---------------------------------------------------------------------------
// Local package / bare-specifier resolution and shims
// ---------------------------------------------------------------------------

pub(crate) fn is_supported_plugin_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| matches!(ext, "js" | "mjs" | "ts" | "tsx"))
}

pub(crate) fn is_typescript_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| ext == "ts" || ext == "tsx")
}

fn is_remote_spec(spec: &str) -> bool {
    spec.starts_with("http://")
        || spec.starts_with("https://")
        || spec.starts_with("git+")
        || spec.starts_with("git:")
        || spec.starts_with("github:")
        || spec.starts_with("gitlab:")
        || spec.starts_with("npm:")
        || spec.starts_with("ssh://")
        || spec.ends_with(".git")
}

fn node_modules_roots(base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cursor = Some(base);
    while let Some(dir) = cursor {
        out.push(dir.join("node_modules"));
        cursor = dir.parent();
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let home = PathBuf::from(home);
        out.push(home.join(".cache/opencode/node_modules"));
        out.push(home.join(".local/share/opencode/node_modules"));
        out.push(home.join(".config/opencode/node_modules"));
        out.push(home.join(".opencode/node_modules"));
    }
    for var in ["OPENCODE_RUST_GLOBAL_DIR", "OPENCODE_GLOBAL_DIRECTORY"] {
        if let Ok(dir) = crate::types::env_var_compat(var)
            && !dir.is_empty()
        {
            out.push(PathBuf::from(dir).join("node_modules"));
        }
    }
    out
}

/// Candidate package.json entrypoints, following the subset of Node's
/// `exports` conditions that matters for local ESM plugins.
fn package_entrypoint(package_dir: &Path, subpath: &str) -> Option<PathBuf> {
    let package_json = package_dir.join("package.json");
    let parsed = std::fs::read_to_string(&package_json)
        .ok()
        .and_then(|text| serde_json::from_str::<JsonValue>(&text).ok());
    if let Some(parsed) = &parsed {
        if let Some(exports) = parsed.get("exports") {
            if let Some(found) = resolve_exports(exports, subpath, package_dir) {
                return Some(found);
            }
        }
        if subpath == "." {
            for key in ["module", "main"] {
                if let Some(value) = parsed.get(key).and_then(JsonValue::as_str) {
                    let candidate = normalize_join(package_dir, value);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        } else {
            let relative = subpath.trim_start_matches("./");
            let candidate = normalize_join(package_dir, relative);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if subpath == "." {
        for name in [
            "index.ts",
            "index.tsx",
            "index.js",
            "index.mjs",
            "server.js",
            "server.mjs",
            "server.ts",
        ] {
            let candidate = package_dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    } else {
        let relative = subpath.trim_start_matches("./");
        let candidate = package_dir.join(relative);
        if let Some(file) = resolve_file_candidate(&candidate) {
            return Some(file);
        }
    }
    None
}

fn resolve_file_candidate(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    for suffix in ["ts", "tsx", "js", "mjs"] {
        let mut with_ext = candidate.as_os_str().to_os_string();
        with_ext.push(".");
        with_ext.push(suffix);
        let with_ext = PathBuf::from(with_ext);
        if with_ext.is_file() {
            return Some(with_ext);
        }
    }
    if candidate.is_dir() {
        for name in ["index.ts", "index.tsx", "index.js", "index.mjs"] {
            let index = candidate.join(name);
            if index.is_file() {
                return Some(index);
            }
        }
    }
    None
}

fn resolve_exports(exports: &JsonValue, subpath: &str, package_dir: &Path) -> Option<PathBuf> {
    let key = if subpath.is_empty() { "." } else { subpath };
    match exports {
        JsonValue::String(value) => {
            if key == "." {
                return resolve_file_candidate(&normalize_join(package_dir, value));
            }
            None
        }
        JsonValue::Array(items) => {
            for item in items {
                if let Some(found) = resolve_exports(item, subpath, package_dir) {
                    return Some(found);
                }
            }
            None
        }
        JsonValue::Object(map) => {
            // Conditions object (no subpath keys) applies only to ".".
            let has_subpath_keys = map.keys().any(|k| k.starts_with('.'));
            if has_subpath_keys {
                if let Some(target) = map.get(key) {
                    return resolve_export_target(target, package_dir);
                }
                // Pattern subpath exports (`./*`).
                for (pattern, target) in map {
                    if let Some(prefix) = pattern.strip_suffix('*')
                        && let Some(rest) = key.strip_prefix(prefix)
                    {
                        let rewritten = match target {
                            JsonValue::String(text) => JsonValue::String(text.replace('*', rest)),
                            other => other.clone(),
                        };
                        if let Some(found) = resolve_export_target(&rewritten, package_dir) {
                            return Some(found);
                        }
                    }
                }
                None
            } else if key == "." {
                resolve_export_target(exports, package_dir)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resolve_export_target(target: &JsonValue, package_dir: &Path) -> Option<PathBuf> {
    match target {
        JsonValue::String(value) => resolve_file_candidate(&normalize_join(package_dir, value)),
        JsonValue::Array(items) => items.iter().find_map(|item| resolve_export_target(item, package_dir)),
        JsonValue::Object(map) => {
            for condition in ["import", "module", "node", "default", "require", "browser"] {
                if let Some(value) = map.get(condition)
                    && let Some(found) = resolve_export_target(value, package_dir)
                {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn normalize_join(base: &Path, relative: &str) -> PathBuf {
    let joined = if Path::new(relative).is_absolute() {
        PathBuf::from(relative)
    } else {
        base.join(relative)
    };
    normalize_lexical(&joined)
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn parse_bare_spec(spec: &str) -> Option<(String, String)> {
    let spec = spec.trim();
    if spec.is_empty() || spec.starts_with('.') || spec.starts_with('/') || is_remote_spec(spec) {
        return None;
    }
    let (package, rest) = if spec.starts_with('@') {
        let mut parts = spec.splitn(3, '/');
        let scope = parts.next()?;
        let name = parts.next()?;
        if scope.len() < 2 || name.is_empty() {
            return None;
        }
        let package = format!("{scope}/{name}");
        (package, parts.next())
    } else {
        let mut parts = spec.splitn(2, '/');
        let name = parts.next()?;
        if name.is_empty() {
            return None;
        }
        (name.to_string(), parts.next())
    };
    let subpath = rest.map(|rest| format!("./{rest}")).unwrap_or_else(|| ".".to_string());
    Some((package, subpath))
}

/// Resolve a local package specifier (e.g. `my-plugin`,
/// `@scope/pkg/subpath`) from `bases`' ancestor `node_modules` plus
/// common local/global caches. Never installs or touches the network.
pub(crate) fn resolve_package_directory_in(spec: &str, bases: &[PathBuf]) -> Option<PathBuf> {
    let (package, _) = parse_bare_spec(spec)?;
    let mut seen: Vec<PathBuf> = Vec::new();
    for base in bases {
        for node_modules in node_modules_roots(base) {
            let candidate = node_modules.join(&package);
            if candidate.is_dir() && !seen.contains(&candidate) {
                seen.push(candidate.clone());
                if candidate.join("package.json").is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Resolve a configured plugin specifier to a local directory or file.
/// Returns `None` for remote specs and packages that are not installed
/// locally (callers log a clear skip/refusal).
pub(crate) fn resolve_plugin_spec(spec: &str, document_dir: &Path, location: &str) -> Option<PathBuf> {
    let spec = spec.trim();
    if spec.is_empty() || is_remote_spec(spec) {
        return None;
    }
    if let Some((package, _subpath)) = parse_bare_spec(spec) {
        let bases = vec![document_dir.to_path_buf(), PathBuf::from(location)];
        if let Some(dir) = resolve_package_directory_in(&package, &bases) {
            return Some(dir);
        }
        return None;
    }
    None
}

/// Resolve a bare import as seen from `base_file` (plugin module or
/// nested module). Returns the local entrypoint file, never a remote
/// install. Shims are handled by [`resolve_shim`] before this runs.
pub(crate) fn resolve_bare_import(base_file: &Path, name: &str) -> Option<PathBuf> {
    let (package, subpath) = parse_bare_spec(name)?;
    let base_dir = base_file.parent().unwrap_or_else(|| Path::new("."));
    for node_modules in node_modules_roots(base_dir) {
        let dir = node_modules.join(&package);
        if dir.is_dir()
            && let Some(entry) = package_entrypoint(&dir, &subpath)
        {
            return Some(entry);
        }
    }
    None
}

/// Resolve a package directory entrypoint (`package.json` exports/main/
/// module, else conventional server/index files, including TS sources).
pub(crate) fn directory_entrypoint_enhanced(directory: &Path) -> Option<PathBuf> {
    let package_json = directory.join("package.json");
    if package_json.is_file() {
        if let Some(entry) = package_entrypoint(directory, ".") {
            return Some(entry);
        }
    }
    for name in [
        "server.ts",
        "server.tsx",
        "server.js",
        "server.mjs",
        "index.ts",
        "index.tsx",
        "index.js",
        "index.mjs",
    ] {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn is_remote_plugin_spec(spec: &str) -> bool {
    is_remote_spec(spec)
}

pub(crate) fn describe_unresolved_plugin_spec(spec: &str) -> String {
    if is_remote_spec(spec) {
        format!("remote/npm plugin installs are unsupported (no network): {spec}")
    } else if parse_bare_spec(spec).is_some() {
        format!("npm plugin package is not installed locally (no network install): {spec}")
    } else {
        format!("unsupported plugin specifier: {spec}")
    }
}

// ---------------------------------------------------------------------------
// Shims for @opencode/* and effect
// ---------------------------------------------------------------------------

pub(crate) fn resolve_shim(name: &str) -> Option<&'static str> {
    match name {
        "@opencode/plugin"
        | "@opencode/plugin/promise"
        | "@opencode/plugin/promise/plugin"
        | "@opencode/plugin/index"
        | "@opencode/plugin/promise/index" => Some("opencode-shim:plugin"),
        "@opencode/plugin/effect" | "@opencode/plugin/effect/plugin" | "@opencode/plugin/effect/index" => Some("opencode-shim:plugin"),
        "@opencode/schema/rpc" | "@opencode/plugin/rpc" => Some("opencode-shim:schema-rpc"),
        "@opencode/schema/tool" => Some("opencode-shim:schema-tool"),
        "effect" | "effect/Effect" | "effect/Schema" | "effect/Option" | "effect/Stream" | "effect/Layer" | "effect/Context"
        | "effect/Brand" | "effect/Function" => Some("opencode-shim:effect"),
        _ => None,
    }
}

const SHIM_PLUGIN: &str = r"
const shim = globalThis.__opencode_shim || {};
export const Plugin = shim.Plugin || { define: (plugin) => plugin };
export const definePlugin = Plugin.define;
export const Rpc = shim.Rpc || { define: (definition) => definition };
export const Worktree = shim.Worktree || {
  OperationError: class WorktreeOperationError extends Error {
    constructor(options) {
      const value = typeof options === 'string' ? { message: options } : (options || {});
      super(value.message === undefined ? 'Worktree operation failed' : String(value.message));
      this.name = 'Worktree.OperationError';
      this._tag = 'Worktree.OperationError';
      if (value.forceRequired !== undefined) this.forceRequired = value.forceRequired;
    }
  },
  StrategyID: { make: (value) => String(value) },
};
export const Tool = shim.Tool || { Error: class ToolError extends Error { constructor(options) { super(typeof options === 'string' ? options : options && options.message || 'Tool failed'); this._tag = 'Tool.Error'; this.name = 'Tool.Error'; if (options && typeof options === 'object') { this.metadata = options.metadata; this.error = options.error; } } } };
export default Plugin;
";

const SHIM_SCHEMA_RPC: &str = r"
function checkReserved(definition) {
  const methods = (definition && definition.methods) || {};
  for (const method of Object.values(methods)) {
    const errors = (method && typeof method === 'object' && method.errors) || {};
    for (const name of Object.keys(errors)) {
      if (name.startsWith('rpc.')) {
        throw new Error('rpc error name reserved: ' + name);
      }
    }
  }
  return definition;
}
export const Rpc = (globalThis.__opencode_shim && globalThis.__opencode_shim.Rpc) || { define: checkReserved };
export default Rpc;
";

const SHIM_SCHEMA_TOOL: &str = r"
const shim = globalThis.__opencode_shim || {};
const Tool = shim.Tool;
export const Error = Tool.Error;
export const ToolNamespace = Tool;
export const idempotent = Tool.idempotent;
export const durable = Tool.durable;
export const isIdempotent = Tool.isIdempotent;
export const durablePhases = Tool.durablePhases;
export { Tool };
export default Tool;
";

const SHIM_EFFECT: &str = r"
const Effect = globalThis.__opencode_effect;
const Schema = globalThis.__opencode_schema;
const Option = globalThis.__opencode_option;
const unsupported = globalThis.__opencode_unsupported_family;
const Stream = globalThis.__opencode_stream || unsupported('Stream');
const Layer = unsupported('Layer');
const Context = unsupported('Context');
const Fiber = unsupported('Fiber');
const Cause = unsupported('Cause');
const Exit = unsupported('Exit');
const Deferred = unsupported('Deferred');
const Ref = unsupported('Ref');
const Clock = unsupported('Clock');
const Duration = unsupported('Duration');
const Schedule = unsupported('Schedule');
const DateTime = unsupported('DateTime');
const Brand = unsupported('Brand');
const Types = unsupported('Types');
const JsonSchema = unsupported('JsonSchema');
const Result = globalThis.__opencode_result;
export { Effect, Schema, Option, Stream, Layer, Context, Fiber, Cause, Exit, Deferred, Ref, Clock, Duration, Schedule, DateTime, Brand, Types, JsonSchema, Result };
export const some = Option.some;
export const none = Option.none;
export const nominal = (value) => value;
export default Effect;
";

pub(crate) fn shim_source(key: &str) -> Option<&'static str> {
    match key {
        "opencode-shim:plugin" => Some(SHIM_PLUGIN),
        "opencode-shim:schema-rpc" => Some(SHIM_SCHEMA_RPC),
        "opencode-shim:schema-tool" => Some(SHIM_SCHEMA_TOOL),
        "opencode-shim:effect" => Some(SHIM_EFFECT),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// JS host prelude (Effect emulation, Schema, tools/commands/hooks/artifacts)
// ---------------------------------------------------------------------------

pub(crate) const HOST_PRELUDE: &str = include_str!("plugin_host_prelude.js");

/// Sentinel error returned by `plugin_rpc::host_request` when a location
/// has no loaded plugin host thread (no targets / no plugins).
pub(crate) const NO_PLUGIN_HOST: &str = "__opencode_no_plugin_host__";

fn js_error_text(ctx: &Ctx<'_>, error: &JsError) -> String {
    match error {
        JsError::Exception => {
            let value = ctx.catch();
            if let Some(object) = value.as_object()
                && let Ok(message) = object.get::<_, String>("message")
            {
                return message;
            }
            match value.into_string() {
                Some(text) => text.to_string().unwrap_or_else(|_| format!("{error}")),
                None => format!("{error}"),
            }
        }
        other => format!("{other}"),
    }
}

pub(crate) fn handle_host_request(ctx: &Ctx<'_>, op: &str, payload: &JsonValue) -> Result<JsonValue, String> {
    let dispatch: Function<'_> = ctx
        .globals()
        .get("__opencode_host_dispatch")
        .map_err(|error| format!("plugin host dispatch missing: {}", js_error_text(ctx, &error)))?;
    let payload_text = serde_json::to_string(payload).map_err(|error| error.to_string())?;
    let raw: Value<'_> = dispatch
        .call((op.to_string(), payload_text))
        .map_err(|error| js_error_text(ctx, &error))?;
    let settled = if let Ok(promise) = Promise::from_value(raw.clone()) {
        promise.finish::<Value<'_>>().map_err(|error| js_error_text(ctx, &error))?
    } else {
        raw
    };
    let text: String = match settled.into_string() {
        Some(text) => text.to_string().map_err(|error| js_error_text(ctx, &error))?,
        None => return Err("plugin host dispatch returned non-string result".to_string()),
    };
    let parsed: JsonValue = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    if let Some(error) = parsed.get("err").and_then(JsonValue::as_str) {
        return Err(error.to_string());
    }
    Ok(parsed.get("ok").cloned().unwrap_or(JsonValue::Null))
}

/// Finish a plugin JS value: resolve a Promise (pumping jobs), then run
/// an Effect result through the scoped JS emulation when present.
pub(crate) fn settle_effect_value<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Value<'js>, String> {
    let settled = if let Ok(promise) = Promise::from_value(value.clone()) {
        promise.finish::<Value<'js>>().map_err(|error| js_error_text(ctx, &error))?
    } else {
        value
    };
    if let Ok(helper) = ctx.globals().get::<_, Function>("__opencode_settle_effect") {
        let out: Value<'js> = helper.call((settled,)).map_err(|error| js_error_text(ctx, &error))?;
        if let Ok(promise) = Promise::from_value(out.clone()) {
            return promise.finish::<Value<'js>>().map_err(|error| js_error_text(ctx, &error));
        }
        return Ok(out);
    }
    Ok(settled)
}

// ---------------------------------------------------------------------------
// Rust-side plugin host API (used by session prompt loop / routes)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PluginToolInfo {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: JsonValue,
    pub(crate) output_schema: Option<JsonValue>,
    pub(crate) namespace: Option<String>,
    pub(crate) permission: Option<String>,
    pub(crate) codemode: Option<JsonValue>,
}

impl PluginToolInfo {
    pub(crate) fn permission_action(&self) -> String {
        self.permission
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.id.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PluginToolOutcome {
    Ok { text: String, result: JsonValue },
    Error { message: String, metadata: Option<JsonValue> },
}

static PENDING_SDK_PLUGINS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::collections::HashSet<String>>>> =
    std::sync::OnceLock::new();

fn pending_sdk_plugins() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::collections::HashSet<String>>> {
    PENDING_SDK_PLUGINS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn sdk_location_key(location: &str) -> String {
    std::fs::canonicalize(location)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| location.to_string())
}

/// Test seam state for the upstream SDK-plugin activation window: while a
/// location has pending SDK plugins, config providers are not yet exposed by
/// `/api/provider` (upstream activates config providers after SDK plugins).
pub(crate) fn set_sdk_plugin_pending(location: &str, plugin_id: &str, pending: bool) {
    if location.trim().is_empty() || plugin_id.trim().is_empty() {
        return;
    }
    let key = sdk_location_key(location);
    let mut guard = pending_sdk_plugins().lock().unwrap_or_else(|error| error.into_inner());
    if pending {
        guard.entry(key).or_default().insert(plugin_id.to_string());
    } else if let Some(set) = guard.get_mut(&key) {
        set.remove(plugin_id);
        if set.is_empty() {
            guard.remove(&key);
        }
    }
}

pub(crate) fn has_pending_sdk_plugins(location: &str) -> bool {
    let key = sdk_location_key(location);
    let guard = pending_sdk_plugins().lock().unwrap_or_else(|error| error.into_inner());
    guard.get(&key).is_some_and(|set| !set.is_empty())
}

pub(crate) fn host_fs_mkdir(path: &str) -> bool {
    if path.trim().is_empty() {
        return false;
    }
    std::fs::create_dir_all(path).is_ok()
}

pub(crate) fn host_fs_realpath(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|value| value.display().to_string())
        .unwrap_or_else(|_| path.to_string())
}

pub(crate) fn host_fs_exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

/// Bounded local process execution for worktree plugin callbacks
/// (`Bun.spawn`). Args/options arrive as JSON from the plugin host prelude;
/// output is returned as JSON `{code, stdout, stderr}`.
pub(crate) fn host_spawn(args_json: &str, options_json: &str) -> String {
    use std::io::Read as _;
    let error_json = |message: String| serde_json::json!({"code": -1, "stdout": "", "stderr": message}).to_string();
    let args: Vec<String> = match serde_json::from_str(args_json) {
        Ok(value) => value,
        Err(error) => return error_json(format!("Bun.spawn argv parse failed: {error}")),
    };
    if args.is_empty() || args.len() > 128 {
        return error_json("Bun.spawn expects 1..128 argv entries".to_string());
    }
    if args.iter().any(|arg| arg.len() > 16 * 1024) {
        return error_json("Bun.spawn argument too long".to_string());
    }
    let options: JsonValue = serde_json::from_str(options_json).unwrap_or(JsonValue::Null);
    let mut command = std::process::Command::new(&args[0]);
    command.args(&args[1..]);
    if let Some(cwd) = options.get("cwd").and_then(JsonValue::as_str).filter(|value| !value.is_empty()) {
        command.current_dir(cwd);
    }
    if let Some(env) = options.get("env").and_then(JsonValue::as_object) {
        for (key, value) in env {
            if let Some(text) = value.as_str() {
                command.env(key, text);
            }
        }
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    const OUTPUT_CAP_BYTES: usize = 256 * 1024;
    let truncate = |bytes: &[u8]| -> String {
        let text = String::from_utf8_lossy(bytes).into_owned();
        if text.len() > OUTPUT_CAP_BYTES {
            let mut end = OUTPUT_CAP_BYTES;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}... [truncated]", &text[..end])
        } else {
            text
        }
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return error_json(format!("Bun.spawn failed: {error}")),
    };
    let spawn_capped_reader = |reader: Option<Box<dyn std::io::Read + Send>>| {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let thread_buf = std::sync::Arc::clone(&buf);
        let handle = std::thread::spawn(move || {
            let Some(mut reader) = reader else { return };
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut out) = thread_buf.lock() {
                            // Keep one extra byte so truncation is observable.
                            let room = (OUTPUT_CAP_BYTES + 1).saturating_sub(out.len());
                            if room > 0 {
                                out.extend_from_slice(&chunk[..room.min(n)]);
                            }
                        }
                    }
                }
            }
        });
        (buf, handle)
    };
    let (stdout_buf, stdout_reader) = spawn_capped_reader(child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>));
    let (stderr_buf, stderr_reader) = spawn_capped_reader(child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                crate::tools::join_reader_grace(stdout_reader);
                crate::tools::join_reader_grace(stderr_reader);
                return error_json(format!("Bun.spawn wait failed: {error}"));
            }
        }
    };
    crate::tools::join_reader_grace(stdout_reader);
    crate::tools::join_reader_grace(stderr_reader);
    let stdout = stdout_buf.lock().map(|buf| buf.clone()).unwrap_or_default();
    let stderr = stderr_buf.lock().map(|buf| buf.clone()).unwrap_or_default();
    match status {
        Some(status) => serde_json::json!({
            "code": status.code().unwrap_or(-1),
            "stdout": truncate(&stdout),
            "stderr": truncate(&stderr),
        })
        .to_string(),
        None => error_json(format!("Bun.spawn timed out after 30s: {}", truncate(&stderr))),
    }
}

fn host_request(location: &str, op: &str, payload: JsonValue) -> Result<JsonValue, String> {
    crate::plugin_rpc::host_request(location, op, payload)
}

fn worktree_host_request(location: &str, boot: &JsonValue, op: &str, payload: JsonValue) -> Result<JsonValue, String> {
    crate::plugin_rpc::host_request_with_boot(location, Some(boot.clone()), op, payload)
}

/// Bootstrap the Rust plugin host for a worktree project's canonical plugin
/// config location and return the JS engine's strategy/row snapshot.
pub(crate) fn plugin_worktree_boot(location: &str, boot: &JsonValue) -> Result<JsonValue, String> {
    worktree_host_request(location, boot, "worktree_boot", boot.clone())
}

/// Create through a selected plugin worktree strategy. `input` carries the
/// precomputed `{directory, sourceDirectory, branch?}` target.
pub(crate) fn plugin_worktree_create(location: &str, boot: &JsonValue, strategy_id: &str, input: &JsonValue) -> Result<JsonValue, String> {
    let payload = serde_json::json!({
        "boot": boot,
        "projectID": boot.get("projectID").cloned().unwrap_or(JsonValue::Null),
        "strategyID": strategy_id,
        "input": input,
    });
    worktree_host_request(location, boot, "worktree_create", payload)
}

pub(crate) fn plugin_worktree_remove(location: &str, boot: &JsonValue, strategy_id: &str, input: &JsonValue) -> Result<JsonValue, String> {
    let payload = serde_json::json!({
        "boot": boot,
        "projectID": boot.get("projectID").cloned().unwrap_or(JsonValue::Null),
        "strategyID": strategy_id,
        "input": input,
    });
    worktree_host_request(location, boot, "worktree_remove", payload)
}

pub(crate) fn plugin_worktree_refresh(location: &str, boot: &JsonValue, roots: &[String]) -> Result<JsonValue, String> {
    let payload = serde_json::json!({
        "boot": boot,
        "projectID": boot.get("projectID").cloned().unwrap_or(JsonValue::Null),
        "roots": roots,
    });
    worktree_host_request(location, boot, "worktree_refresh", payload)
}

fn is_no_host(error: &str) -> bool {
    error == NO_PLUGIN_HOST
}

pub(crate) fn plugin_tools(location: &str) -> Vec<PluginToolInfo> {
    if location.trim().is_empty() {
        return Vec::new();
    }
    let result = match host_request(location, "tools", JsonValue::Null) {
        Ok(value) => value,
        Err(error) => {
            if !is_no_host(&error) {
                tracing::warn!(target: "plugin_host", location, error = %error, "plugin tools query failed");
            }
            return Vec::new();
        }
    };
    let Some(tools) = result.get("tools").and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter_map(|tool| {
            let id = tool.get("id").and_then(JsonValue::as_str)?.to_string();
            let name = tool.get("name").and_then(JsonValue::as_str)?.to_string();
            let description = tool.get("description").and_then(JsonValue::as_str).unwrap_or("").to_string();
            let parameters = tool.get("parameters").cloned().unwrap_or_else(|| serde_json::json!({}));
            Some(PluginToolInfo {
                id,
                name,
                description,
                parameters,
                output_schema: tool.get("output_schema").cloned(),
                namespace: tool.get("namespace").and_then(JsonValue::as_str).map(str::to_string),
                permission: tool.get("permission").and_then(JsonValue::as_str).map(str::to_string),
                codemode: tool.get("codemode").cloned(),
            })
        })
        .collect()
}

pub(crate) fn call_plugin_tool(location: &str, id: &str, input: &JsonValue, context: &JsonValue) -> PluginToolOutcome {
    let payload = serde_json::json!({
        "id": id,
        "input": input,
        "context": context,
    });
    let result = match host_request(location, "call_tool", payload) {
        Ok(value) => value,
        Err(error) if is_no_host(&error) => {
            return PluginToolOutcome::Error {
                message: format!("Tool is not available for this request: {id}"),
                metadata: None,
            };
        }
        Err(error) => {
            return PluginToolOutcome::Error {
                message: error,
                metadata: None,
            };
        }
    };
    match result.get("kind").and_then(JsonValue::as_str) {
        Some("ok") => PluginToolOutcome::Ok {
            text: result.get("text").and_then(JsonValue::as_str).unwrap_or("").to_string(),
            result: result.get("result").cloned().unwrap_or(JsonValue::Null),
        },
        _ => PluginToolOutcome::Error {
            message: result
                .get("message")
                .and_then(JsonValue::as_str)
                .unwrap_or("Tool execution failed")
                .to_string(),
            metadata: result.get("metadata").cloned(),
        },
    }
}

pub(crate) fn trigger_hook(location: &str, domain: &str, name: &str, event: &JsonValue) -> Result<JsonValue, String> {
    if location.trim().is_empty() {
        return Ok(event.clone());
    }
    let payload = serde_json::json!({
        "domain": domain,
        "name": name,
        "event": event,
    });
    match host_request(location, "trigger_hook", payload) {
        Ok(value) => Ok(value),
        Err(error) if is_no_host(&error) => Ok(event.clone()),
        Err(error) => Err(error),
    }
}

pub(crate) fn plugin_command_list(location: &str) -> Vec<JsonValue> {
    if location.trim().is_empty() {
        return Vec::new();
    }
    match host_request(location, "commands", JsonValue::Null) {
        Ok(result) => result.get("commands").and_then(JsonValue::as_array).cloned().unwrap_or_default(),
        Err(error) if is_no_host(&error) => Vec::new(),
        Err(error) => {
            tracing::warn!(target: "plugin_host", location, error = %error, "plugin commands query failed");
            Vec::new()
        }
    }
}

pub(crate) fn plugin_command_execute(location: &str, name: &str, invocation: &JsonValue) -> Result<JsonValue, String> {
    let payload = serde_json::json!({
        "name": name,
        "invocation": invocation,
    });
    match host_request(location, "run_command", payload) {
        Ok(value) => Ok(value),
        Err(error) if is_no_host(&error) => Ok(serde_json::json!({"kind": "not_found"})),
        Err(error) => Err(error),
    }
}

pub(crate) fn plugin_artifact_providers(location: &str) -> (Vec<JsonValue>, Option<String>) {
    if location.trim().is_empty() {
        return (Vec::new(), None);
    }
    match host_request(location, "artifact_providers", JsonValue::Null) {
        Ok(result) => {
            let providers = result.get("providers").and_then(JsonValue::as_array).cloned().unwrap_or_default();
            let default = result.get("default").and_then(JsonValue::as_str).map(str::to_string);
            (providers, default)
        }
        Err(error) if is_no_host(&error) => (Vec::new(), None),
        Err(error) => {
            tracing::warn!(target: "plugin_host", location, error = %error, "plugin artifact providers query failed");
            (Vec::new(), None)
        }
    }
}

/// Apply a declarative artifact-transform editor operation list to the
/// location's live plugin host (`remove` / `default`). Used by the
/// env-gated test seam to mirror upstream `Artifact.Service.transform`
/// removal semantics without inventing a public production API.
pub(crate) fn plugin_artifact_transform(location: &str, operations: &JsonValue) -> Result<JsonValue, String> {
    if location.trim().is_empty() {
        return Err("plugin artifact transform requires a location".to_string());
    }
    let payload = serde_json::json!({"operations": operations});
    host_request(location, "artifact_transform", payload)
}

pub(crate) fn plugin_artifact_call(location: &str, provider: &str, op: &str, payload: &JsonValue) -> Result<JsonValue, String> {
    let mut body = payload.clone();
    if let Some(object) = body.as_object_mut() {
        object.insert("provider".to_string(), JsonValue::String(provider.to_string()));
        object.insert("op".to_string(), JsonValue::String(op.to_string()));
    } else {
        body = serde_json::json!({
            "provider": provider,
            "op": op,
            "payload": payload,
        });
    }
    match host_request(location, "artifact_call", body) {
        Ok(value) => Ok(value),
        Err(error) if is_no_host(&error) => Ok(serde_json::json!({"__not_found": true})),
        Err(error) => Err(error),
    }
}

// Async wrappers for callers on the tokio runtime (session loop / routes):
// every plugin-host operation blocks on the location JS thread channel, so
// run it on the blocking pool.

pub(crate) async fn plugin_tools_async(location: &str) -> Vec<PluginToolInfo> {
    let location = location.to_string();
    tokio::task::spawn_blocking(move || plugin_tools(&location))
        .await
        .unwrap_or_default()
}

pub(crate) async fn call_plugin_tool_async(location: &str, id: &str, input: &JsonValue, context: &JsonValue) -> PluginToolOutcome {
    let location = location.to_string();
    let id = id.to_string();
    let input = input.clone();
    let context = context.clone();
    tokio::task::spawn_blocking(move || call_plugin_tool(&location, &id, &input, &context))
        .await
        .unwrap_or_else(|error| PluginToolOutcome::Error {
            message: format!("plugin tool task failed: {error}"),
            metadata: None,
        })
}

/// Whether `location` has an active plugin. Lets hook callers skip building
/// and serializing rich payloads when no plugin can consume them.
pub(crate) fn has_active_plugins(location: &str) -> bool {
    crate::plugin_rpc::loaded_location_has_active_plugins(location).unwrap_or(false)
}

/// Async variant: first-time plugin discovery/loading runs on the blocking
/// pool (QuickJS setup can take milliseconds), then later calls use the
/// cached registry state synchronously.
pub(crate) async fn has_active_plugins_async(location: &str) -> bool {
    if let Some(active) = crate::plugin_rpc::loaded_location_has_active_plugins(location) {
        return active;
    }
    let location = location.to_string();
    tokio::task::spawn_blocking(move || crate::plugin_rpc::location_has_active_plugins(&location))
        .await
        .unwrap_or(false)
}

/// Whether `location` has any active plugin registered for `(domain, name)`.
pub(crate) fn has_active_hook(location: &str, domain: &str, name: &str) -> bool {
    crate::plugin_rpc::loaded_location_has_hook(location, domain, name).unwrap_or(false)
}

/// Async variant: loads the location once on the blocking pool when needed.
pub(crate) async fn has_active_hook_async(location: &str, domain: &str, name: &str) -> bool {
    if let Some(active) = crate::plugin_rpc::loaded_location_has_hook(location, domain, name) {
        return active;
    }
    let location = location.to_string();
    let domain = domain.to_string();
    let name = name.to_string();
    tokio::task::spawn_blocking(move || crate::plugin_rpc::location_has_hook(&location, &domain, &name))
        .await
        .unwrap_or(false)
}

pub(crate) async fn trigger_hook_async(location: &str, domain: &str, name: &str, event: &JsonValue) -> Result<JsonValue, String> {
    if !has_active_hook_async(location, domain, name).await {
        return Ok(event.clone());
    }
    let location = location.to_string();
    let domain = domain.to_string();
    let name = name.to_string();
    let event = event.clone();
    tokio::task::spawn_blocking(move || trigger_hook(&location, &domain, &name, &event))
        .await
        .map_err(|error| format!("plugin hook task failed: {error}"))?
}

pub(crate) async fn plugin_command_list_async(location: &str) -> Vec<JsonValue> {
    let location = location.to_string();
    tokio::task::spawn_blocking(move || plugin_command_list(&location))
        .await
        .unwrap_or_default()
}

pub(crate) async fn plugin_command_execute_async(location: &str, name: &str, invocation: &JsonValue) -> Result<JsonValue, String> {
    let location = location.to_string();
    let name = name.to_string();
    let invocation = invocation.clone();
    tokio::task::spawn_blocking(move || plugin_command_execute(&location, &name, &invocation))
        .await
        .map_err(|error| format!("plugin command task failed: {error}"))?
}

pub(crate) async fn plugin_artifact_providers_async(location: &str) -> (Vec<JsonValue>, Option<String>) {
    let location = location.to_string();
    tokio::task::spawn_blocking(move || plugin_artifact_providers(&location))
        .await
        .unwrap_or_default()
}

pub(crate) async fn plugin_artifact_transform_async(location: &str, operations: &JsonValue) -> Result<JsonValue, String> {
    let location = location.to_string();
    let operations = operations.clone();
    tokio::task::spawn_blocking(move || plugin_artifact_transform(&location, &operations))
        .await
        .map_err(|error| format!("plugin artifact transform task failed: {error}"))?
}

pub(crate) async fn plugin_artifact_call_async(location: &str, provider: &str, op: &str, payload: &JsonValue) -> Result<JsonValue, String> {
    let location = location.to_string();
    let provider = provider.to_string();
    let op = op.to_string();
    let payload = payload.clone();
    tokio::task::spawn_blocking(move || plugin_artifact_call(&location, &provider, &op, &payload))
        .await
        .map_err(|error| format!("plugin artifact task failed: {error}"))?
}

pub(crate) async fn plugin_worktree_boot_async(location: &str, boot: &JsonValue) -> Result<JsonValue, String> {
    let location = location.to_string();
    let boot = boot.clone();
    tokio::task::spawn_blocking(move || plugin_worktree_boot(&location, &boot))
        .await
        .map_err(|error| format!("plugin worktree boot task failed: {error}"))?
}

pub(crate) async fn plugin_worktree_create_async(
    location: &str,
    boot: &JsonValue,
    strategy_id: &str,
    input: &JsonValue,
) -> Result<JsonValue, String> {
    let location = location.to_string();
    let boot = boot.clone();
    let strategy_id = strategy_id.to_string();
    let input = input.clone();
    tokio::task::spawn_blocking(move || plugin_worktree_create(&location, &boot, &strategy_id, &input))
        .await
        .map_err(|error| format!("plugin worktree create task failed: {error}"))?
}

pub(crate) async fn plugin_worktree_remove_async(
    location: &str,
    boot: &JsonValue,
    strategy_id: &str,
    input: &JsonValue,
) -> Result<JsonValue, String> {
    let location = location.to_string();
    let boot = boot.clone();
    let strategy_id = strategy_id.to_string();
    let input = input.clone();
    tokio::task::spawn_blocking(move || plugin_worktree_remove(&location, &boot, &strategy_id, &input))
        .await
        .map_err(|error| format!("plugin worktree remove task failed: {error}"))?
}

pub(crate) async fn plugin_worktree_refresh_async(location: &str, boot: &JsonValue, roots: &[String]) -> Result<JsonValue, String> {
    let location = location.to_string();
    let boot = boot.clone();
    let roots = roots.to_vec();
    tokio::task::spawn_blocking(move || plugin_worktree_refresh(&location, &boot, &roots))
        .await
        .map_err(|error| format!("plugin worktree refresh task failed: {error}"))?
}

#[cfg(test)]
mod ts_tests {
    use super::*;

    #[test]
    fn strips_type_alias_interface_import_type_and_annotations() {
        let source = r#"
import type { Foo, Bar } from "./types.js";
import { type Baz, keep } from "./mod.js";
export type Alias<T> = { value: T; nested?: Array<T> };

interface Thing extends Base {
  name: string;
}

export interface Other {
  id: number;
}

export async function greet(name: string, extra?: Foo): Promise<string> {
  const x: number = 1;
  const y = name as unknown as string;
  const z = { a: 1 } satisfies Record<string, number>;
  let value!: string;
  return `${y}:${x}:${z.a}:${value ?? ""}:${extra?.value ?? ""}:${keep}`;
}

const arrow = <T,>(input: T): T => input as T;
const generic = new Map<string, number>();
"#;
        let out = transpile_typescript(source).expect("transpile");
        assert!(!out.contains("import type"));
        assert!(!out.contains("export type"));
        assert!(!out.contains("interface Thing"));
        assert!(!out.contains("Other"));
        assert!(!out.contains("Foo, Bar"));
        assert!(!out.contains("type Baz"));
        assert!(out.contains("keep"), "{out}");
        assert!(out.contains("async function greet(name, extra)"), "{out}");
        assert!(!out.contains("Promise<string>"), "{out}");
        assert!(!out.contains("as unknown as string"), "{out}");
        assert!(!out.contains("satisfies"), "{out}");
        assert!(!out.contains("const arrow = <T,>"), "{out}");
        assert!(!out.contains("new Map<string"), "{out}");
        assert!(out.contains("const x = 1;"), "{out}");
    }

    #[test]
    fn strips_object_method_annotations_arrow_params_and_rest() {
        let source = r#"
export default {
  id: "typed",
  async setup(ctx: Context, options: Record<string, unknown> = { a: 1 }): Promise<void> {
    const fn = async (input: { a: number }, ...rest: string[]): Promise<{ value: string }> => {
      return { value: String(input.a) + rest.join(",") };
    };
    await ctx.tool.transform((editor: Editor): void => {
      editor.add({ name: "x", description: "d", input: {}, execute: async (value: any) => String(value) });
    });
  },
};
"#;
        let out = transpile_typescript(source).expect("transpile");
        assert!(out.contains("async setup(ctx, options = { a: 1 })"), "{out}");
        assert!(!out.contains("Promise<void>"), "{out}");
        assert!(out.contains("async (input, ...rest) =>"), "{out}");
        assert!(!out.contains("Editor"), "{out}");
        assert!(out.contains("async (value) =>"), "{out}");
    }

    #[test]
    fn transforms_enums_and_removes_decorators_and_declare() {
        let source = r#"
declare global { interface Window { x: number } }
declare const __DEV__: boolean;
function deco(..._args: unknown[]) { return (target: unknown) => target; }
@deco
export class Thing {
  method(): void {}
}
enum Color { Red, Green = 5, Blue }
const enum Flag { A = "a", B = "b" }
"#;
        let out = transpile_typescript(source).expect("transpile");
        assert!(!out.contains("declare"), "{out}");
        assert!(!out.contains("@deco"), "{out}");
        assert!(out.contains("const Color = Object.freeze"), "{out}");
        assert!(out.contains("\"Blue\": 6"), "{out}");
        assert!(out.contains("const Flag = Object.freeze"), "{out}");
    }

    #[test]
    fn rejects_namespace_and_computed_enum() {
        assert!(transpile_typescript("namespace Foo { export const x = 1; }").is_err());
        assert!(transpile_typescript("enum Bad { A = foo() }").is_err());
    }

    #[test]
    fn preserves_strings_templates_regex_and_import_as() {
        let source = r#"
import { foo as bar } from "./x.js";
const text = "as string interface";
const tpl = `value as number: ${bar}`;
const re = /as interface type/g;
const value = (bar as string).length;
"#;
        let out = transpile_typescript(source).expect("transpile");
        assert!(out.contains("foo as bar"), "{out}");
        assert!(out.contains("\"as string interface\""), "{out}");
        assert!(out.contains("`value as number: ${bar}`"), "{out}");
        assert!(out.contains("/as interface type/g"), "{out}");
        assert!(out.contains("(bar ).length") || out.contains("(bar).length"), "{out}");
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("opencode-rust-plugin-host-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolves_package_exports_subpaths_and_ts_entrypoint() {
        let root = temp_dir("pkg");
        let pkg = root.join("node_modules/@scope/plugin");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"@scope/plugin","type":"module","exports":{".":{"import":"./src/index.ts","default":"./src/index.js"},"./sub":"./src/sub.js"}}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("src/index.ts"), "export default {};\n").unwrap();
        std::fs::write(pkg.join("src/sub.js"), "export const sub = 1;\n").unwrap();
        let resolved = resolve_package_directory_in("@scope/plugin", &[root.clone()]).expect("package dir");
        assert_eq!(resolved, pkg);
        assert_eq!(package_entrypoint(&resolved, "."), Some(pkg.join("src/index.ts")));
        assert_eq!(package_entrypoint(&resolved, "./sub"), Some(pkg.join("src/sub.js")));
        assert_eq!(
            resolve_bare_import(&root.join("index.js"), "@scope/plugin/sub"),
            Some(pkg.join("src/sub.js"))
        );
        assert!(resolve_bare_import(&root.join("index.js"), "missing-pkg").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_and_missing_bare_specs_do_not_resolve() {
        let root = temp_dir("remote");
        assert!(resolve_plugin_spec("https://example.com/plugin.js", &root, &root.display().to_string()).is_none());
        assert!(resolve_plugin_spec("git+https://example.com/x.git", &root, &root.display().to_string()).is_none());
        assert!(resolve_plugin_spec("not-installed", &root, &root.display().to_string()).is_none());
        assert!(is_remote_plugin_spec("https://example.com/x.js"));
        assert!(describe_unresolved_plugin_spec("not-installed").contains("no network install"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;
    use serde_json::json;

    fn temp_root(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("opencode-rust-plugin-host-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_file(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn setup_config(root: &Path, config: &str, files: &[(&str, &str)]) {
        std::fs::write(root.join("opencode.json"), config).unwrap();
        for (relative, content) in files {
            write_file(root, relative, content);
        }
    }

    fn init_log() {
        let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    }

    #[test]
    fn pending_sdk_plugin_window_tracks_per_location() {
        let root = temp_root("pending-sdk");
        let location = root.display().to_string();
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let child_location = child.display().to_string();
        assert!(!has_pending_sdk_plugins(&location));
        set_sdk_plugin_pending(&location, "slow", true);
        assert!(has_pending_sdk_plugins(&location));
        assert!(!has_pending_sdk_plugins(&child_location));
        set_sdk_plugin_pending(&location, "other", true);
        set_sdk_plugin_pending(&location, "slow", false);
        assert!(has_pending_sdk_plugins(&location));
        set_sdk_plugin_pending(&location, "other", false);
        assert!(!has_pending_sdk_plugins(&location));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worktree_plugin_host_boot_create_refresh_remove_roundtrip() {
        init_log();
        let root = temp_root("worktree");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.email=test@opencode.test",
            "-c",
            "user.name=Test",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "root",
        ]);

        let destination = root.join("copies");
        let plugin = r#"
import { Plugin, Worktree } from "@opencode/plugin"

export default Plugin.define({
  id: "test.worktree",
  async setup(ctx) {
    const id = typeof ctx.options.strategy === "string" ? ctx.options.strategy : "test-copy"
    await ctx.worktree.transform((editor) =>
      editor.add({
        id,
        async create(input, { signal }) {
          await git(
            input.sourceDirectory,
            ["worktree", "add", "--detach", "--", input.directory, input.branch ?? "HEAD"],
            signal,
          )
          await ctx.storage.set(`tree:${input.directory}`, input.sourceDirectory)
          return { directory: input.directory }
        },
        async remove(input, { signal }) {
          const source = await ctx.storage.get(`tree:${input.directory}`)
          if (typeof source !== "string") throw new Worktree.OperationError({ message: "Worktree source not found" })
          await git(source, ["worktree", "remove", ...(input.force ? ["--force"] : []), input.directory], signal, !input.force)
          await ctx.storage.remove(`tree:${input.directory}`)
        },
        async list(sourceDirectory, { signal }) {
          signal.throwIfAborted()
          const rows = await ctx.storage.scan({ prefix: "tree:" })
          return rows.entries
            .filter((row) => row.value === sourceDirectory)
            .map((row) => ({ directory: row.key.slice(5), type: "worktree" }))
        },
      }),
    )
  },
})

async function git(directory, args, signal, forceRequired = false) {
  const child = Bun.spawn(["git", "-C", directory, ...args], { stdout: "pipe", stderr: "pipe", signal })
  const [code, stderr] = await Promise.all([child.exited, new Response(child.stderr).text()])
  if (code !== 0) throw new Worktree.OperationError({ message: stderr, forceRequired })
}
"#;
        let delegate = r#"
import { Plugin } from "@opencode/plugin"

export default Plugin.define({
  id: "test.worktree-delegate",
  async setup(ctx) {
    const projectID = ctx.options.projectID ?? ctx.location.project.id
    if (typeof projectID !== "string") throw new Error("Missing target project")
    await ctx.worktree.create({ projectID, name: "delegated" })
  },
})
"#;
        write_file(&repo, "worktree-plugin/index.ts", plugin);
        write_file(&repo, "worktree-delegate/index.ts", delegate);
        let config = json!({
            "worktree": {"directory": destination.display().to_string()},
            "plugins": [
                {"package": "./worktree-plugin", "options": {"strategy": "target-copy"}},
                {"package": "./worktree-delegate"},
            ],
        });
        write_file(&repo, "opencode.json", &config.to_string());

        let repo_str = repo.display().to_string();
        let dest_str = destination.display().to_string();
        let boot = json!({
            "projectID": "proj_test",
            "configDirectory": root.display().to_string(),
            "roots": [repo_str],
            "destination": dest_str,
            "location": {
                "directory": repo_str,
                "project": {"id": "proj_test", "directory": repo_str, "canonical": repo_str},
            },
        });
        let booted = plugin_worktree_boot(&repo_str, &boot).expect("worktree boot");
        assert_eq!(booted["selected"], json!("target-copy"), "selected strategy: {booted}");
        let delegated = destination.join("delegated");
        assert!(delegated.is_dir(), "delegate setup created directory: {booted}");
        assert!(
            booted["rows"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|row| row["directory"] == json!(delegated.display().to_string()) && row["strategy"] == json!("target-copy"))),
            "delegate setup row recorded: {booted}"
        );
        let refreshed = plugin_worktree_refresh(&repo_str, &boot, &[repo_str.clone()]).expect("worktree refresh");
        assert!(
            refreshed["entries"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|row| row["directory"] == json!(delegated.display().to_string()) && row["strategy"] == json!("target-copy"))),
            "strategy list discovers delegated worktree: {refreshed}"
        );

        let custom = destination.join("custom");
        let created = plugin_worktree_create(
            &repo_str,
            &boot,
            "target-copy",
            &json!({"directory": custom.display().to_string(), "sourceDirectory": repo_str, "branch": "HEAD"}),
        )
        .expect("worktree create");
        assert_eq!(created["kind"], json!("ok"), "create result: {created}");
        assert!(custom.is_dir(), "created target exists: {created}");
        let removed = plugin_worktree_remove(
            &repo_str,
            &boot,
            "target-copy",
            &json!({"directory": custom.display().to_string(), "force": false}),
        )
        .expect("worktree remove");
        assert_eq!(removed["kind"], json!("ok"), "remove result: {removed}");
        assert!(!custom.exists(), "removed target deleted");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn tool_names(location: &str) -> Vec<String> {
        plugin_tools(location).into_iter().map(|tool| tool.id).collect()
    }

    #[test]
    fn typescript_plugin_loads_rpc_tools_commands_hooks_and_artifact() {
        let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
        let root = temp_root("ts");
        let config = r#"{"plugins":[{"package":"./typed-plugin","options":{"greeting":"hello"}}]}"#;
        let package = r#"{"name":"typed-plugin","type":"module","exports":"./src/index.ts"}"#;
        let plugin = r#"
import { Plugin } from "@opencode/plugin";
import type { Context } from "@opencode/plugin/promise/plugin";
import { Effect, Schema } from "effect";

type GreetingOptions = { greeting?: string };
interface ToolEditorLike {
  add(tool: { name: string; description: string; input: unknown; execute: (input: any) => Promise<any> }): void;
}

const makeGreeting = (options: GreetingOptions, name: string): string => {
  return `${options.greeting ?? "hi"} ${name}` as string;
};

export default Plugin.define({
  id: "typed-plugin",
  async setup(ctx: Context): Promise<void> {
    await ctx.rpc.register(
      {
        id: "typed-rpc",
        methods: { greet: { input: { type: "string" }, output: { type: "string" } } },
        events: {},
      },
      {
        greet: async (input: string): Promise<string> => makeGreeting(ctx.options as GreetingOptions, input),
      },
    );
    await ctx.tool.transform((editor: ToolEditorLike): void => {
      editor.add({
        name: "typed_tool",
        description: "Typed tool",
        input: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
        execute: async (input: { value: string }): Promise<string> => `tool:${input.value}`,
      });
    });
    await ctx.command.transform((editor) => editor.add({
      name: "typed_command",
      description: "Typed command",
      execute: async (): Promise<void> => {},
    }));
    await ctx.session.hook("prompt", (event) => {
      event.prompt.text = event.prompt.text + " [typed]";
    });
    await ctx.experimental.artifact.transform((editor) => {
      editor.add({
        id: "typed-store",
        name: "Typed Store",
        capabilities: ["static"],
        audiences: ["public"],
        defaultAudience: "public",
        prompt: "Stores typed artifacts.",
        destination: async () => "typed:store",
        create: async (input) => ({ url: "https://typed.test/" + input.id }),
        update: async (id) => ({ url: "https://typed.test/" + id }),
        delete: async () => {},
      });
    });
    await ctx.tool.hook("execute.before", (event) => {
      if (event.tool === "typed_tool" && event.input && event.input.value === "hook") {
        event.input = { value: "hooked" };
      }
    });
    const _effectCheck = Schema.Struct({ value: Schema.String });
    void _effectCheck;
  },
});
"#;
        setup_config(
            &root,
            config,
            &[("typed-plugin/package.json", package), ("typed-plugin/src/index.ts", plugin)],
        );
        let location = root.display().to_string();

        let dispatch = crate::plugin_rpc::dispatch(&location, "typed-rpc", "greet", br#"{"input":"world"}"#);
        assert_eq!(
            dispatch,
            crate::plugin_rpc::PluginDispatch::Outcome(crate::plugin_rpc::PluginOutcome::Ok(Some(json!("hello world")))),
            "typed rpc registration"
        );
        let tools = plugin_tools(&location);
        assert_eq!(tool_names(&location), vec!["typed_tool".to_string()]);
        assert_eq!(tools[0].description, "Typed tool");
        assert_eq!(tools[0].parameters["required"], json!(["value"]));
        let ctx = json!({
            "sessionID": "ses_test",
            "agent": "build",
            "messageID": "msg_test",
            "id": "call_test",
            "codemode": false
        });
        let outcome = call_plugin_tool(&location, "typed_tool", &json!({"value": "x"}), &ctx);
        assert_eq!(
            outcome,
            PluginToolOutcome::Ok {
                text: "tool:x".to_string(),
                result: json!({"content": [{"type": "text", "text": "tool:x"}]}),
            }
        );
        // execute.before hook mutates input.
        let outcome = call_plugin_tool(&location, "typed_tool", &json!({"value": "hook"}), &ctx);
        assert_eq!(
            outcome,
            PluginToolOutcome::Ok {
                text: "tool:hooked".to_string(),
                result: json!({"content": [{"type": "text", "text": "tool:hooked"}]}),
            }
        );
        // Invalid tool input becomes a tool failure, not a panic.
        let outcome = call_plugin_tool(&location, "typed_tool", &json!({}), &ctx);
        assert!(
            matches!(outcome, PluginToolOutcome::Error { ref message, .. } if message.contains("Invalid arguments")),
            "{outcome:?}"
        );

        let commands = plugin_command_list(&location);
        assert_eq!(commands, vec![json!({"name":"typed_command","description":"Typed command"})]);
        let execution = plugin_command_execute(
            &location,
            "typed_command",
            &json!({"sessionID":"ses_test","prompt":{"text":""},"delivery":"steer"}),
        )
        .expect("execute command");
        assert_eq!(execution, json!({"kind":"ok","actions":[]}));

        let event = json!({"sessionID":"ses_test","messageID":"msg_test","prompt":{"text":"Original"},"delivery":"steer"});
        let mutated = trigger_hook(&location, "session", "prompt", &event).expect("prompt hook");
        assert_eq!(mutated["prompt"]["text"], json!("Original [typed]"));

        let (providers, default) = plugin_artifact_providers(&location);
        assert!(default.is_none());
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0]["id"], json!("typed-store"));
        assert_eq!(providers[0]["prompt"], json!("Stores typed artifacts."));
        let destination = plugin_artifact_call(&location, "typed-store", "destination", &json!({"id":"art_1","title":"Title"}))
            .expect("artifact destination");
        assert_eq!(destination["value"], json!("typed:store"));
        let created = plugin_artifact_call(
            &location,
            "typed-store",
            "create",
            &json!({"id":"art_1","title":"Title","entry":"index.html","visibility":"public","destination":"typed:store","manifest":{},"assets":{"index.html":{"bytesBase64":"PGgxPmhpPC9oMT4=","contentType":"text/html"}},"serverFiles":{}}),
        )
        .expect("artifact create");
        assert_eq!(created["result"]["url"], json!("https://typed.test/art_1"));
        let transformed =
            plugin_artifact_transform(&location, &json!([{"op": "remove", "id": "typed-store"}])).expect("artifact transform remove");
        assert_eq!(transformed["providers"], json!([]));
        let (after, _) = plugin_artifact_providers(&location);
        assert!(after.is_empty(), "removed provider stays removed across rebuilds: {after:?}");
        assert_eq!(
            plugin_artifact_call(&location, "typed-store", "destination", &json!({"id":"art_2","title":"T"})),
            Ok(json!({"__not_found": true}))
        );
        // Removing built-in local is ignored like upstream editor.remove("local").
        let _ = plugin_artifact_transform(&location, &json!([{"op": "remove", "id": "local"}])).expect("local remove is a no-op");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_npm_package_plugin_and_transitive_ts_imports() {
        init_log();
        let root = temp_root("npm");
        let config = r#"{"plugins":["local-plugin","https://example.com/remote.js","not-installed-plugin"]}"#;
        let plugin_pkg =
            r#"{"name":"local-plugin","type":"module","exports":{".":{"import":"./src/index.ts","default":"./src/index.js"}}}"#;
        let plugin_src = r#"
import { Plugin } from "@opencode/plugin";
import { decorate } from "local-helper/sub";
export default Plugin.define({
  id: "local-plugin",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "local_tool",
        description: "From a local npm package",
        input: { type: "object", properties: {} },
        execute: async () => decorate("ok"),
      });
    });
  },
});
"#;
        let helper_pkg = r#"{"name":"local-helper","type":"module","exports":{"./sub":"./sub.ts"}}"#;
        let helper_src = r#"export function decorate(value: string): string { return "wrapped:" + value; }"#;
        setup_config(
            &root,
            config,
            &[
                ("node_modules/local-plugin/package.json", plugin_pkg),
                ("node_modules/local-plugin/src/index.ts", plugin_src),
                ("node_modules/local-helper/package.json", helper_pkg),
                ("node_modules/local-helper/sub.ts", helper_src),
            ],
        );
        let location = root.display().to_string();
        assert_eq!(tool_names(&location), vec!["local_tool".to_string()]);
        let outcome = call_plugin_tool(
            &location,
            "local_tool",
            &json!({}),
            &json!({"sessionID":"ses","agent":"build","messageID":"msg","id":"call"}),
        );
        assert_eq!(
            outcome,
            PluginToolOutcome::Ok {
                text: "wrapped:ok".to_string(),
                result: json!({"content":[{"type":"text","text":"wrapped:ok"}]}),
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_transform_update_remove_namespace_and_error_shapes() {
        init_log();
        let root = temp_root("tools");
        let config = r#"{"plugins":["./tools-plugin"]}"#;
        let plugin = r#"
import { Plugin } from "@opencode/plugin";
import { Tool } from "@opencode/schema/tool";
export default Plugin.define({
  id: "tools-plugin",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({ name: "bad_name!", description: "normalized", input: {}, execute: async () => "normalized" });
      editor.add({ name: "object_tool", description: "object", input: {}, execute: async () => ({ value: 42 }) });
      editor.add({ name: "result_tool", description: "result", input: {}, output: { type: "object", properties: { value: { type: "number" } }, required: ["value"] }, execute: async () => ({ output: { value: 7 }, content: "seven", metadata: { source: "plugin" } }) });
      editor.add({ name: "thrower", description: "throws", input: {}, execute: async () => { throw new Error("plain failure"); } });
      editor.add({ name: "typed_thrower", description: "typed", input: {}, execute: async () => { throw new Tool.Error({ message: "typed failure", metadata: { code: 7 } }); } });
      editor.update("object_tool", (tool) => { tool.description = "updated object"; });
      editor.add({ name: "removed", description: "gone", input: {}, execute: async () => "x" });
      editor.remove("removed");
      editor.add({ name: "namespaced", description: "ns", input: {}, options: { namespace: "example.ns", permission: "custom_perm" }, execute: async () => "ns" });
      editor.namespace({ name: "example.ns", description: "Example namespace" });
    });
    const listed = await ctx.tool.list();
    if (!listed.some((tool) => tool.id === "object_tool" && tool.description === "updated object")) {
      throw new Error("tool list did not reflect update");
    }
  },
});
"#;
        setup_config(&root, config, &[("tools-plugin/index.js", plugin)]);
        let location = root.display().to_string();
        let tools = plugin_tools(&location);
        let ids: Vec<String> = tools.iter().map(|tool| tool.id.clone()).collect();
        assert!(ids.contains(&"bad_name_".to_string()), "{ids:?}");
        assert!(ids.contains(&"object_tool".to_string()), "{ids:?}");
        assert!(ids.contains(&"example_ns_namespaced".to_string()), "{ids:?}");
        assert!(!ids.contains(&"removed".to_string()), "{ids:?}");
        let object_tool = tools.iter().find(|tool| tool.id == "object_tool").unwrap();
        assert_eq!(object_tool.description, "updated object");
        let namespaced = tools.iter().find(|tool| tool.id == "example_ns_namespaced").unwrap();
        assert_eq!(namespaced.namespace.as_deref(), Some("example.ns"));
        assert_eq!(namespaced.permission_action(), "custom_perm");

        let ctx = json!({"sessionID":"ses","agent":"build","messageID":"msg","id":"call"});
        let ok = call_plugin_tool(&location, "object_tool", &json!({}), &ctx);
        assert_eq!(
            ok,
            PluginToolOutcome::Ok {
                text: "{\"value\":42}".to_string(),
                result: json!({"output":{"value":42},"content":[{"type":"text","text":"{\"value\":42}"}]}),
            }
        );
        let result = call_plugin_tool(&location, "result_tool", &json!({}), &ctx);
        assert!(
            matches!(result, PluginToolOutcome::Ok { ref text, ref result } if text == "seven" && result["output"] == json!({"value":7})),
            "{result:?}"
        );
        let plain = call_plugin_tool(&location, "thrower", &json!({}), &ctx);
        assert_eq!(
            plain,
            PluginToolOutcome::Error {
                message: "plain failure".to_string(),
                metadata: None
            }
        );
        let typed = call_plugin_tool(&location, "typed_thrower", &json!({}), &ctx);
        assert_eq!(
            typed,
            PluginToolOutcome::Error {
                message: "typed failure".to_string(),
                metadata: Some(json!({"code":7})),
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn effect_flavour_plugin_scoped_emulation_and_unsupported_combinator() {
        init_log();
        let root = temp_root("effect");
        let config = r#"{"plugins":["./effect-plugin","./broken-effect-plugin"]}"#;
        let plugin = r#"
import { Plugin } from "@opencode/plugin/effect";
import { Effect, Schema } from "effect";
export default Plugin.define({
  id: "effect-fixture",
  effect: (ctx) =>
    Effect.gen(function* () {
      yield* ctx.rpc.register(
        {
          id: "effect-rpc",
          methods: {
            add: {
              input: Schema.Struct({ a: Schema.Number, b: Schema.Number }),
              output: Schema.Number,
            },
          },
          events: {},
        },
        { add: ({ a, b }) => Effect.succeed(a + b) },
      );
      yield* ctx.tool.transform((editor) => {
        editor.add({
          name: "effect_tool",
          description: "Effect tool",
          input: Schema.Struct({ value: Schema.String }),
          output: Schema.String,
          execute: ({ value }) =>
            Effect.gen(function* () {
              const upper = yield* Effect.sync(() => value.toUpperCase());
              return { output: upper, content: upper };
            }),
        });
      });
      yield* ctx.tool.transform((editor) => {
        editor.add({
          name: "failing_tool",
          description: "Fails",
          input: Schema.Struct({}),
          execute: () => Effect.fail(new Error("expected failure")),
        });
      });
      yield* ctx.command.transform((editor) =>
        editor.add({ name: "effect_cmd", description: "Effect command", execute: () => Effect.void }),
      );
      yield* ctx.session.hook("prompt", (event) =>
        Effect.sync(() => {
          event.prompt.text += " [effect]";
        }),
      );
      yield* ctx.tool.hook("execute.after", (event) =>
        Effect.sync(() => {
          if (event.status === "completed" && event.result) {
            event.result.metadata = { hooked: true };
          }
        }),
      );
      yield* ctx.experimental.artifact.transform((editor) =>
        editor.add({
          id: "effect-store",
          name: "Effect Store",
          capabilities: ["static"],
          audiences: ["public"],
          defaultAudience: "public",
          prompt: "Effect provider",
          destination: () => Effect.succeed("effect:store"),
          create: (input) => Effect.succeed({ url: "https://effect.test/" + input.id }),
          update: (id) => Effect.succeed({ url: "https://effect.test/" + id }),
          delete: () => Effect.void,
        }),
      );
    }).pipe(Effect.asVoid, Effect.orDie),
});
"#;
        let broken = r#"
import { Plugin } from "@opencode/plugin/effect";
import { Effect } from "effect";
export default Plugin.define({
  id: "broken-effect",
  effect: (ctx) =>
    Effect.gen(function* () {
      yield* ctx.tool.transform((editor) => {
        editor.add({ name: "should_not_exist", description: "never", input: {}, execute: () => Effect.succeed("x") });
      });
      yield* Effect.retry(Effect.void);
    }),
});
"#;
        setup_config(
            &root,
            config,
            &[("effect-plugin/index.ts", plugin), ("broken-effect-plugin/index.ts", broken)],
        );
        let location = root.display().to_string();

        let dispatch = crate::plugin_rpc::dispatch(&location, "effect-rpc", "add", br#"{"input":{"a":2,"b":3}}"#);
        assert_eq!(
            dispatch,
            crate::plugin_rpc::PluginDispatch::Outcome(crate::plugin_rpc::PluginOutcome::Ok(Some(json!(5)))),
            "Effect RPC with Schema validation"
        );
        let invalid = crate::plugin_rpc::dispatch(&location, "effect-rpc", "add", br#"{"input":{"a":2,"b":"x"}}"#);
        assert!(
            matches!(
                invalid,
                crate::plugin_rpc::PluginDispatch::Outcome(crate::plugin_rpc::PluginOutcome::InvalidInput(_))
            ),
            "{invalid:?}"
        );

        let ids = tool_names(&location);
        assert!(ids.contains(&"effect_tool".to_string()), "{ids:?}");
        assert!(ids.contains(&"failing_tool".to_string()), "{ids:?}");
        assert!(!ids.contains(&"should_not_exist".to_string()), "failed plugin rolled back: {ids:?}");
        let ctx = json!({"sessionID":"ses","agent":"build","messageID":"msg","id":"call"});
        let outcome = call_plugin_tool(&location, "effect_tool", &json!({"value":"abc"}), &ctx);
        assert!(
            matches!(outcome, PluginToolOutcome::Ok { ref text, ref result } if text == "ABC" && result["metadata"]["hooked"] == json!(true)),
            "{outcome:?}"
        );
        let failed = call_plugin_tool(&location, "failing_tool", &json!({}), &ctx);
        assert!(
            matches!(failed, PluginToolOutcome::Error { ref message, .. } if message.contains("expected failure")),
            "{failed:?}"
        );
        let mutated = trigger_hook(&location, "session", "prompt", &json!({"prompt":{"text":"hi"}})).expect("effect hook");
        assert_eq!(mutated["prompt"]["text"], json!("hi [effect]"));
        let commands = plugin_command_list(&location);
        assert_eq!(commands, vec![json!({"name":"effect_cmd","description":"Effect command"})]);
        let (providers, _) = plugin_artifact_providers(&location);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0]["id"], json!("effect-store"));
        let destination = plugin_artifact_call(&location, "effect-store", "destination", &json!({"id":"a","title":"t"})).unwrap();
        assert_eq!(destination["value"], json!("effect:store"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn command_transform_and_prompt_actions() {
        init_log();
        let root = temp_root("commands");
        let config = r#"{"plugins":[{"package":"./cmd-plugin","options":{"description":"Configured greeting"}}]}"#;
        let plugin = r#"
import { Plugin } from "@opencode/plugin";
export default Plugin.define({
  id: "cmd-plugin",
  async setup(ctx) {
    await ctx.command.transform((editor) => {
      editor.add({
        name: "greet",
        description: ctx.options.description,
        execute: async (input) => {
          await ctx.session.prompt({ sessionID: input.sessionID, text: "hello " + input.prompt.text, delivery: input.delivery });
        },
      });
    });
    await ctx.command.transform((editor) => {
      editor.add({ name: "broken", description: "fails", execute: async () => { throw new Error("command failed"); } });
    });
  },
});
"#;
        setup_config(&root, config, &[("cmd-plugin/index.js", plugin)]);
        let location = root.display().to_string();
        assert_eq!(
            plugin_command_list(&location),
            vec![
                json!({"name":"greet","description":"Configured greeting"}),
                json!({"name":"broken","description":"fails"}),
            ]
        );
        let exec = plugin_command_execute(
            &location,
            "greet",
            &json!({"sessionID":"ses_1","prompt":{"text":"world"},"delivery":"steer"}),
        )
        .unwrap();
        assert_eq!(exec["kind"], json!("ok"));
        assert_eq!(exec["actions"][0]["type"], json!("session.prompt"));
        assert_eq!(exec["actions"][0]["input"]["text"], json!("hello world"));
        let broken = plugin_command_execute(&location, "broken", &json!({"sessionID":"ses_1"})).unwrap();
        assert_eq!(broken["kind"], json!("error"));
        assert!(broken["message"].as_str().unwrap().contains("command failed"));
        let missing = plugin_command_execute(&location, "missing", &json!({})).unwrap();
        assert_eq!(missing["kind"], json!("not_found"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

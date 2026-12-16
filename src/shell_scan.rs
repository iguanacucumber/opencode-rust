//! Faithful port of upstream `packages/core/src/shell/scan.ts`.
//! Only std is used; source indices are Unicode scalar indices and slices are
//! mapped back to byte offsets of the original UTF-8 string.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

pub const MAX_INPUT_LENGTH: usize = 64 * 1024;
const MAX_SUBSTITUTION_DEPTH: usize = 32;

pub const BASH_REDIRECTS: &[&str] = &["&>>", "&>", "<<<", "<<-", "<<", "<>", "<&", ">&", ">|", ">>", ">", "<"];
const BASH_LIST_OPERATORS: &[&str] = &["&&", "||", "|&"];
const ZSH_LIST_OPERATORS: &[&str] = &["&&", "||", "|&", "&!", "&|"];
const BASH_CASE_OPERATORS: &[&str] = &[";;&", ";;", ";&", ";|", "&&", "||", "|&"];
const ZSH_CASE_OPERATORS: &[&str] = &[";;&", ";;", ";&", ";|", "&&", "||", "|&", "&!", "&|"];
const BASH_BINDING_BUILTINS: &[&str] = &[
    "declare", "typeset", "local", "export", "readonly", "private", "unset", "read", "getln", "vared",
    "getopts", "mapfile", "readarray", "compgen", "zparseopts", "zregexparse", "zformat", "zstyle", "zstat",
    "stat",
];
const BASH_ARITHMETIC_COMPARISONS: &[&str] = &["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];
const BASH_ASSIGNMENT_DECLARATIONS: &[&str] = &["declare", "typeset", "export", "readonly", "local"];
const BASH_DECLARATIONS: &[&str] = &["declare", "typeset", "export", "readonly", "local", "unset", "unsetenv"];
const BASH_PRECOMMANDS: &[&str] = &["builtin", "command", "time", "coproc", "!"];
const ZSH_PRECOMMANDS: &[&str] = &["noglob", "nocorrect", "exec", "-"];
const ZSH_ARITHMETIC_BUILTINS: &[&str] = &[
    "integer", "float", "exit", "return", "shift", "break", "continue", "bye", "logout",
];
const BASH_NON_FUNCTION_KEYWORDS: &[&str] = &[
    "if", "for", "select", "case", "then", "elif", "else", "fi", "do", "done", "in", "esac",
];
const BASH_ANSI_ESCAPES: &[(char, char)] = &[
    ('a', '\u{07}'), ('b', '\u{08}'), ('e', '\u{1b}'), ('E', '\u{1b}'), ('f', '\u{0c}'), ('n', '\n'),
    ('r', '\r'), ('t', '\t'), ('v', '\u{0b}'), ('\\', '\\'), ('\'', '\''), ('"', '"'), ('?', '?'),
];

fn ansi_escape(c: char) -> Option<char> {
    BASH_ANSI_ESCAPES.iter().find(|(k, _)| *k == c).map(|(_, v)| *v)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Posix,
    Bash,
    Zsh,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScannedCommand {
    pub resource: String,
    pub words: Vec<String>,
    pub raw_words: Vec<String>,
    pub word_ends: Option<Vec<usize>>,
    pub statement_head: bool,
    pub declaration: bool,
    pub redirect_word_count: Option<usize>,
    pub redirect_prefix_end: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanResult {
    Scanned(Vec<ScannedCommand>),
    Opaque(String),
}

fn opaque(reason: &str) -> ScanResult {
    ScanResult::Opaque(reason.to_string())
}

struct Source {
    text: String,
    chars: Vec<char>,
    offsets: Vec<usize>,
}

impl Source {
    fn new(input: &str) -> Self {
        let chars: Vec<char> = input.chars().collect();
        let mut offsets = Vec::with_capacity(chars.len() + 1);
        let mut byte = 0usize;
        for c in &chars {
            offsets.push(byte);
            byte += c.len_utf8();
        }
        offsets.push(byte);
        Self { text: input.to_string(), chars, offsets }
    }
    fn len(&self) -> usize {
        self.chars.len()
    }
    fn at(&self, i: usize) -> Option<char> {
        self.chars.get(i).copied()
    }
    fn ch(&self, i: usize) -> char {
        self.chars.get(i).copied().unwrap_or('\0')
    }
    fn slice(&self, start: usize, end: usize) -> &str {
        let s = start.min(self.chars.len());
        let e = end.min(self.chars.len()).max(s);
        &self.text[self.offsets[s]..self.offsets[e]]
    }
    fn slice_from(&self, start: usize) -> &str {
        let s = start.min(self.chars.len());
        &self.text[self.offsets[s]..]
    }
    fn starts_with(&self, i: usize, pat: &str) -> bool {
        if i > self.chars.len() {
            return false;
        }
        let mut idx = i;
        for pc in pat.chars() {
            if self.at(idx) != Some(pc) {
                return false;
            }
            idx += 1;
        }
        true
    }
    fn find_char(&self, c: char, from: usize) -> Option<usize> {
        let mut i = from;
        while i < self.chars.len() {
            if self.chars[i] == c {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    fn find_sub(&self, needle: &str, from: usize) -> Option<usize> {
        let nc: Vec<char> = needle.chars().collect();
        if nc.is_empty() {
            return Some(from.min(self.chars.len()));
        }
        let mut i = from;
        while i + nc.len() <= self.chars.len() {
            if self.chars[i..i + nc.len()] == nc[..] {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    /// JS `input.slice(start).includes(needle)`
    fn slice_from_contains(&self, start: usize, needle: &str) -> bool {
        self.find_sub(needle, start).is_some()
    }
}

#[inline]
fn skip_line_continuations(src: &Source, mut i: usize) -> usize {
    while src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
        i += 2;
    }
    i
}

fn hex_val(c: char) -> Option<u32> {
    c.to_digit(16)
}

// jq-style unicode letters: Rust's is_alphabetic covers L and Nl closely enough.
fn is_unicode_letter(c: char) -> bool {
    c.is_alphabetic()
}
fn is_unicode_wordish(c: char) -> bool {
    is_unicode_letter(c) || c.is_numeric() || c == '_'
}

// ---------------------------------------------------------------------------
// Bash / POSIX / Zsh
// ---------------------------------------------------------------------------

struct BashContext {
    remaining: i64,
    dialect: Dialect,
    bound_dollar: bool,
    bound_open: bool,
    bound_bracket: bool,
    sink_bracket: bool,
    variable_sink: bool,
    eval_sink: bool,
}

#[derive(Clone)]
struct BashHeredoc {
    delimiter: String,
    dash_delimiter: Option<String>,
    quoted: bool,
    tabs: bool,
    binding: bool,
    owned: bool,
    command: Option<CmdRef>,
    start: Option<usize>,
}

type CmdRef = Rc<RefCell<ScannedCommand>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StructureKind {
    If,
    While,
    Until,
    For,
    Case,
    Repeat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StructurePhase {
    Header,
    Condition,
    Pattern,
    Body,
    Do,
}

struct Structure {
    kind: StructureKind,
    phase: StructurePhase,
    count: usize,
    saw_else: bool,
    saw_in: bool,
    pattern_started: bool,
    parenthesized: bool,
}

#[derive(Clone)]
struct BashText {
    word: String,
    literal: String,
    output: String,
}

impl BashText {
    fn new() -> Self {
        Self { word: String::new(), literal: String::new(), output: String::new() }
    }
}
type TextRef = Rc<RefCell<BashText>>;

fn new_text() -> TextRef {
    Rc::new(RefCell::new(BashText::new()))
}

fn bash_append(text: &TextRef, value: &str) {
    let mut t = text.borrow_mut();
    t.word.push_str(value);
    t.literal.push_str(value);
}

struct BashState<'a> {
    src: &'a Source,
    ctx: &'a mut BashContext,
    commands: Vec<CmdRef>,
    nested_commands: Vec<CmdRef>,
    words: Vec<String>,
    raw_words: Vec<String>,
    heredocs: Rc<RefCell<Vec<BashHeredoc>>>,
    structures: Vec<Structure>,
    word: String,
    literal: String,
    output: String,
    word_started: bool,
    word_start: usize,
    word_end: usize,
    command_start: Option<usize>,
    redirect_word_count: Option<usize>,
    redirect_prefix_end: Option<usize>,
    ampersand_redirect_words: Option<usize>,
    command_word_index: isize,
    assignment_word: bool,
    assignment_head_unsafe: bool,
    invalid: Option<String>,
    redirect_target: bool,
    dup_redirect: bool,
    here_string: bool,
    has_redirect: bool,
    has_file_redirect: bool,
    compound_end: bool,
    dangling: bool,
    outer: Option<TextRef>,
}

struct BashOk {
    commands: Vec<CmdRef>,
    end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    Paren,
    Brace,
    Nofork,
}

pub fn scan(input: &str, dialect: Dialect) -> ScanResult {
    if input.chars().count() > MAX_INPUT_LENGTH {
        return opaque("invalid-structure");
    }
    let src = Source::new(input);
    let mut ctx = BashContext {
        remaining: (MAX_INPUT_LENGTH * MAX_SUBSTITUTION_DEPTH) as i64,
        dialect,
        bound_dollar: false,
        bound_open: false,
        bound_bracket: false,
        sink_bracket: false,
        variable_sink: false,
        eval_sink: false,
    };
    let result = match scan_bash(&src, 0, 0, &mut ctx, None, None, None) {
        Ok(r) => r,
        Err(reason) => return opaque(&reason),
    };
    if ctx.bound_dollar
        && ctx.bound_open
        && (ctx.eval_sink || ((ctx.bound_bracket || ctx.sink_bracket) && ctx.variable_sink))
    {
        return opaque("dynamic-execution");
    }
    ScanResult::Scanned(result.commands.iter().map(|c| c.borrow().clone()).collect())
}

fn bash_statement(state: &mut BashState) {
    if let Some(s) = state.structures.last_mut() {
        s.count += 1;
    }
}

fn bash_in_header(state: &BashState) -> bool {
    matches!(
        state.structures.last().map(|s| s.phase),
        Some(StructurePhase::Header | StructurePhase::Pattern | StructurePhase::Do)
    )
}

fn at_command_start(state: &BashState) -> bool {
    state.words.is_empty() && !state.has_redirect && !state.compound_end && !bash_in_header(state)
}

fn pending(state: &BashState) -> bool {
    state.word_started || !state.words.is_empty() || state.has_redirect || state.compound_end
}

fn end_bash_list(state: &mut BashState) -> bool {
    if pending(state) {
        finish_bash_command(state, false, true);
    }
    !state.dangling
}

fn close_bash_list(state: &mut BashState, end: usize) -> Result<BashOk, String> {
    if !end_bash_list(state) {
        return Err("invalid-structure".to_string());
    }
    if let Some(inv) = &state.invalid {
        return Err(inv.clone());
    }
    if !state.structures.is_empty() {
        return Err("compound-command".to_string());
    }
    Ok(BashOk { commands: std::mem::take(&mut state.commands), end })
}

// Anchored: /^(?:-[A-Za-z]*v)?(?:(?:dis_)?(?:functions|[gs]?aliases)|options|commands)(?:\+?=|\[|$)/
fn variable_builder_name(word: &str) -> bool {
    let names = [
        "functions", "dis_functions", "aliases", "dis_aliases", "galiases", "dis_galiases",
        "saliases", "dis_saliases", "options", "commands",
    ];
    let matches_at = |rest: &str| -> bool {
        for name in names {
            if let Some(after) = rest.strip_prefix(name) {
                if after.is_empty() || after == "=" || after == "+=" || after.starts_with('[') {
                    return true;
                }
            }
        }
        false
    };
    if matches_at(word) {
        return true;
    }
    let cs: Vec<char> = word.chars().collect();
    if cs.first() != Some(&'-') {
        return false;
    }
    let mut j = 1;
    while j < cs.len() && cs[j].is_ascii_alphabetic() {
        j += 1;
        if cs[j - 1] == 'v' {
            let rest: String = cs[j..].iter().collect();
            if matches_at(&rest) {
                return true;
            }
        }
    }
    false
}

fn starts_minus_flag(word: &str, allowed: impl Fn(char) -> bool, tail: impl Fn(&[char]) -> bool) -> bool {
    let cs: Vec<char> = word.chars().collect();
    if cs.first() != Some(&'-') {
        return false;
    }
    let mut i = 1;
    while i < cs.len() && allowed(cs[i]) {
        i += 1;
    }
    tail(&cs[i..])
}

fn finish_bash_word(state: &mut BashState) {
    if !state.word_started {
        return;
    }
    if state.word.contains("PS4") {
        state.ctx.eval_sink = true;
    }
    let evaluation = bash_word_evaluation(state);
    if state.ctx.dialect != Dialect::Bash {
        let name_like = state.word.contains("NULLCMD")
            || ((state.assignment_word || evaluation == Some(BashEvaluation::Binding))
                && variable_builder_name(&state.word));
        if name_like {
            state.invalid.get_or_insert_with(|| "dynamic-execution".to_string());
        }
    }
    if let Some(ev) = evaluation {
        let text = BashText {
            word: state.word.clone(),
            literal: state.literal.clone(),
            output: state.output.clone(),
        };
        if bash_evaluates_expansion(&text, ev, state.ctx) {
            state.invalid.get_or_insert_with(|| "dynamic-execution".to_string());
        }
    }
    if state.word != state.literal && state.command_word_index >= 0 {
        let builtin_idx = bash_builtin_index(state);
        let builtin = if builtin_idx >= 0 {
            state.words.get(builtin_idx as usize).cloned()
        } else {
            None
        };
        if matches!(builtin.as_deref(), Some("declare" | "typeset" | "local")) {
            state.ctx.eval_sink = true;
        }
    }
    if let Some(outer) = &state.outer {
        outer.borrow_mut().output.push_str(&format!(" {} {}", state.literal, state.output));
    }
    let repeat_header = state
        .structures
        .last()
        .map(|s| s.kind == StructureKind::Repeat && s.phase == StructurePhase::Header)
        .unwrap_or(false);
    if !state.redirect_target && repeat_header {
        if let Some(s) = state.structures.last_mut() {
            s.phase = StructurePhase::Do;
        }
    }
    if !state.redirect_target && !repeat_header {
        if !state.assignment_word && state.command_word_index < 0 {
            state.command_word_index = state.words.len() as isize;
        }
        if state.command_start.is_none() {
            state.command_start = Some(state.word_start);
        }
        state.words.push(state.word.clone());
        state.raw_words.push(state.src.slice(state.word_start, state.word_end).to_string());
    }
    if state.redirect_target {
        let raw = state.src.slice(state.word_start, state.word_end);
        let dup_target = raw == "-"
            || {
                let mut chars = raw.chars();
                let mut ok = true;
                let mut had_digit = false;
                for c in chars.by_ref() {
                    if c.is_ascii_digit() {
                        had_digit = true;
                    } else if c == '-' {
                        break;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    // after digits optional single '-' and then nothing
                    let consumed = raw.chars().take_while(|c| c.is_ascii_digit()).count();
                    if had_digit {
                        let rest = &raw[consumed..];
                        rest == "" || rest == "-"
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
        if !state.dup_redirect || !dup_target {
            state.has_file_redirect = true;
        }
        state.redirect_prefix_end.get_or_insert(state.word_end);
    }
    state.redirect_target = false;
    state.dup_redirect = false;
    state.here_string = false;
    state.word.clear();
    state.literal.clear();
    state.output.clear();
    state.word_started = false;
    state.assignment_word = false;
    state.assignment_head_unsafe = false;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BashEvaluation {
    Arithmetic,
    Binding,
    Deferred,
}

fn bash_word_starts_unsafe_assignment(word: &str) -> bool {
    // /\+?=(?:\(|[$`])/
    let cs: Vec<char> = word.chars().collect();
    for i in 0..cs.len() {
        if cs[i] == '=' {
            if let Some(&n) = cs.get(i + 1) {
                if n == '(' || n == '$' || n == '`' {
                    return true;
                }
            }
        }
    }
    false
}

fn bash_word_evaluation(state: &BashState) -> Option<BashEvaluation> {
    if state.redirect_target {
        return if state.here_string { Some(BashEvaluation::Deferred) } else { None };
    }
    if let Some(st) = state.structures.last() {
        if st.kind == StructureKind::Repeat && st.phase == StructurePhase::Header {
            return Some(BashEvaluation::Arithmetic);
        }
        if st.kind == StructureKind::For && st.phase == StructurePhase::Header && st.saw_in {
            return Some(BashEvaluation::Deferred);
        }
    }
    if state.command_word_index < 0 {
        return if state.assignment_word { Some(BashEvaluation::Deferred) } else { None };
    }
    let name = bash_builtin_index(state);
    if name < 0 {
        return None;
    }
    let name = name as usize;
    let command = state.words.get(name)?.as_str();
    if command == "let"
        || (state.ctx.dialect != Dialect::Bash && ZSH_ARITHMETIC_BUILTINS.contains(&command))
    {
        return Some(BashEvaluation::Arithmetic);
    }
    if command == "set" {
        let has_a = state.words.iter().skip(name + 1).any(|w| {
            w.starts_with('-') || w.starts_with('+')
        } && {
            let cs: Vec<char> = w.chars().collect();
            let mut i = 1;
            let mut found = false;
            while i < cs.len() && cs[i].is_ascii_alphanumeric() {
                if cs[i] == 'A' {
                    found = true;
                }
                i += 1;
            }
            found
        });
        return Some(if has_a { BashEvaluation::Binding } else { BashEvaluation::Deferred });
    }
    if BASH_BINDING_BUILTINS.contains(&command) {
        let options = &state.words[name + 1..];
        if options.iter().any(|w| {
            w.starts_with('-') && {
                let mut chars = w.chars().skip(1);
                let mut any = false;
                while let Some(c) = chars.next() {
                    if matches!(c, 'E' | 'F' | 'i' | 'n') {
                        any = true;
                    }
                }
                any
            }
        }) {
            return Some(BashEvaluation::Arithmetic);
        }
        if state.assignment_word
            && BASH_ASSIGNMENT_DECLARATIONS.contains(&command)
            && options.iter().all(|w| !w.starts_with('-'))
            && (command == "export"
                || command == "readonly"
                || state.ctx.dialect == Dialect::Zsh
                || !bash_word_starts_unsafe_assignment(&state.word))
        {
            return Some(BashEvaluation::Deferred);
        }
        return Some(BashEvaluation::Binding);
    }
    if command == "printf" || command == "print" {
        let mut options: Vec<String> = state.words.iter().skip(name + 1).cloned().collect();
        options.push(state.word.clone());
        let test = |w: &str| -> bool {
            if command == "print" {
                let cs: Vec<char> = w.chars().collect();
                if cs.first() != Some(&'-') {
                    return false;
                }
                let mut i = 1;
                while i < cs.len() && cs[i].is_ascii_alphabetic() {
                    if cs[i] == 'v' {
                        return true;
                    }
                    i += 1;
                }
                false
            } else {
                w.starts_with("-v")
            }
        };
        return if options.iter().any(|w| test(w)) { Some(BashEvaluation::Binding) } else { None };
    }
    if command == "wait" {
        let word_flag = starts_minus_flag(&state.word, |c| c == 'n' || c == 'f', |rest| {
            rest.first() == Some(&'p')
        });
        let last = state.words.last().cloned().unwrap_or_default();
        let last_flag = starts_minus_flag(&last, |c| c == 'n' || c == 'f', |rest| {
            rest.len() == 1 && rest[0] == 'p'
        });
        return if word_flag || last_flag { Some(BashEvaluation::Binding) } else { None };
    }
    if command == "test" || command == "[" {
        if state.words.last().map(String::as_str) == Some("-v") {
            return Some(BashEvaluation::Binding);
        }
        if state.ctx.dialect != Dialect::Bash && state.words.last().map(String::as_str) == Some("-t") {
            return Some(BashEvaluation::Arithmetic);
        }
    }
    None
}

fn bash_builtin_index(state: &BashState) -> isize {
    let mut name = state.command_word_index;
    if name < 0 {
        return name;
    }
    loop {
        let word = state.words.get(name as usize).map(String::as_str).unwrap_or("");
        let is_pre = BASH_PRECOMMANDS.contains(&word)
            || (state.ctx.dialect != Dialect::Bash && ZSH_PRECOMMANDS.contains(&word));
        if !is_pre {
            break;
        }
        let precommand = word.to_string();
        name += 1;
        while precommand != "-" {
            let Some(next_word) = state.words.get(name as usize) else {
                break;
            };
            if !next_word.starts_with('-') {
                break;
            }
            if precommand == "exec" && exec_la_flag(next_word) {
                name += 1;
            }
            name += 1;
        }
    }
    name
}

fn exec_la_flag(word: &str) -> bool {
    let cs: Vec<char> = word.chars().collect();
    if cs.first() != Some(&'-') {
        return false;
    }
    let mut i = 1;
    while i < cs.len() && (cs[i] == 'c' || cs[i] == 'l') {
        i += 1;
    }
    cs.get(i) == Some(&'a') && i + 1 == cs.len()
}

fn has_escape_re(s: &str) -> bool {
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '\\' {
            i += 1;
            continue;
        }
        if let Some(&n) = cs.get(i + 1) {
            if n == 'x' {
                let mut j = i + 2;
                let mut count = 0;
                while j < cs.len() && count < 2 && hex_val(cs[j]).is_some() {
                    j += 1;
                    count += 1;
                }
                if count >= 1 {
                    return true;
                }
            } else if ('0'..='7').contains(&n) {
                let mut j = i + 1;
                let mut count = 0;
                while j < cs.len() && count < 3 && ('0'..='7').contains(&cs[j]) {
                    j += 1;
                    count += 1;
                }
                if count >= 1 {
                    return true;
                }
            } else if n == 'u' {
                let mut j = i + 2;
                let mut count = 0;
                while j < cs.len() && count < 4 && hex_val(cs[j]).is_some() {
                    j += 1;
                    count += 1;
                }
                if count >= 1 {
                    return true;
                }
            } else if n == 'U' {
                let mut j = i + 2;
                let mut count = 0;
                while j < cs.len() && count < 8 && hex_val(cs[j]).is_some() {
                    j += 1;
                    count += 1;
                }
                if count >= 1 {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn has_expansion_re(s: &str) -> bool {
    let cs: Vec<char> = s.chars().collect();
    for (i, &c) in cs.iter().enumerate() {
        if c == '`' {
            return true;
        }
        if c == '$' {
            let mut j = i + 1;
            loop {
                if j < cs.len() && cs[j] == '\\' {
                    if j + 1 < cs.len() {
                        j += 2;
                        continue;
                    }
                    break;
                }
                break;
            }
            if j < cs.len() && (cs[j] == '(' || cs[j] == '{') {
                return true;
            }
        }
    }
    false
}

fn arithmetic_variable_sink(word: &str) -> bool {
    let cs: Vec<char> = word.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c.is_ascii_alphabetic() || c == '_' {
            return true;
        }
        if c == '$' {
            let next = cs.get(i + 1).copied();
            let negative = match next {
                Some('?' | '#' | '!' | '-') => true,
                Some('$') => cs.get(i + 2).copied() != Some('['),
                _ => false,
            };
            if !negative {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn bash_evaluates_expansion(text: &BashText, evaluation: BashEvaluation, ctx: &mut BashContext) -> bool {
    let combined = format!("{} {}", text.literal, text.output);
    let has_expansion = has_expansion_re(&combined);
    let has_escape = has_escape_re(&combined);
    if has_expansion || has_escape || text.literal.contains('$') || text.literal.contains('`') {
        ctx.bound_dollar = true;
    }
    if has_expansion || has_escape || text.literal.contains('(') || text.literal.contains('{') || text.literal.contains('`') {
        ctx.bound_open = true;
    }
    if has_expansion || has_escape || !text.output.trim().is_empty() || combined.contains('[') {
        ctx.bound_bracket = true;
    }
    if evaluation == BashEvaluation::Deferred {
        return false;
    }
    if text.word.contains('[') || combined.contains('[') {
        ctx.sink_bracket = true;
    }
    let variable = if evaluation == BashEvaluation::Arithmetic {
        arithmetic_variable_sink(&text.word)
    } else {
        text.word.contains('$') || combined.contains('[')
    };
    if variable {
        ctx.variable_sink = true;
    }
    if evaluation == BashEvaluation::Arithmetic {
        return has_expansion;
    }
    combined.contains('[') && has_expansion
}

fn finish_bash_command(state: &mut BashState, boundary: bool, newline: bool) {
    finish_bash_word(state);
    if state.redirect_target {
        state.invalid.get_or_insert_with(|| "invalid-redirect".to_string());
    }
    state.redirect_target = false;
    if state.compound_end && !state.words.is_empty() {
        state.invalid.get_or_insert_with(|| "invalid-structure".to_string());
    }
    let name = state.command_word_index;
    let in_header = bash_in_header(state);
    if name >= 0 {
        let missing = state.words.get(name as usize).map(|w| w.is_empty()).unwrap_or(true);
        if missing {
            state.invalid.get_or_insert_with(|| "invalid-structure".to_string());
        }
    }
    let mut owner: Option<CmdRef> = None;
    if name >= 0 && !in_header {
        let cmd_start = state.command_start.unwrap_or(0);
        let resource = trim_spaces_newlines(state.src.slice(cmd_start, state.word_end));
        let name_idx = name as usize;
        let words: Vec<String> = state.words[name_idx..].to_vec();
        let raw_words: Vec<String> = state.raw_words[name_idx.min(state.raw_words.len())..].to_vec();
        let declaration = name == 0
            && !state.has_redirect
            && !raw_words.is_empty()
            && BASH_DECLARATIONS.contains(&raw_words[0].as_str())
            && resource.starts_with(&raw_words[0]);
        let mut command = ScannedCommand {
            resource,
            words,
            raw_words,
            ..Default::default()
        };
        if declaration {
            command.declaration = true;
        }
        if let Some(count) = state.redirect_word_count {
            if count < state.words.len() {
                command.redirect_word_count = Some(count - name_idx);
            }
        }
        let cmd = Rc::new(RefCell::new(command));
        state.commands.push(cmd.clone());
        let builtin_idx = bash_builtin_index(state);
        if builtin_idx >= 0 {
            let bi = builtin_idx as usize;
            let builtin_name = state.words.get(bi).cloned().unwrap_or_default();
            let builtin_args: Vec<String> = state.words.iter().skip(bi + 1).cloned().collect();
            if builtin_name == "eval" {
                state.ctx.eval_sink = true;
            }
            if builtin_name == "set"
                && builtin_args.iter().any(|word| {
                    let has_k = flag_contains(word, |c| c.is_ascii_alphanumeric(), 'k');
                    has_k || word == "keyword"
                })
            {
                state.invalid.get_or_insert_with(|| "dynamic-execution".to_string());
            }
            if builtin_name == "alias" && builtin_args.iter().any(|word| word.contains('=')) {
                state.invalid.get_or_insert_with(|| "dynamic-execution".to_string());
            }
            if state.ctx.dialect != Dialect::Bash
                && (builtin_name == "emulate"
                    || ((builtin_name == "setopt"
                        || builtin_name == "unsetopt"
                        || (builtin_name == "set"
                            && builtin_args.iter().any(|word| flag_contains(word, |c| c.is_ascii_alphanumeric(), 'o'))))
                        && builtin_args.iter().any(|word| {
                            flag_contains(word, |c| c.is_ascii_alphanumeric(), 'm')
                                || {
                                    let normalized = normalize_option_word(word);
                                    match normalized.strip_prefix("no") {
                                        Some(rest) => matches_glob_option(rest),
                                        None => matches_glob_option(&normalized),
                                    }
                                }
                        })))
            {
                state.invalid.get_or_insert_with(|| "dynamic-execution".to_string());
            }
            if state.ctx.dialect != Dialect::Zsh
                && builtin_name == "compgen"
                && builtin_args.iter().any(|word| {
                    word.starts_with('-') && (word.contains('C') || word.contains('F'))
                })
            {
                state.invalid.get_or_insert_with(|| "dynamic-execution".to_string());
            }
            if BASH_BINDING_BUILTINS.contains(&builtin_name.as_str()) {
                for h in state.heredocs.borrow_mut().iter_mut() {
                    h.binding = true;
                }
            }
        }
        owner = Some(cmd);
    } else if name < 0
        && !in_header
        && state.command_start.is_some()
        && (state.has_file_redirect || (state.has_redirect && !state.compound_end))
    {
        let cmd_start = state.command_start.unwrap_or(0);
        let raw_span = state.src.slice(cmd_start, state.word_end);
        let leading = raw_span.chars().take_while(|c| matches!(c, ' ' | '\t' | '\n')).count();
        let resource: String = raw_span.chars().skip(leading).collect::<String>();
        let resource = trim_spaces_newlines_end(&resource);
        if !resource.is_empty() {
            let rlen = resource.chars().count();
            let prefix_end = if let Some(v) = state.redirect_prefix_end {
                let calc = (v as isize - cmd_start as isize - leading as isize).max(1) as usize;
                calc.min(rlen)
            } else {
                rlen
            };
            let prefix_token: String = resource.chars().take(prefix_end).collect();
            let mut command = ScannedCommand {
                resource,
                words: vec![prefix_token.clone()],
                raw_words: vec![prefix_token],
                redirect_prefix_end: Some(prefix_end),
                ..Default::default()
            };
            command.redirect_prefix_end = Some(prefix_end);
            let cmd = Rc::new(RefCell::new(command));
            state.commands.push(cmd.clone());
            owner = Some(cmd);
        }
    }
    {
        let mut heredocs = state.heredocs.borrow_mut();
        for h in heredocs.iter_mut() {
            if owner.is_some() && newline && !h.owned {
                h.command = owner.clone();
                h.start = state.command_start;
            }
            h.owned = true;
        }
    }
    if boundary && state.words.is_empty() && !state.has_redirect && !state.compound_end && !in_header {
        state.invalid.get_or_insert_with(|| "invalid-structure".to_string());
    }
    if let Some(limit) = state.ampersand_redirect_words {
        if state.words.len() > limit {
            state.invalid.get_or_insert_with(|| "invalid-redirect".to_string());
        }
    }
    let nested = std::mem::take(&mut state.nested_commands);
    state.commands.extend(nested);
    if !in_header && (!state.words.is_empty() || state.has_redirect) {
        bash_statement(state);
    }
    state.words.clear();
    state.raw_words.clear();
    state.command_word_index = -1;
    state.command_start = None;
    state.dup_redirect = false;
    state.has_redirect = false;
    state.has_file_redirect = false;
    state.redirect_word_count = None;
    state.redirect_prefix_end = None;
    state.ampersand_redirect_words = None;
    state.compound_end = false;
    state.dangling = false;
}

// helper to port /^-[A-Za-z0-9]*<flag>/ (unanchored end) and /^[-+][A-Za-z0-9]*?o/i
fn flag_contains(word: &str, allowed: impl Fn(char) -> bool, flag: char) -> bool {
    let cs: Vec<char> = word.chars().collect();
    if cs.first() != Some(&'-') {
        return false;
    }
    for &c in cs.iter().skip(1) {
        if !allowed(c) {
            break;
        }
        if c == flag {
            return true;
        }
    }
    false
}

fn normalize_option_word(word: &str) -> String {
    let cs: Vec<char> = word.chars().collect();
    let mut i = 0;
    if matches!(cs.first(), Some('-' | '+')) {
        i = 1;
        // lazy [A-Za-z0-9]*? followed by o: in regex this finds the first 'o' in the run.
        while i < cs.len() && cs[i].is_ascii_alphanumeric() && cs[i] != 'o' && cs[i] != 'O' {
            i += 1;
        }
        if i < cs.len() && (cs[i] == 'o' || cs[i] == 'O') {
            i += 1;
        } else {
            return word.to_string();
        }
    }
    let rest: String = cs[i..].iter().collect::<String>().to_ascii_lowercase();
    rest.chars().filter(|c| *c != '-' && *c != '_').collect()
}

fn matches_glob_option(value: &str) -> bool {
    matches!(
        value,
        "globsubst" | "kshglob" | "promptsubst" | "promptvars" | "aliases"
    )
}

fn trim_spaces_newlines(s: &str) -> String {
    s.trim_matches(|c| matches!(c, ' ' | '\t' | '\n')).to_string()
}
fn trim_spaces_newlines_end(s: &str) -> String {
    s.trim_end_matches(|c| matches!(c, ' ' | '\t' | '\n')).to_string()
}

fn bash_operator(src: &Source, index: usize, operators: &[&'static str]) -> Result<Option<&'static str>, String> {
    let mut text = String::new();
    let mut cursor = index;
    let mut iterations = 0;
    while text.chars().count() < 3 && cursor < src.len() && iterations < 8 {
        iterations += 1;
        if src.at(cursor) == Some('\\') && src.at(cursor + 1) == Some('\n') {
            cursor += 2;
            continue;
        }
        text.push(src.ch(cursor));
        cursor += 1;
    }
    let operator = operators.iter().find(|candidate| text.starts_with(**candidate)).copied();
    if let Some(op) = operator {
        if !src.starts_with(index, op) {
            return Err("invalid-structure".to_string());
        }
    }
    Ok(operator)
}

fn brace_close_ahead(src: &Source, index: usize) -> bool {
    let i = skip_line_continuations(src, index);
    src.at(i).is_none() || matches!(src.at(i), Some(' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'))
}

fn space_continuation_ahead(src: &Source, index: usize) -> bool {
    let i = skip_line_continuations(src, index);
    matches!(src.at(i), Some(' ' | '\t' | '\n'))
}

fn negation_ahead(src: &Source, index: usize) -> bool {
    let i = skip_line_continuations(src, index);
    matches!(src.at(i), Some(' ' | '\t' | '\n' | '('))
}

fn token_re(src: &Source, index: usize) -> Option<usize> {
    let first = src.at(index)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut i = index + 1;
    while let Some(c) = src.at(i) {
        if c.is_ascii_alphanumeric() || c == '_' {
            i += 1;
        } else {
            break;
        }
    }
    let after = skip_line_continuations(src, i);
    match src.at(after) {
        None => Some(i),
        Some(' ' | '\t' | '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>') => Some(i),
        _ => None,
    }
}

fn function_body_ahead(src: &Source, index: usize) -> bool {
    match src.at(index) {
        Some('{' | '(') => return true,
        _ => {}
    }
    if src.starts_with(index, "[[") {
        let after = skip_line_continuations(src, index + 2);
        if matches!(src.at(after), Some(' ' | '\t' | '\n')) {
            return true;
        }
    }
    for kw in ["if", "while", "until", "for", "select", "case", "repeat"] {
        if src.starts_with(index, kw) {
            let after = skip_line_continuations(src, index + kw.len());
            if src.at(after).is_none() || matches!(src.at(after), Some(' ' | '\t' | '\n' | '(')) {
                return true;
            }
        }
    }
    false
}

// Returns (total length, group1..4 char lengths) of FUNCTION_HEAD_RE at start.
fn function_head_match(src: &Source, start: usize) -> Option<(usize, usize, usize, usize, usize)> {
    let mut i = start;
    let g1_start = i;
    let g1_len: usize;
    if src.starts_with(i, "function") && matches!(src.at(i + 8), Some(' ' | '\t')) {
        i += 9;
        loop {
            if matches!(src.at(i), Some(' ' | '\t')) {
                i += 1;
            } else if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
                i += 2;
            } else {
                break;
            }
        }
        g1_len = i - g1_start;
    } else {
        g1_len = 0;
    }
    // Optional name: [A-Za-z_][\w.:+@%-]*
    let name_start = i;
    let name_len = if matches!(src.at(i), Some(c) if c.is_ascii_alphabetic() || c == '_') {
        let mut j = i + 1;
        while let Some(c) = src.at(j) {
            if c.is_ascii_alphanumeric() || "_:.+@%-".contains(c) {
                j += 1;
            } else {
                break;
            }
        }
        j - name_start
    } else {
        0
    };
    i += name_len;
    // (?:[ \t]|\\\n)*
    loop {
        if matches!(src.at(i), Some(' ' | '\t')) {
            i += 1;
        } else if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
            i += 2;
        } else {
            break;
        }
    }
    // Optional paren group: (\([ \t]*\))?
    let g3_start = i;
    let g3_len = if src.at(i) == Some('(') {
        let mut j = i + 1;
        while matches!(src.at(j), Some(' ' | '\t')) {
            j += 1;
        }
        if src.at(j) == Some(')') {
            j + 1 - g3_start
        } else {
            0
        }
    } else {
        0
    };
    i += g3_len;
    // trailing group4: (?:[ \t\n]|\\\n|#[^\n]*\n)*
    let g4_start = i;
    loop {
        if matches!(src.at(i), Some(' ' | '\t' | '\n')) {
            i += 1;
        } else if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
            i += 2;
        } else if src.at(i) == Some('#') {
            match src.find_char('\n', i + 1) {
                Some(nl) => i = nl + 1,
                None => break,
            }
        } else {
            break;
        }
    }
    let g4_len = i - g4_start;
    Some((i - start, g1_len, name_len, g3_len, g4_len))
}

fn bash_function_head_length(src: &Source, start: usize) -> usize {
    let Some((total, g1, g2, g3, g4)) = function_head_match(src, start) else {
        return 0;
    };
    let name = if g2 > 0 {
        // name starts at start + g1
        src.slice(start + g1, start + g1 + g2)
    } else {
        ""
    };
    let valid = if g1 > 0 {
        g2 > 0
    } else {
        g3 > 0 && (name.is_empty() || !BASH_NON_FUNCTION_KEYWORDS.contains(&name))
    };
    if !valid {
        return 0;
    }
    if function_body_ahead(src, start + total) {
        total - g4
    } else {
        0
    }
}

fn do_ahead(src: &Source, index: usize) -> bool {
    let mut i = index;
    loop {
        match src.at(i) {
            Some(' ' | '\t' | '\n' | ';') => i += 1,
            Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
            Some('#') => {
                match src.find_char('\n', i + 1) {
                    Some(nl) => i = nl + 1,
                    None => {
                        i = src.len();
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    if src.starts_with(i, "do") {
        let after = skip_line_continuations(src, i + 2);
        return src.at(after).is_none()
            || matches!(src.at(after), Some(' ' | '\t' | '\n' | ';' | '{' | '('));
    }
    if src.at(i) == Some('{') {
        let after = skip_line_continuations(src, i + 1);
        return matches!(src.at(after), Some(' ' | '\t' | '\n'));
    }
    false
}

fn nofork_open(src: &Source, start: usize) -> Option<usize> {
    if !src.starts_with(start, "${") {
        return None;
    }
    let i = skip_line_continuations(src, start + 2);
    match src.at(i) {
        Some(' ' | '\t' | '\n' | '|') => Some(i + 1 - start),
        _ => None,
    }
}

fn zsh_safe_flags(src: &Source, start: usize) -> Option<usize> {
    if !src.starts_with(start, "${(") {
        return None;
    }
    let mut i = start + 3;
    loop {
        if src.at(i) == Some(')') {
            return Some(i + 1 - start);
        }
        let c = src.at(i)?;
        if c == 'q' && src.at(i + 1) == Some('+') {
            i += 2;
            continue;
        }
        if c == 'j' || c == 's' {
            let delim = src.at(i + 1)?;
            if "({[<\\".contains(delim) {
                return None;
            }
            i += 2;
            loop {
                let d = src.at(i)?;
                if d == delim {
                    i += 1;
                    break;
                }
                if d == ')' {
                    return None;
                }
                i += 1;
            }
            continue;
        }
        if "@AaBbCcDEfFikLMmNnOopPqStUuVvWwXZz0-".contains(c) {
            i += 1;
            continue;
        }
        return None;
    }
}

fn zsh_quoted_flag_arg_replacement(s: &str) -> String {
    let cs: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        if (cs[i] == 'j' || cs[i] == 's') && i + 1 < cs.len() {
            let delim = cs[i + 1];
            if !"({[<\\".contains(delim) {
                let mut j = i + 2;
                let mut closed = false;
                while j < cs.len() {
                    if cs[j] == ')' {
                        break;
                    }
                    if cs[j] == delim {
                        closed = true;
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                if closed {
                    i = j;
                    continue;
                }
            }
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

fn zsh_glob_modifier(src: &Source, start: usize) -> bool {
    let mut i = start;
    loop {
        match src.at(i) {
            Some('~') => return true,
            Some('^' | '=' | '#' | '+') => i += 1,
            Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
            _ => return false,
        }
    }
}

fn zsh_glob_qualifier(src: &Source, start: usize) -> Option<usize> {
    if src.at(start) != Some('(') {
        return None;
    }
    let mut i = start + 1;
    let mut count = 0usize;
    loop {
        let c = match src.at(i) {
            Some(')') => break,
            Some(c) => c,
            None => return None,
        };
        let mut matched_len = 0usize;
        // alternatives
        if "/F.@=*rwxAIERWsStUG^MTNDn-".contains(c) {
            matched_len = 1;
        }
        if matched_len == 0 && (c == 'o' || c == 'O') {
            if src.at(i + 1).is_some_and(|d| "nLlamcdN".contains(d)) {
                matched_len = 2;
            }
        }
        if matched_len == 0 && "amc".contains(c) {
            let mut j = i + 1;
            if src.at(j).is_some_and(|d| "Mwhmsd".contains(d)) {
                j += 1;
            }
            if matches!(src.at(j), Some('-' | '+')) {
                j += 1;
            }
            let ds = j;
            while src.at(j).is_some_and(|d| d.is_ascii_digit()) {
                j += 1;
            }
            if j > ds {
                matched_len = j - i;
            }
        }
        if matched_len == 0 && c == 'L' {
            let mut j = i + 1;
            if src.at(j).is_some_and(|d| "kKmMpPgGtT".contains(d)) {
                j += 1;
            }
            if matches!(src.at(j), Some('-' | '+')) {
                j += 1;
            }
            let ds = j;
            while src.at(j).is_some_and(|d| d.is_ascii_digit()) {
                j += 1;
            }
            if j > ds {
                matched_len = j - i;
            }
        }
        if matched_len == 0 && (c == 'l' || c == 'Y') {
            let mut j = i + 1;
            if matches!(src.at(j), Some('-' | '+')) {
                j += 1;
            }
            let ds = j;
            while src.at(j).is_some_and(|d| d.is_ascii_digit()) {
                j += 1;
            }
            if j > ds {
                matched_len = j - i;
            }
        }
        if matched_len == 0 && c == '[' {
            let mut j = i + 1;
            if matches!(src.at(j), Some('-' | '+')) {
                j += 1;
            }
            let ds = j;
            while src.at(j).is_some_and(|d| d.is_ascii_digit()) {
                j += 1;
            }
            if j == ds {
                return None;
            }
            if src.at(j) == Some(',') {
                j += 1;
                if matches!(src.at(j), Some('-' | '+')) {
                    j += 1;
                }
                let ds2 = j;
                while src.at(j).is_some_and(|d| d.is_ascii_digit()) {
                    j += 1;
                }
                if j == ds2 {
                    return None;
                }
            }
            if src.at(j) != Some(']') {
                return None;
            }
            matched_len = j + 1 - i;
        }
        if matched_len == 0 && c == ',' {
            matched_len = 1;
        }
        if matched_len == 0 {
            return None;
        }
        i += matched_len;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    // i at ')'
    let close_end = i + 1;
    let after = skip_line_continuations(src, close_end);
    let ok = src.at(after).is_none()
        || matches!(src.at(after), Some(' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | ')'));
    if ok {
        Some(close_end - start)
    } else {
        None
    }
}

fn zsh_subscript_match(src: &Source, start: usize) -> Option<usize> {
    if src.at(start) != Some('$') {
        return None;
    }
    let mut i = start + 1;
    loop {
        match src.at(i) {
            Some('^' | '=' | '+' | '~' | '#') => i += 1,
            Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
            _ => break,
        }
    }
    match src.at(i) {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            i += 1;
            loop {
                match src.at(i) {
                    Some(c) if c.is_ascii_alphanumeric() || c == '_' => i += 1,
                    Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
                    _ => break,
                }
            }
        }
        Some('@' | '*' | '#' | '?' | '$' | '!' | '0'..='9' | '-') => i += 1,
        _ => return None,
    }
    loop {
        if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
            i += 2;
        } else {
            break;
        }
    }
    if src.at(i) == Some('[') {
        Some(i + 1)
    } else {
        None
    }
}

fn zsh_evaluates(src: &Source, index: usize) -> bool {
    let mut at = index + 1;
    if src.starts_with(at, "{\\\n") {
        return true;
    }
    if src.at(at) == Some('{') && src.at(at + 1) == Some('(') {
        match zsh_safe_flags(src, index) {
            Some(len) => at = index + len,
            None => return true,
        }
    }
    if src.at(at) == Some('{') {
        at += 1;
    }
    zsh_glob_modifier(src, at)
}

fn parameter_prefix_end(src: &Source, start: usize) -> usize {
    let mut i = start;
    loop {
        if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
            i += 2;
        } else {
            break;
        }
    }
    if src.at(i) == Some('(') {
        if let Some(close) = src.find_char(')', i + 1) {
            i = close + 1;
        }
    }
    loop {
        match src.at(i) {
            Some('!' | '#' | '^' | '=' | '+' | '~') => i += 1,
            Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
            _ => break,
        }
    }
    i
}

fn parameter_name_end(src: &Source, start: usize) -> Option<usize> {
    let c = src.at(start)?;
    let mut i;
    if c.is_ascii_alphabetic() || c == '_' {
        i = start + 1;
        loop {
            match src.at(i) {
                Some(d) if d.is_ascii_alphanumeric() || d == '_' => i += 1,
                Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
                _ => break,
            }
        }
    } else if c.is_ascii_digit() {
        i = start + 1;
        loop {
            match src.at(i) {
                Some(d) if d.is_ascii_digit() => i += 1,
                Some('\\') if src.at(i + 1) == Some('\n') => i += 2,
                _ => break,
            }
        }
    } else if "@*#?$!-".contains(c) {
        i = start + 1;
    } else {
        return None;
    }
    while src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
        i += 2;
    }
    Some(i)
}

fn parameter_prompt(src: &Source, start: usize) -> bool {
    if src.at(start) != Some('@') {
        return false;
    }
    let i = skip_line_continuations(src, start + 1);
    if !matches!(src.at(i), Some('E' | 'P')) {
        return false;
    }
    let j = skip_line_continuations(src, i + 1);
    src.at(j) == Some('}')
}

// /(?:\\\n)*/ - returns end index after continuations
fn line_continuation_end(src: &Source, start: usize) -> usize {
    skip_line_continuations(src, start)
}

fn scan_bash(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    close: Option<Close>,
    heredocs: Option<Rc<RefCell<Vec<BashHeredoc>>>>,
    outer: Option<TextRef>,
) -> Result<BashOk, String> {
    if depth > MAX_SUBSTITUTION_DEPTH || ctx.remaining < 0 {
        return Err("invalid-structure".to_string());
    }
    let shared_heredocs = heredocs.is_some();
    let heredocs_rc = heredocs.unwrap_or_else(|| Rc::new(RefCell::new(Vec::new())));
    let mut state = BashState {
        src,
        ctx,
        commands: Vec::new(),
        nested_commands: Vec::new(),
        words: Vec::new(),
        raw_words: Vec::new(),
        heredocs: Rc::clone(&heredocs_rc),
        structures: Vec::new(),
        word: String::new(),
        literal: String::new(),
        output: String::new(),
        word_started: false,
        word_start: start,
        word_end: start,
        command_start: None,
        redirect_word_count: None,
        redirect_prefix_end: None,
        ampersand_redirect_words: None,
        command_word_index: -1,
        assignment_word: false,
        assignment_head_unsafe: false,
        invalid: None,
        redirect_target: false,
        dup_redirect: false,
        here_string: false,
        has_redirect: false,
        has_file_redirect: false,
        compound_end: false,
        dangling: false,
        outer,
    };

    let mut index = start;
    while index < src.len() {
        state.ctx.remaining -= 1;
        if state.ctx.remaining < 0 {
            return Err("invalid-structure".to_string());
        }
        let ch = src.ch(index);
        if ch == '\\' && src.at(index + 1) == Some('\n') {
            index += 2;
            continue;
        }
        if !state.word_started {
            state.word_start = index;
            if ch == ' ' || ch == '\t' {
                index += 1;
                continue;
            }
            if ch == '}'
                && state.words.is_empty()
                && !state.redirect_target
                && matches!(close, Some(Close::Brace | Close::Nofork))
                && state.structures.is_empty()
                && (shared_heredocs || state.heredocs.borrow().is_empty())
                && (close == Some(Close::Nofork) || brace_close_ahead(src, index + 1))
            {
                return close_bash_list(&mut state, index);
            }
            if ch == '}' {
                return Err(if !state.structures.is_empty() {
                    "compound-command".to_string()
                } else {
                    "invalid-structure".to_string()
                });
            }
            if let Some(step) = scan_bash_command_start(&mut state, index, depth)? {
                index = step + 1;
                continue;
            }
        }
        if ch == '\\' && index + 1 >= src.len() {
            return Err("unterminated-escape".to_string());
        }
        if !state.assignment_word
            && ("'\"\\".contains(ch)
                || (ch == '$' && matches!(src.at(index + 1), Some('\'' | '"'))))
        {
            state.assignment_head_unsafe = true;
        }
        let in_case_pattern = state
            .structures
            .last()
            .map(|s| s.phase == StructurePhase::Pattern)
            .unwrap_or(false);
        let array = (ch == '=' || ch == '(')
            && state.assignment_word
            && state.word.chars().count() > 1
            && state.word.ends_with('=')
            && !state.word.ends_with("==")
            && (state.command_word_index < 0
                || state
                    .raw_words
                    .get(state.command_word_index as usize)
                    .map(|w| BASH_ASSIGNMENT_DECLARATIONS.contains(&w.as_str()))
                    .unwrap_or(false));
        if ch == '=' && (!state.word_started || array) && src.at(index + 1) == Some('(') {
            let end = scan_bash_nested(src, index + 2, depth, &mut *state.ctx, &mut state.nested_commands, Close::Paren, None)?;
            state.word_started = true;
            let piece = src.slice(index, end + 1).to_string();
            state.word.push_str(&piece);
            state.word_end = end + 1;
            index = end + 1;
            continue;
        }
        let unit = if "\\$'\"`<>".contains(ch) {
            let tmp = Rc::new(RefCell::new(BashText {
                word: std::mem::take(&mut state.word),
                literal: std::mem::take(&mut state.literal),
                output: std::mem::take(&mut state.output),
            }));
            let allow_bracket = !state.assignment_word
                && state.command_word_index >= 0
                && state
                    .raw_words
                    .first()
                    .map(|w| !BASH_DECLARATIONS.contains(&w.as_str()))
                    .unwrap_or(true);
            let res = scan_bash_unit(
                src,
                index,
                depth,
                &mut *state.ctx,
                &mut state.nested_commands,
                TextMode::Word,
                allow_bracket,
                Some(&tmp),
            );
            {
                let mut t = tmp.borrow_mut();
                state.word = std::mem::take(&mut t.word);
                state.literal = std::mem::take(&mut t.literal);
                state.output = std::mem::take(&mut t.output);
            }
            res?
        } else {
            None
        };
        if let Some(unit) = unit {
            state.word_started = true;
            index = unit + 1;
            state.word_end = index;
            continue;
        }
        if ch == '['
            && !in_case_pattern
            && !state.assignment_word
            && !state.assignment_head_unsafe
            && state.command_word_index < 0
            && is_identifier(&state.word)
        {
            let mut subscript: Vec<CmdRef> = Vec::new();
            let end = scan_bash_subscript(
                src,
                index + 1,
                depth,
                &mut *state.ctx,
                &mut subscript,
                Some(SpanKind::AssignmentSubscript),
                None,
            )?;
            let assign = bash_operator(src, end + 1, &["+=", "="])?;
            if let Some(_assign) = assign {
                let inner = src.slice(index + 1, end);
                if state.ctx.dialect == Dialect::Posix && (inner.contains('$') || inner.contains('`')) {
                    return Err("invalid-structure".to_string());
                }
                state.nested_commands.extend(subscript);
                state.assignment_word = true;
                let piece = src.slice(index, end + 1).to_string();
                state.word.push_str(&piece);
                state.word_end = end + 1;
                index = end + 1;
                continue;
            }
        }
        if ch == '('
            && (array
                || ((in_case_pattern || state.ctx.dialect == Dialect::Bash)
                    && matches!(
                        state.word.chars().last(),
                        Some('?' | '*' | '+' | '@' | '!')
                    )))
        {
            let mode = if array { ArrayMode::Array } else { ArrayMode::Pattern };
            let end = scan_bash_array_or_pattern(src, index, depth + 1, &mut *state.ctx, &mut state.nested_commands, mode)?;
            if bash_crosses_heredoc(&state, index, end) {
                return Err("heredoc".to_string());
            }
            if array {
                if let Some(next) = src.at(end + 1) {
                    if !" \t\n;&|<>)".contains(next) {
                        return Err("invalid-structure".to_string());
                    }
                }
            }
            state.word_started = true;
            let piece = src.slice(index, end + 1).to_string();
            state.word.push_str(&piece);
            state.word_end = end + 1;
            index = end + 1;
            continue;
        }
        if ch == '#' && !state.word_started {
            let Some(newline) = src.find_char('\n', index) else {
                break;
            };
            index = newline;
            continue;
        }
        if "<>&|;\n".contains(ch) {
            let step = scan_bash_operator_or_separator(&mut state, index, depth)?;
            index = step + 1;
            continue;
        }
        if in_case_pattern && ch == ')' {
            finish_bash_word(&mut state);
            // JS index--; continue -> same index next iteration.
            continue;
        }
        if ch == ')' {
            if close != Some(Close::Paren)
                || !state.structures.is_empty()
                || (!shared_heredocs && !state.heredocs.borrow().is_empty())
            {
                return Err("compound-command".to_string());
            }
            return close_bash_list(&mut state, index);
        }
        if ch == '('
            && state.ctx.dialect == Dialect::Zsh
            && state.word_started
            && !in_case_pattern
            && zsh_glob_qualifier(src, index).is_some()
        {
            let len = zsh_glob_qualifier(src, index).unwrap();
            let end = index + len; // exclusive
            let piece = src.slice(index, end).to_string();
            state.word.push_str(&piece);
            state.literal.push_str(&piece);
            index = end;
            state.word_end = index;
            continue;
        }
        if ch == '(' {
            return Err(if state.word_started {
                "dynamic-execution".to_string()
            } else {
                "compound-command".to_string()
            });
        }
        if ch.is_whitespace() && !" \t\n".contains(ch) {
            return Err("invalid-structure".to_string());
        }
        if ch == ' ' || ch == '\t' {
            finish_bash_word(&mut state);
            index += 1;
            continue;
        }
        state.word_started = true;
        if ch == '='
            && !state.assignment_word
            && !state.assignment_head_unsafe
            && is_assignment_lhs(&state.word)
        {
            state.assignment_word = true;
        }
        state.word.push(ch);
        state.literal.push(ch);
        state.word_end = index + 1;
        index += 1;
    }

    if close.is_some() {
        return Err(if close == Some(Close::Paren) {
            "command-substitution".to_string()
        } else {
            "invalid-structure".to_string()
        });
    }
    if !state.heredocs.borrow().is_empty() {
        return Err("heredoc".to_string());
    }
    close_bash_list(&mut state, src.len())
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_assignment_lhs(s: &str) -> bool {
    let cs: Vec<char> = s.chars().collect();
    if cs.is_empty() {
        return false;
    }
    if !(cs[0].is_ascii_alphabetic() || cs[0] == '_') {
        return false;
    }
    let mut i = 1;
    while i < cs.len() && (cs[i].is_ascii_alphanumeric() || cs[i] == '_') {
        i += 1;
    }
    if i < cs.len() && cs[i] == '+' {
        i += 1;
    }
    i == cs.len()
}

fn scan_bash_operator_or_separator(
    state: &mut BashState,
    index: usize,
    depth: usize,
) -> Result<usize, String> {
    let src = state.src;
    let ch = src.ch(index);
    let redirect = if "<>&".contains(ch) {
        bash_operator(src, index, BASH_REDIRECTS)?
    } else {
        None
    };
    let case_head_kind_phase = state.structures.last().map(|s| (s.kind, s.phase));
    if let Some(redir) = redirect {
        if let Some((StructureKind::Case, phase)) = case_head_kind_phase {
            if phase != StructurePhase::Body {
                return Err("invalid-redirect".to_string());
            }
        }
        state.has_redirect = true;
        if state.command_start.is_none() {
            state.command_start = Some(state.word_start);
        }
        if state.redirect_target {
            state.invalid.get_or_insert_with(|| "invalid-redirect".to_string());
        }
        let fd_prefix = state.word_started
            && !state.assignment_head_unsafe
            && is_fd_prefix_word(&state.word);
        if fd_prefix {
            state.word.clear();
            state.literal.clear();
            state.output.clear();
            state.word_started = false;
        }
        if !fd_prefix {
            finish_bash_word(state);
        }
        if redir.starts_with('&') && state.ctx.dialect == Dialect::Posix {
            if state.ampersand_redirect_words.is_none() {
                state.ampersand_redirect_words = Some(state.words.len());
            }
        }
        if state.redirect_word_count.is_none() && state.command_word_index >= 0 {
            state.redirect_word_count = Some(state.words.len());
        }
        if redir == "<<" || redir == "<<-" {
            let delimiter = bash_heredoc_delimiter(
                src,
                index + redir.len(),
                redir == "<<-",
                state.ctx.dialect,
            );
            let Some(delimiter) = delimiter else {
                return Err("invalid-redirect".to_string());
            };
            state.has_file_redirect = true;
            if state.redirect_prefix_end.is_none() {
                let after = src.at(index + redir.len());
                state.redirect_prefix_end = Some(if matches!(after, Some(' ' | '\t')) {
                    index + redir.len()
                } else {
                    delimiter.end + 1
                });
            }
            state.heredocs.borrow_mut().push(delimiter.heredoc);
            state.word_end = delimiter.end + 1;
            state.redirect_target = false;
            state.dup_redirect = false;
            return Ok(delimiter.end);
        }
        let after = src.at(index + redir.len());
        if after.is_none() || matches!(after, Some(' ' | '\t' | '\n')) {
            if state.redirect_prefix_end.is_none() {
                state.redirect_prefix_end = Some(index + redir.len());
            }
        }
        state.redirect_target = true;
        state.dup_redirect = redir == "<&" || redir == ">&";
        state.here_string = redir == "<<<";
        return Ok(index + redir.len() - 1);
    }
    if case_head_kind_phase
        .map(|(k, p)| k == StructureKind::Case && p == StructurePhase::Pattern)
        .unwrap_or(false)
        && ch == '|'
    {
        finish_bash_word(state);
        return Ok(index.saturating_sub(1));
    }
    let structure_info = state.structures.last().map(|s| (s.kind, s.phase));
    let case_body = matches!(structure_info, Some((StructureKind::Case, StructurePhase::Body)));
    let operators: &[&'static str] = if state.ctx.dialect == Dialect::Zsh {
        if case_body { ZSH_CASE_OPERATORS } else { ZSH_LIST_OPERATORS }
    } else if case_body {
        BASH_CASE_OPERATORS
    } else {
        BASH_LIST_OPERATORS
    };
    let operator = bash_operator(src, index, operators)?;
    let separator: String = operator.map(str::to_string).unwrap_or_else(|| ch.to_string());
    if case_body && separator.starts_with(';') && separator.chars().count() > 1 {
        if !end_bash_list(state) {
            return Err("invalid-structure".to_string());
        }
        if let Some(st) = state.structures.last_mut() {
            st.phase = StructurePhase::Pattern;
            st.pattern_started = false;
        }
        return Ok(index + separator.chars().count() - 1);
    }
    if let Some((StructureKind::Case, phase)) = structure_info {
        if phase == StructurePhase::Header || phase == StructurePhase::Pattern {
            if separator != "\n" {
                return Err("compound-command".to_string());
            }
            if phase == StructurePhase::Pattern && (state.word_started || !state.words.is_empty()) {
                return Err("compound-command".to_string());
            }
            finish_bash_word(state);
            return read_bash_heredocs(state, index, depth);
        }
    }
    if let Some((kind, phase)) = structure_info {
        if matches!(kind, StructureKind::For | StructureKind::Repeat)
            && matches!(phase, StructurePhase::Header | StructurePhase::Do)
        {
            if separator != ";" && separator != "\n" {
                return Err("compound-command".to_string());
            }
            if phase == StructurePhase::Header
                && state.structures.last().map(|s| !s.saw_in).unwrap_or(false)
                && !state.word_started
                && state.words.is_empty()
            {
                return Err("compound-command".to_string());
            }
        }
    }
    if separator == "\n" && !pending(state) {
        return read_bash_heredocs(state, index, depth);
    }
    if separator == ";" && state.ctx.dialect == Dialect::Zsh && !pending(state) && !state.dangling {
        return Ok(index);
    }
    finish_bash_command(state, true, separator == "\n");
    if let Some(st) = state.structures.last_mut() {
        if st.kind == StructureKind::For && st.phase == StructurePhase::Header {
            st.phase = StructurePhase::Do;
        }
    }
    state.dangling = !(separator == ";" || separator == "\n" || (separator.starts_with('&') && separator != "&&"));
    if separator == "\n" && !state.heredocs.borrow().is_empty() {
        return Ok(index.saturating_sub(1));
    }
    Ok(index + separator.chars().count() - 1)
}

fn is_fd_prefix_word(word: &str) -> bool {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if word.starts_with('{') && word.ends_with('}') && word.len() >= 3 {
        let inner = &word[1..word.len() - 1];
        return is_identifier(inner) && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    false
}

fn bash_crosses_heredoc(state: &BashState, start: usize, end: usize) -> bool {
    !state.heredocs.borrow().is_empty() && state.src.slice(start, end).contains('\n')
}

fn read_bash_heredocs(state: &mut BashState, index: usize, depth: usize) -> Result<usize, String> {
    let mut end = index;
    let list: Vec<BashHeredoc> = state.heredocs.borrow_mut().drain(..).collect();
    for heredoc in list {
        let Some(body) = bash_heredoc(state.src, end + 1, &heredoc) else {
            return Err("heredoc".to_string());
        };
        if let Some(cmd) = &heredoc.command {
            if let Some(start) = heredoc.start {
                let res = trim_spaces_newlines(state.src.slice(start, body.end));
                cmd.borrow_mut().resource = res;
            }
        }
        let body_text = state.src.slice(body.body_start, body.body_end).to_string();
        let text = new_text();
        if heredoc.quoted {
            let mut t = text.borrow_mut();
            t.word = body_text.clone();
            t.literal = body_text.clone();
        } else {
            let body_src = Source::new(&body_text);
            scan_bash_span(
                &body_src,
                0,
                depth,
                state.ctx,
                &mut state.commands,
                SpanKind::Heredoc,
                true,
                Some(&text),
            )?;
        }
        if heredoc.binding {
            bash_evaluates_expansion(&text.borrow(), BashEvaluation::Deferred, state.ctx);
        }
        end = body.end;
    }
    Ok(end)
}

fn structure_snapshot(state: &BashState) -> Option<(StructureKind, StructurePhase, usize, bool, bool, bool, bool)> {
    state
        .structures
        .last()
        .map(|s| (s.kind, s.phase, s.count, s.saw_else, s.saw_in, s.pattern_started, s.parenthesized))
}

fn scan_bash_command_start(
    state: &mut BashState,
    index: usize,
    depth: usize,
) -> Result<Option<usize>, String> {
    let src = state.src;
    let ch = src.ch(index);
    let (skind, sphase, _, _, saw_in, pattern_started, parenthesized) =
        structure_snapshot(state).unwrap_or((StructureKind::If, StructurePhase::Header, 0, false, false, false, false));
    let has_structure = !state.structures.is_empty();
    if has_structure
        && sphase == StructurePhase::Pattern
        && !pattern_started
        && state.words.is_empty()
        && ch == '('
    {
        if let Some(st) = state.structures.last_mut() {
            st.pattern_started = true;
        }
        return Ok(Some(index));
    }
    if has_structure && sphase == StructurePhase::Pattern && ch == '|' {
        if state.words.is_empty() {
            return Err("compound-command".to_string());
        }
        finish_bash_word(state);
        if let Some(st) = state.structures.last_mut() {
            st.pattern_started = true;
        }
        return Ok(Some(index));
    }
    if has_structure && sphase == StructurePhase::Pattern && ch == ')' {
        if state.words.is_empty() {
            return Err("compound-command".to_string());
        }
        finish_bash_command(state, false, false);
        if let Some(st) = state.structures.last_mut() {
            st.phase = StructurePhase::Body;
            st.count = 0;
        }
        return Ok(Some(index));
    }
    if has_structure
        && skind == StructureKind::For
        && sphase == StructurePhase::Header
        && ch == '('
        && src.at(index + 1) != Some('(')
    {
        let end = scan_bash_array_or_pattern(
            src,
            index,
            depth + 1,
            state.ctx,
            &mut state.nested_commands,
            ArrayMode::Array,
        )?;
        if bash_crosses_heredoc(state, index, end) {
            return Err("heredoc".to_string());
        }
        finish_bash_command(state, false, false);
        if let Some(st) = state.structures.last_mut() {
            st.phase = StructurePhase::Do;
            st.parenthesized = true;
        }
        if !do_ahead(src, end + 1) {
            state.structures.pop();
        }
        return Ok(Some(end));
    }
    if has_structure
        && skind == StructureKind::Repeat
        && sphase == StructurePhase::Do
        && ch != '\n'
        && ch != '#'
        && ch != ';'
    {
        let tok = token_re(src, index).map(|e| src.slice(index, e));
        if tok != Some("do") {
            state.structures.pop();
        }
    }
    if let Some(keyword_step) = scan_bash_keyword(state, index, depth)? {
        return Ok(Some(keyword_step));
    }
    let (skind2, sphase2, _, _, _, _, _) =
        structure_snapshot(state).unwrap_or((StructureKind::If, StructurePhase::Header, 0, false, false, false, false));
    let has_structure2 = !state.structures.is_empty();
    if has_structure2
        && skind2 == StructureKind::For
        && sphase2 == StructurePhase::Do
        && ch != '\n'
        && ch != '#'
        && ch != ';'
    {
        if ch != '{' || !space_continuation_ahead(src, index + 1) {
            return Err("compound-command".to_string());
        }
        state.structures.pop();
    }
    let at_start = at_command_start(state);
    let function_head = if at_start && ch == '(' {
        bash_function_head_length(src, index)
    } else {
        0
    };
    if function_head > 0 {
        return Ok(Some(index + function_head - 1));
    }
    if at_start && ch == '!' && negation_ahead(src, index + 1) {
        return Ok(Some(index));
    }
    let for_header = !state.structures.is_empty()
        && structure_snapshot(state).map(|s| s.0 == StructureKind::For && s.1 == StructurePhase::Header).unwrap_or(false);
    let compound_open = if (at_start || for_header) && "( [".replace(' ', "").contains(ch) {
        bash_operator(src, index, &["((", "[["])?
    } else {
        None
    };
    if let Some(open) = compound_open {
        if open == "((" {
            if for_header && !state.words.is_empty() {
                return Err("compound-command".to_string());
            }
            let span = if for_header { SpanKind::ForArithmetic } else { SpanKind::Arithmetic };
            let end = scan_bash_arithmetic(src, index + 2, depth, state.ctx, &mut state.commands, span)?;
            if let Some(end) = end {
                if bash_crosses_heredoc(state, index, end) {
                    return Err("heredoc".to_string());
                }
                if !for_header && state.ctx.dialect == Dialect::Posix {
                    let subshells = scan_bash(src, index + 1, depth + 1, state.ctx, Some(Close::Paren), None, None)?;
                    if subshells.end != end {
                        return Err("compound-command".to_string());
                    }
                    let seen: HashSet<(String, Vec<String>)> = state
                        .commands
                        .iter()
                        .map(|c| {
                            let b = c.borrow();
                            (b.resource.clone(), b.words.clone())
                        })
                        .collect();
                    for command in subshells.commands {
                        let key = {
                            let b = command.borrow();
                            (b.resource.clone(), b.words.clone())
                        };
                        if !seen.contains(&key) {
                            state.commands.push(command);
                        }
                    }
                }
                if for_header {
                    if let Some(st) = state.structures.last_mut() {
                        st.phase = StructurePhase::Do;
                        st.saw_in = true;
                    }
                } else {
                    bash_statement(state);
                    state.compound_end = true;
                }
                return Ok(Some(end));
            }
            if for_header {
                return Err("invalid-structure".to_string());
            }
        }
    }
    if at_start
        && (ch == '(' || (ch == '{' && space_continuation_ahead(src, index + 1)))
    {
        let group = scan_bash(
            src,
            index + 1,
            depth + 1,
            state.ctx,
            Some(if ch == '{' { Close::Brace } else { Close::Paren }),
            Some(Rc::clone(&state.heredocs)),
            None,
        )?;
        if src.slice(index + 1, group.end).trim().is_empty() {
            return Err("invalid-structure".to_string());
        }
        state.commands.extend(group.commands);
        bash_statement(state);
        state.compound_end = true;
        return Ok(Some(group.end));
    }
    if at_start && compound_open == Some("[[") && space_continuation_ahead(src, index + 2) {
        let end = scan_bash_conditional(src, index + 2, depth, state.ctx, &mut state.commands)?;
        if bash_crosses_heredoc(state, index, end) {
            return Err("heredoc".to_string());
        }
        bash_statement(state);
        state.compound_end = true;
        return Ok(Some(end));
    }
    let _ = (saw_in, parenthesized);
    Ok(None)
}

fn compound_ahead(src: &Source, mut i: usize) -> bool {
    loop {
        if src.at(i) == Some('!') {
            i += 1;
            loop {
                if matches!(src.at(i), Some(' ' | '\t')) {
                    i += 1;
                } else if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
                    i += 2;
                } else {
                    break;
                }
            }
            continue;
        }
        break;
    }
    if matches!(src.at(i), Some('{' | '(')) {
        return true;
    }
    if src.starts_with(i, "[[") {
        let after = skip_line_continuations(src, i + 2);
        if matches!(src.at(after), Some(' ' | '\t' | '\n')) {
            return true;
        }
    }
    for kw in ["if", "while", "until", "for", "select", "case", "repeat"] {
        if src.starts_with(i, kw) {
            let next = src.at(i + kw.len());
            if next.is_none() || !(next.unwrap().is_ascii_alphanumeric() || next == Some('_')) {
                return true;
            }
        }
    }
    false
}

fn sep_one(src: &Source, i: usize) -> Option<usize> {
    if matches!(src.at(i), Some(' ' | '\t')) {
        Some(i + 1)
    } else if src.at(i) == Some('\\') && src.at(i + 1) == Some('\n') {
        Some(i + 2)
    } else {
        None
    }
}
fn sep_plus(src: &Source, mut i: usize) -> Option<usize> {
    let first = sep_one(src, i)?;
    i = first;
    while let Some(n) = sep_one(src, i) {
        i = n;
    }
    Some(i)
}

fn coproc_ahead_len(src: &Source, start: usize) -> Option<usize> {
    if !src.starts_with(start, "coproc") {
        return None;
    }
    let p0 = sep_plus(src, start + 6)?;
    let candidates = |base: usize| -> Option<usize> {
        // optional identifier then sep_plus then compound
        if let Some(c) = src.at(base) {
            if c.is_ascii_alphabetic() || c == '_' {
                let mut j = base + 1;
                while src.at(j).is_some_and(|d| d.is_ascii_alphanumeric() || d == '_') {
                    j += 1;
                }
                if let Some(p) = sep_plus(src, j) {
                    if compound_ahead(src, p) {
                        return Some(p);
                    }
                }
            }
        }
        None
    };
    // base after optional --
    let mut bases = vec![p0];
    if src.starts_with(p0, "--") {
        if let Some(p) = sep_plus(src, p0 + 2) {
            bases.push(p);
        }
    }
    for base in bases.iter().rev() {
        if compound_ahead(src, *base) {
            return Some(*base - start);
        }
        if let Some(p) = candidates(*base) {
            return Some(p - start);
        }
    }
    None
}

fn time_ahead_len(src: &Source, start: usize) -> Option<usize> {
    if !src.starts_with(start, "time") {
        return None;
    }
    let mut p = sep_plus(src, start + 4)?;
    if src.starts_with(p, "-p") {
        if let Some(n) = sep_plus(src, p + 2) {
            p = n;
        }
    }
    if src.starts_with(p, "--") {
        if let Some(n) = sep_plus(src, p + 2) {
            p = n;
        }
    }
    if compound_ahead(src, p) {
        Some(p - start)
    } else {
        None
    }
}

fn scan_bash_keyword(
    state: &mut BashState,
    index: usize,
    depth: usize,
) -> Result<Option<usize>, String> {
    let src = state.src;
    let ch = src.ch(index);
    if !(ch.is_ascii_alphabetic() || ch == '_') {
        return Ok(None);
    }
    let token_end = token_re(src, index);
    let token: Option<&str> = token_end.map(|e| src.slice(index, e));
    let token_len = token.map(|t| t.chars().count()).unwrap_or(0);
    let end = index as isize + token_len as isize - 1;
    let end_u = end.max(0) as usize;
    let snap = structure_snapshot(state);
    let has_structure = snap.is_some();
    if let Some((StructureKind::Case, StructurePhase::Header, _, _, _, _, _)) = snap {
        if token == Some("in") {
            if state.words.len() != 1 || state.has_redirect {
                return Err("compound-command".to_string());
            }
            finish_bash_command(state, false, false);
            if let Some(st) = state.structures.last_mut() {
                st.phase = StructurePhase::Pattern;
                st.pattern_started = false;
            }
            return Ok(Some(end_u));
        }
    }
    if has_structure {
        if let Some((StructureKind::For, phase, _, _, saw_in, _, parenthesized)) = snap {
            if (phase == StructurePhase::Header || phase == StructurePhase::Do)
                && !saw_in
                && !parenthesized
                && token == Some("in")
                && (phase == StructurePhase::Do || state.words.len() >= 1)
            {
                if let Some(st) = state.structures.last_mut() {
                    st.saw_in = true;
                    st.phase = StructurePhase::Header;
                }
                return Ok(Some(end_u));
            }
        }
        if let Some((_, StructurePhase::Pattern, _, _, _, pattern_started, _)) = snap {
            if !pattern_started && state.words.is_empty() && token == Some("esac") {
                state.structures.pop();
                bash_statement(state);
                state.compound_end = true;
                return Ok(Some(end_u));
            }
        }
        if let Some((StructureKind::For, StructurePhase::Header, _, _, false, _, _)) = snap {
            if state.words.len() == 1 && !state.has_redirect && token == Some("do") {
                finish_bash_command(state, false, false);
                if let Some(st) = state.structures.last_mut() {
                    st.phase = StructurePhase::Do;
                }
            }
        }
    }
    let in_header = bash_in_header(state);
    let is_reserved = matches!(token, Some("then" | "elif" | "else" | "fi" | "do" | "done" | "esac"));
    let phase_do = structure_snapshot(state)
        .map(|s| s.1 == StructurePhase::Do)
        .unwrap_or(false);
    if is_reserved
        && state.words.is_empty()
        && !state.redirect_target
        && (!in_header || (token == Some("do") && phase_do))
    {
        if (state.has_redirect && state.ctx.dialect != Dialect::Zsh)
            || !end_bash_list(state)
            || state.structures.is_empty()
        {
            return Err("compound-command".to_string());
        }
        let tok = token.unwrap();
        let snap2 = structure_snapshot(state).unwrap();
        match tok {
            "then" => {
                if snap2.0 != StructureKind::If || snap2.1 != StructurePhase::Condition || snap2.2 == 0 {
                    return Err("compound-command".to_string());
                }
                if let Some(st) = state.structures.last_mut() {
                    st.phase = StructurePhase::Body;
                    st.count = 0;
                }
                return Ok(Some(end_u));
            }
            "elif" | "else" => {
                if snap2.0 != StructureKind::If
                    || snap2.1 != StructurePhase::Body
                    || snap2.2 == 0
                    || snap2.3
                {
                    return Err("compound-command".to_string());
                }
                if let Some(st) = state.structures.last_mut() {
                    st.phase = if tok == "elif" { StructurePhase::Condition } else { StructurePhase::Body };
                    st.saw_else = tok == "else";
                    st.count = 0;
                }
                return Ok(Some(end_u));
            }
            "do" => {
                if !matches!(
                    snap2.0,
                    StructureKind::For | StructureKind::While | StructureKind::Until | StructureKind::Repeat
                ) || !matches!(snap2.1, StructurePhase::Condition | StructurePhase::Do)
                    || (snap2.0 != StructureKind::For && snap2.0 != StructureKind::Repeat && snap2.2 == 0)
                {
                    return Err("compound-command".to_string());
                }
                if let Some(st) = state.structures.last_mut() {
                    st.phase = StructurePhase::Body;
                    st.count = 0;
                }
                return Ok(Some(end_u));
            }
            "fi" | "done" | "esac" => {
                let invalid = (tok == "fi"
                    && (snap2.0 != StructureKind::If || snap2.1 != StructurePhase::Body || snap2.2 == 0))
                    || (tok == "done"
                        && (!matches!(
                            snap2.0,
                            StructureKind::For | StructureKind::While | StructureKind::Until | StructureKind::Repeat
                        ) || snap2.1 != StructurePhase::Body
                            || snap2.2 == 0))
                    || (tok == "esac" && (snap2.0 != StructureKind::Case || snap2.1 == StructurePhase::Header));
                if invalid {
                    return Err("compound-command".to_string());
                }
                state.structures.pop();
                bash_statement(state);
                state.compound_end = true;
                return Ok(Some(end_u));
            }
            _ => {}
        }
    }
    if !at_command_start(state) {
        return Ok(None);
    }
    let definition_len = bash_function_head_length(src, index);
    if definition_len > 0 {
        return Ok(Some(index + definition_len - 1));
    }
    if matches!(token, Some("if" | "while" | "until" | "for" | "select" | "case"))
        || (token == Some("repeat") && state.ctx.dialect != Dialect::Bash)
    {
        if depth + state.structures.len() >= MAX_SUBSTITUTION_DEPTH {
            return Err("compound-command".to_string());
        }
        let tok = token.unwrap();
        let kind = if tok == "select" {
            StructureKind::For
        } else if tok == "if" {
            StructureKind::If
        } else if tok == "while" {
            StructureKind::While
        } else if tok == "until" {
            StructureKind::Until
        } else if tok == "for" || tok == "select" {
            StructureKind::For
        } else if tok == "case" {
            StructureKind::Case
        } else {
            StructureKind::Repeat
        };
        let phase = if matches!(tok, "for" | "select" | "case" | "repeat") {
            StructurePhase::Header
        } else {
            StructurePhase::Condition
        };
        state.structures.push(Structure {
            kind,
            phase,
            count: 0,
            saw_else: false,
            saw_in: false,
            pattern_started: false,
            parenthesized: false,
        });
        state.dangling = false;
        return Ok(Some(end_u));
    }
    let prefix_len = if token == Some("coproc") {
        coproc_ahead_len(src, index)
    } else if token == Some("time") {
        time_ahead_len(src, index)
    } else {
        None
    };
    if let Some(len) = prefix_len {
        return Ok(Some(index + len - 1));
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextMode {
    Word,
    Quoted,
    Arithmetic,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    Double,
    Heredoc,
    Arithmetic,
    ForArithmetic,
    BracketArithmetic,
    Subscript,
    QuotedSubscript,
    AssignmentSubscript,
    ArithmeticQuote,
    ArithmeticDouble,
    ParameterQuote,
}

struct SpanDef {
    open: Option<char>,
    close: Option<char>,
    reject: &'static str,
    mode: TextMode,
}

fn span_def(kind: SpanKind) -> SpanDef {
    match kind {
        SpanKind::Double => SpanDef { open: None, close: Some('"'), reject: "", mode: TextMode::Quoted },
        SpanKind::Heredoc => SpanDef { open: None, close: None, reject: "", mode: TextMode::Quoted },
        SpanKind::Arithmetic => SpanDef { open: Some('('), close: Some(')'), reject: ";#}", mode: TextMode::Arithmetic },
        SpanKind::ForArithmetic => SpanDef { open: Some('('), close: Some(')'), reject: "#}", mode: TextMode::Arithmetic },
        SpanKind::BracketArithmetic => {
            SpanDef { open: None, close: Some(']'), reject: ";|&<>()[\n'\"\\#", mode: TextMode::Arithmetic }
        }
        SpanKind::Subscript => SpanDef { open: Some('['), close: Some(']'), reject: "\"}", mode: TextMode::Arithmetic },
        SpanKind::QuotedSubscript => SpanDef { open: Some('['), close: Some(']'), reject: "\"", mode: TextMode::Quoted },
        SpanKind::AssignmentSubscript => {
            SpanDef { open: Some('['), close: Some(']'), reject: " \t\n\r\u{0b}\u{0c};&|<>()", mode: TextMode::Arithmetic }
        }
        SpanKind::ArithmeticQuote => SpanDef { open: None, close: Some('\''), reject: "()[];\"}", mode: TextMode::Quoted },
        SpanKind::ArithmeticDouble => SpanDef { open: None, close: Some('"'), reject: "()[];}", mode: TextMode::Quoted },
        SpanKind::ParameterQuote => SpanDef { open: None, close: Some('\''), reject: "\"}[]", mode: TextMode::Quoted },
    }
}

fn scan_bash_span(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    span_kind: SpanKind,
    allow_bracket: bool,
    text: Option<&TextRef>,
) -> Result<usize, String> {
    let span = span_def(span_kind);
    let mut nesting = 0i32;
    let mut index = start;
    while index < src.len() {
        ctx.remaining -= 1;
        if ctx.remaining < 0 {
            return Err("invalid-structure".to_string());
        }
        let ch = src.ch(index);
        if Some(ch) == span.close && nesting == 0 {
            return Ok(index);
        }
        let prev = if index > 0 { src.at(index - 1) } else { None };
        if span.reject.contains(ch) && !(ch == '#' && matches!(prev, Some(c) if c.is_ascii_digit() || c == '$')) {
            return Err("invalid-structure".to_string());
        }
        if Some(ch) == span.open {
            nesting += 1;
            if nesting as usize + depth > MAX_SUBSTITUTION_DEPTH {
                return Err("invalid-structure".to_string());
            }
        }
        if Some(ch) == span.close {
            nesting -= 1;
        }
        let unit = if Some(ch) == span.open || Some(ch) == span.close {
            None
        } else {
            scan_bash_unit(src, index, depth, ctx, commands, span.mode, allow_bracket, text)?
        };
        if let Some(end) = unit {
            index = end + 1;
            continue;
        }
        if ch == '\\' && (span.open == Some(src.ch(index + 1)) || span.close == Some(src.ch(index + 1)))
            && src.at(index + 1).is_some()
        {
            if let Some(t) = text {
                bash_append(t, src.slice(index, index + 2));
            }
            index += 2;
            continue;
        }
        if let Some(t) = text {
            bash_append(t, &ch.to_string());
        }
        index += 1;
    }
    if span.close.is_some() {
        Err("unterminated-quote".to_string())
    } else {
        Ok(src.len())
    }
}

fn scan_bash_nested(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    close: Close,
    text: Option<&TextRef>,
) -> Result<usize, String> {
    let nested = scan_bash(src, start, depth + 1, ctx, Some(close), None, text.cloned())?;
    commands.extend(nested.commands);
    Ok(nested.end)
}

fn scan_bash_dollar_or_backtick(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    quoted: bool,
    allow_bracket: bool,
    text: Option<&TextRef>,
) -> Result<usize, String> {
    if depth >= MAX_SUBSTITUTION_DEPTH {
        return Err("command-substitution".to_string());
    }
    if src.at(start) == Some('`') {
        return scan_bash_backtick(src, start, depth + 1, ctx, commands, quoted, text);
    }
    if src.starts_with(start, "$((") {
        if let Some(end) = scan_bash_arithmetic(src, start + 3, depth + 1, ctx, commands, SpanKind::Arithmetic)? {
            return Ok(end);
        }
    }
    if src.starts_with(start, "$(") {
        return scan_bash_nested(src, start + 2, depth, ctx, commands, Close::Paren, text);
    }
    if let Some(nofork_len) = nofork_open(src, start) {
        return scan_bash_nested(src, start + nofork_len, depth, ctx, commands, Close::Nofork, text);
    }
    if src.starts_with(start, "${") {
        let parameter = new_text();
        let end = scan_bash_parameter(src, start + 2, depth + 1, ctx, commands, quoted, &parameter)?;
        let after = skip_line_continuations(src, start + 2);
        let mut indirect = src.at(after) == Some('!');
        if !indirect && ctx.dialect != Dialect::Bash && src.at(start + 2) == Some('(') {
            if let Some(len) = zsh_safe_flags(src, start) {
                let content = src.slice(start + 3, start + len - 1);
                let stripped = zsh_quoted_flag_arg_replacement(content);
                if stripped.contains('P') {
                    indirect = true;
                }
            }
        }
        if indirect {
            ctx.variable_sink = true;
            if bash_evaluates_expansion(&parameter.borrow(), BashEvaluation::Binding, ctx) {
                return Err("dynamic-execution".to_string());
            }
        }
        if let Some(t) = text {
            let p = parameter.borrow();
            let mut tb = t.borrow_mut();
            tb.literal.push_str(&p.literal);
            tb.output.push_str(&p.output);
        }
        return Ok(end);
    }
    if !allow_bracket && ctx.dialect == Dialect::Posix {
        return Err("command-substitution".to_string());
    }
    let expression = new_text();
    let end = scan_bash_span(
        src,
        start + 2,
        depth + 1,
        ctx,
        commands,
        SpanKind::BracketArithmetic,
        true,
        Some(&expression),
    )?;
    if bash_evaluates_expansion(&expression.borrow(), BashEvaluation::Arithmetic, ctx) {
        return Err("dynamic-execution".to_string());
    }
    Ok(end)
}

fn scan_bash_arithmetic(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    span: SpanKind,
) -> Result<Option<usize>, String> {
    let mut arithmetic: Vec<CmdRef> = Vec::new();
    let text = new_text();
    let end = scan_bash_span(src, start, depth, ctx, &mut arithmetic, span, true, Some(&text))
        .map_err(|_| "invalid-structure".to_string())?;
    let close = bash_operator(src, end, &["))"])?;
    if close.is_none() {
        return Ok(None);
    }
    if bash_evaluates_expansion(&text.borrow(), BashEvaluation::Arithmetic, ctx) {
        return Err("dynamic-execution".to_string());
    }
    commands.extend(arithmetic);
    Ok(Some(end + 1))
}

fn scan_bash_backtick(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    quoted: bool,
    text: Option<&TextRef>,
) -> Result<usize, String> {
    let mut source = String::new();
    let mut index = start + 1;
    while index < src.len() {
        ctx.remaining -= 1;
        if ctx.remaining < 0 {
            return Err("invalid-structure".to_string());
        }
        let ch = src.ch(index);
        if ch == '`' {
            let inner_src = Source::new(&source);
            let inner = scan_bash(&inner_src, 0, depth, ctx, None, None, text.cloned());
            match inner {
                Ok(inner) => {
                    commands.extend(inner.commands);
                    return Ok(index);
                }
                Err(_) => return Err("command-substitution".to_string()),
            }
        }
        let next = src.at(index + 1).unwrap_or('\0');
        if ch == '\\' && ("$`\\\n".contains(next) || (quoted && next == '"')) {
            index += 1;
            if next != '\n' {
                source.push(next);
            }
            index += 1;
            continue;
        }
        source.push(ch);
        index += 1;
    }
    Err("command-substitution".to_string())
}

fn scan_bash_unit(
    src: &Source,
    index: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    mode: TextMode,
    allow_bracket: bool,
    text: Option<&TextRef>,
) -> Result<Option<usize>, String> {
    let ch = src.ch(index);
    let next = src.at(index + 1).unwrap_or('\0');
    if ch == '\\' {
        if mode == TextMode::Quoted && !"$`\"\\\n".contains(next) {
            return Ok(None);
        }
        if let Some(t) = text {
            if next != '\n' {
                bash_append(t, src.slice(index + 1, index + 2));
            }
        }
        return Ok(Some(index + 1));
    }
    if ch == '$' && ctx.dialect != Dialect::Bash && zsh_evaluates(src, index) {
        return Err("dynamic-execution".to_string());
    }
    if ch == '$'
        && ctx.dialect != Dialect::Bash
        && (mode == TextMode::Word || mode == TextMode::Quoted)
    {
        if let Some(bracket) = zsh_subscript_match(src, index) {
            let subscript = new_text();
            let span = if mode == TextMode::Quoted {
                SpanKind::QuotedSubscript
            } else {
                SpanKind::Subscript
            };
            let end = scan_bash_subscript(src, bracket, depth, ctx, commands, Some(span), Some(&subscript))?;
            if let Some(t) = text {
                let mut tb = t.borrow_mut();
                tb.word.push_str(src.slice(index, bracket));
                tb.word.push_str(&subscript.borrow().word);
                tb.word.push(']');
            }
            return Ok(Some(end));
        }
    }
    let opener: Option<&'static str> = if ch == '$' {
        bash_operator(
            src,
            index,
            &["$$", "$((", "$(", "${", "$[", "$'", "$\""],
        )?
    } else if mode == TextMode::Word && (ch == '<' || ch == '>') {
        if src.at(index + 1) == Some('(') {
            Some(if ch == '<' { "<(" } else { ">(" })
        } else {
            None
        }
    } else {
        None
    };
    if opener == Some("$$") {
        let quote_start = line_continuation_end(src, index + 2);
        if src.at(quote_start) == Some('\'') {
            let Some(next_quote) = src.find_char('\'', quote_start + 1) else {
                return Err("unterminated-quote".to_string());
            };
            if src.slice(quote_start + 1, next_quote).contains('\\')
                && src.slice_from_contains(next_quote + 1, "'")
            {
                return Err("unterminated-quote".to_string());
            }
        }
        if let Some(t) = text {
            t.borrow_mut().word.push_str("$$");
        }
        return Ok(Some(index + 1));
    }
    if mode == TextMode::Word && opener == Some("$'") {
        let quote = bash_ansi_quote(src, index + 1, ctx.dialect, true)?;
        let first_quote = src.find_char('\'', index + 2);
        if Some(quote.end) != first_quote {
            let prev_dollar = ctx.dialect != Dialect::Bash && index >= 2 && src.at(index - 2) == Some('$');
            let posix_mismatch = ctx.dialect == Dialect::Posix && {
                let after_part = first_quote
                    .map(|q| src.slice(q + 1, src.len()))
                    .unwrap_or_else(|| src.slice_from(0));
                let next_q = match first_quote {
                    Some(q) => src.find_char('\'', q + 1),
                    None => src.find_char('\'', 0),
                };
                let less = next_q.map(|n| n < quote.end).unwrap_or(true);
                let has_special = after_part.contains('#')
                    || after_part.contains('"')
                    || after_part.contains('\n')
                    || after_part.contains("\\'");
                less || has_special
            };
            if prev_dollar || posix_mismatch {
                return Err("unterminated-quote".to_string());
            }
        }
        if let Some(t) = text {
            bash_append(t, &quote.value);
        }
        return Ok(Some(quote.end));
    }
    if mode == TextMode::Arithmetic && opener == Some("$'") {
        let quote = bash_ansi_quote(src, index + 1, ctx.dialect, true)?;
        let first_quote = src.find_char('\'', index + 2);
        if Some(quote.end) != first_quote
            || quote.value.chars().any(|c| "()[];\"}".contains(c))
        {
            return Err("invalid-structure".to_string());
        }
        if let Some(t) = text {
            bash_append(t, &quote.value);
        }
        let end = scan_bash_span(src, index + 2, depth, ctx, commands, SpanKind::ArithmeticQuote, allow_bracket, text)?;
        return Ok(Some(end));
    }
    if mode == TextMode::Word && ch == '\'' {
        let Some(end) = src.find_char('\'', index + 1) else {
            return Err("unterminated-quote".to_string());
        };
        if let Some(t) = text {
            bash_append(t, src.slice(index + 1, end));
        }
        return Ok(Some(end));
    }
    if mode == TextMode::Arithmetic && ch == '\'' {
        let end = scan_bash_span(src, index + 1, depth, ctx, commands, SpanKind::ArithmeticQuote, allow_bracket, text)?;
        return Ok(Some(end));
    }
    if mode == TextMode::Word && opener == Some("$\"") {
        let end = scan_bash_span(src, index + 2, depth, ctx, commands, SpanKind::Double, allow_bracket, text)?;
        return Ok(Some(end));
    }
    if mode != TextMode::Quoted && ch == '"' {
        let span = if mode == TextMode::Arithmetic {
            SpanKind::ArithmeticDouble
        } else {
            SpanKind::Double
        };
        let end = scan_bash_span(src, index + 1, depth, ctx, commands, span, allow_bracket, text)?;
        return Ok(Some(end));
    }
    let end: Option<usize> = if opener == Some("<(") || opener == Some(">(") {
        Some(scan_bash_nested(src, index + 2, depth, ctx, commands, Close::Paren, text)?)
    } else if (opener.is_some() && opener != Some("$'") && opener != Some("$\"")) || ch == '`' {
        Some(scan_bash_dollar_or_backtick(src, index, depth, ctx, commands, mode != TextMode::Word, allow_bracket, text)?)
    } else {
        None
    };
    if end.is_none() && ch == '$' && matches!(next, c if c.is_ascii_alphanumeric() || "_@*#?$!-".contains(c)) {
        if let Some(t) = text {
            t.borrow_mut().word.push('$');
        }
        return Ok(Some(index));
    }
    if let (Some(t), Some(end)) = (text, end) {
        t.borrow_mut().word.push_str(src.slice(index, end + 1));
    }
    Ok(end)
}

fn scan_bash_parameter(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    quoted: bool,
    text: &TextRef,
) -> Result<usize, String> {
    let name_start = parameter_prefix_end(src, start);
    let mut colon: isize = match parameter_name_end(src, name_start) {
        Some(end) => end as isize,
        None => -1,
    };
    let name = if colon > name_start as isize {
        src.slice(name_start, colon as usize).replace("\\\n", "")
    } else {
        String::new()
    };
    if ctx.dialect != Dialect::Bash {
        let special = name == "NULLCMD"
            || name == "READNULLCMD"
            || (variable_builtin_name_exact(&name)
                && colon >= 0
                && src.at(colon as usize).is_some_and(|c| "[=:".contains(c)));
        if special {
            return Err("dynamic-execution".to_string());
        }
    }
    if name == "PS4" {
        ctx.eval_sink = true;
    }
    let mut evaluation: Option<BashEvaluation> = None;
    let mut word_offset = 0usize;
    let mut literal_offset = 0usize;
    let mut index = start;
    while index < src.len() {
        ctx.remaining -= 1;
        if ctx.remaining < 0 {
            return Err("invalid-structure".to_string());
        }
        let ch = src.ch(index);
        if ch == '}' {
            if let Some(ev) = evaluation {
                let tb = text.borrow();
                let snap = BashText {
                    word: tb.word.chars().skip(word_offset).collect(),
                    literal: tb.literal.chars().skip(literal_offset).collect(),
                    output: tb.output.clone(),
                };
                drop(tb);
                if bash_evaluates_expansion(&snap, ev, ctx) {
                    return Err("dynamic-execution".to_string());
                }
            }
            return Ok(index);
        }
        if index as isize == colon && evaluation.is_none() {
            let next = src.at(index + 1);
            if ch == ':' && !next.is_some_and(|c| "-=?+".contains(c)) {
                evaluation = Some(BashEvaluation::Arithmetic);
            }
            if ch == '=' || (ch == ':' && next == Some('=')) {
                evaluation = Some(BashEvaluation::Deferred);
            }
            if evaluation.is_some() {
                let tb = text.borrow();
                word_offset = tb.word.chars().count();
                literal_offset = tb.literal.chars().count();
            }
        }
        if ch == '@' && parameter_prompt(src, index) {
            return Err("dynamic-execution".to_string());
        }
        if !quoted && ctx.dialect != Dialect::Bash && ch == '(' && index > start {
            return Err("dynamic-execution".to_string());
        }
        if quoted && ch == '\'' && index > 0 && src.at(index - 1) == Some('$') {
            let ansi = bash_ansi_quote(src, index, ctx.dialect, true)?;
            text.borrow_mut().literal.push_str(&ansi.value);
        }
        let subscript = index as isize == colon && ch == '[';
        let unit: Option<usize> = if subscript {
            Some(scan_bash_subscript(src, index + 1, depth, ctx, commands, None, None)?)
        } else if quoted && ch == '\'' {
            Some(scan_bash_span(src, index + 1, depth, ctx, commands, SpanKind::ParameterQuote, false, Some(text))?)
        } else if quoted && ch == '"' {
            Some(scan_bash_span(src, index + 1, depth, ctx, commands, SpanKind::Double, false, Some(text))?)
        } else {
            scan_bash_unit(
                src,
                index,
                depth,
                ctx,
                commands,
                if quoted { TextMode::Quoted } else { TextMode::Word },
                false,
                Some(text),
            )?
        };
        if quoted && unit.is_some() && src.starts_with(index, "$(") {
            let u = unit.unwrap();
            if src.slice(index, u + 1).contains('}') {
                return Err("command-substitution".to_string());
            }
        }
        if subscript
            || (index == name_start
                && src.starts_with(index, "${")
                && unit.is_some())
        {
            let u = unit.unwrap();
            colon = line_continuation_end(src, u + 1) as isize;
        }
        if let Some(u) = unit {
            index = u + 1;
        } else {
            bash_append(text, &ch.to_string());
            index += 1;
        }
    }
    Err("command-substitution".to_string())
}

fn variable_builtin_name_exact(name: &str) -> bool {
    match name {
        "functions" | "dis_functions" | "aliases" | "dis_aliases" | "galiases" | "dis_galiases"
        | "saliases" | "dis_saliases" | "options" | "commands" => true,
        _ => false,
    }
}

fn scan_bash_subscript(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    span: Option<SpanKind>,
    text: Option<&TextRef>,
) -> Result<usize, String> {
    let span = span.unwrap_or(SpanKind::Subscript);
    let local_text;
    let text_ref = match text {
        Some(t) => t,
        None => {
            local_text = new_text();
            &local_text
        }
    };
    let end = scan_bash_span(src, start, depth, ctx, commands, span, false, Some(text_ref))?;
    ctx.sink_bracket = true;
    if bash_evaluates_expansion(&text_ref.borrow(), BashEvaluation::Arithmetic, ctx) {
        return Err("dynamic-execution".to_string());
    }
    Ok(end)
}

fn scan_bash_conditional(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
) -> Result<usize, String> {
    let mut words: Vec<BashText> = Vec::new();
    let mut text = new_text();
    let mut word_started = false;
    let mut has_word = false;
    let mut paren_depth: i32 = 0;
    let mut pattern_paren_depth: i32 = 0;
    let flush_word = |words: &mut Vec<BashText>, text: &mut TextRef, has_word: &mut bool| {
        if !*has_word {
            return;
        }
        words.push(text.borrow().clone());
        *text = new_text();
        *has_word = false;
    };
    let mut index = start;
    while index < src.len() {
        ctx.remaining -= 1;
        if ctx.remaining < 0 {
            return Err("invalid-structure".to_string());
        }
        let ch = src.ch(index);
        if ch == '\\' && src.at(index + 1) == Some('\n') {
            index += 2;
            continue;
        }
        if !word_started {
            flush_word(&mut words, &mut text, &mut has_word);
        }
        if !word_started && ch == ']' {
            if src.starts_with(index, "]]") {
                if brace_close_ahead(src, index + 2) {
                    if paren_depth != 0 {
                        return Err("invalid-structure".to_string());
                    }
                    let mut evaluated = false;
                    for at in 0..words.len() {
                        let minus_v = at > 0 && words[at - 1].word == "-v";
                        let prev = if at > 0 { Some(words[at - 1].word.as_str()) } else { None };
                        let next = words.get(at + 1).map(|w| w.word.as_str());
                        let arith_ctx = (ctx.dialect != Dialect::Bash && prev == Some("-t"))
                            || prev.is_some_and(|p| BASH_ARITHMETIC_COMPARISONS.contains(&p))
                            || next.is_some_and(|n| BASH_ARITHMETIC_COMPARISONS.contains(&n));
                        if (minus_v && bash_evaluates_expansion(&words[at], BashEvaluation::Binding, ctx))
                            || (arith_ctx
                                && bash_evaluates_expansion(&words[at], BashEvaluation::Arithmetic, ctx))
                        {
                            evaluated = true;
                            break;
                        }
                    }
                    if evaluated {
                        return Err("dynamic-execution".to_string());
                    }
                    return Ok(index + 1);
                }
            }
        }
        if !word_started && ch == '#' {
            let Some(newline) = src.find_char('\n', index) else {
                return Err("invalid-structure".to_string());
            };
            index = newline + 1;
            continue;
        }
        if ch == ' ' || ch == '\t' || ch == '\n' {
            if pattern_paren_depth == 0 {
                word_started = false;
            }
            index += 1;
            continue;
        }
        if ch == ';' {
            return Err("invalid-structure".to_string());
        }
        if ch == '(' || ch == ')' {
            if ch == ')' && paren_depth == 0 {
                return Err("invalid-structure".to_string());
            }
            let in_pattern = pattern_paren_depth > 0
                || (ch == '('
                    && matches!(
                        words.last().map(|w| w.word.as_str()),
                        Some("=" | "==" | "!=" | "=~")
                    ));
            paren_depth += if ch == '(' { 1 } else { -1 };
            if in_pattern {
                pattern_paren_depth += if ch == '(' { 1 } else { -1 };
                word_started = true;
                has_word = true;
                bash_append(&text, &ch.to_string());
                index += 1;
                continue;
            }
            flush_word(&mut words, &mut text, &mut has_word);
            words.push(BashText { word: ch.to_string(), literal: String::new(), output: String::new() });
            word_started = false;
            index += 1;
            continue;
        }
        let unit = scan_bash_unit(src, index, depth, ctx, commands, TextMode::Word, true, Some(&text))?;
        if let Some(u) = unit {
            index = u + 1;
        }
        if unit.is_none() && pattern_paren_depth == 0 && "&|<>".contains(ch) {
            flush_word(&mut words, &mut text, &mut has_word);
            words.push(BashText { word: ch.to_string(), literal: String::new(), output: String::new() });
            word_started = false;
            index += 1;
            continue;
        }
        word_started = true;
        has_word = true;
        if unit.is_none() {
            bash_append(&text, &ch.to_string());
            index += 1;
        }
    }
    Err("invalid-structure".to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArrayMode {
    Array,
    Pattern,
}

fn scan_bash_array_or_pattern(
    src: &Source,
    start: usize,
    depth: usize,
    ctx: &mut BashContext,
    commands: &mut Vec<CmdRef>,
    mode: ArrayMode,
) -> Result<usize, String> {
    if depth > MAX_SUBSTITUTION_DEPTH {
        return Err("command-substitution".to_string());
    }
    let text: Option<TextRef> = if mode == ArrayMode::Array { Some(new_text()) } else { None };
    let mut word_started = false;
    let mut index = start + 1;
    while index < src.len() {
        ctx.remaining -= 1;
        if ctx.remaining < 0 {
            return Err("invalid-structure".to_string());
        }
        let ch = src.ch(index);
        if ch == '\\' && src.at(index + 1) == Some('\n') {
            index += 2;
            continue;
        }
        if let Some(t) = &text {
            if ch == ')' || ch == ' ' || ch == '\t' || ch == '\n' {
                bash_evaluates_expansion(&t.borrow(), BashEvaluation::Deferred, ctx);
                let mut tb = t.borrow_mut();
                tb.literal.clear();
                tb.output.clear();
            }
        }
        if ch == ')' {
            return Ok(index);
        }
        if mode == ArrayMode::Array && !word_started && ch == '#' {
            let Some(newline) = src.find_char('\n', index) else {
                return Err("command-substitution".to_string());
            };
            index = newline + 1;
            continue;
        }
        if ch == ' ' || ch == '\t' || (mode == ArrayMode::Array && ch == '\n') {
            word_started = false;
            index += 1;
            continue;
        }
        if mode == ArrayMode::Array
            && word_started
            && ch == '('
            && ctx.dialect == Dialect::Zsh
        {
            if let Some(len) = zsh_glob_qualifier(src, index) {
                let end = index + len;
                if let Some(t) = &text {
                    t.borrow_mut().literal.push_str(src.slice(index, end));
                }
                index = end;
                continue;
            }
        }
        if ch == '\n' || ch == ';' || ch == '&' || (mode == ArrayMode::Array && "|(".contains(ch)) {
            return Err("command-substitution".to_string());
        }
        word_started = true;
        let unit: Option<usize> = if mode == ArrayMode::Array && ch == '=' && src.at(index + 1) == Some('(') {
            Some(scan_bash_nested(src, index + 2, depth, ctx, commands, Close::Paren, None)?)
        } else if ch == '(' {
            Some(scan_bash_array_or_pattern(src, index, depth + 1, ctx, commands, mode)?)
        } else if ch == '[' {
            Some(scan_bash_subscript(src, index + 1, depth, ctx, commands, None, None)?)
        } else {
            scan_bash_unit(src, index, depth, ctx, commands, TextMode::Word, false, text.as_ref())?
        };
        if let Some(u) = unit {
            index = u + 1;
        } else {
            if let Some(t) = &text {
                t.borrow_mut().literal.push(ch);
            }
            index += 1;
        }
    }
    Err("command-substitution".to_string())
}

struct AnsiQuote {
    value: String,
    end: usize,
}

fn bash_ansi_quote(src: &Source, start: usize, dialect: Dialect, allow_unicode: bool) -> Result<AnsiQuote, String> {
    let mut value = String::new();
    let mut index = start + 1;
    while index < src.len() {
        let ch = src.ch(index);
        if ch == '\'' {
            return Ok(AnsiQuote { value, end: index });
        }
        if ch != '\\' {
            value.push(ch);
            index += 1;
            continue;
        }
        index += 1;
        let Some(escaped) = src.at(index) else {
            break;
        };
        if let Some(mapped) = ansi_escape(escaped) {
            value.push(mapped);
            index += 1;
            continue;
        }
        let mut digits = String::new();
        let mut is_octal = false;
        if escaped == 'x' {
            let mut j = index + 1;
            let mut count = 0;
            while j < src.len() && count < 2 && src.ch(j).is_ascii_hexdigit() {
                digits.push(src.ch(j));
                j += 1;
                count += 1;
            }
        } else if allow_unicode && escaped == 'u' {
            let mut j = index + 1;
            let mut count = 0;
            while j < src.len() && count < 4 && src.ch(j).is_ascii_hexdigit() {
                digits.push(src.ch(j));
                j += 1;
                count += 1;
            }
        } else if allow_unicode && escaped == 'U' {
            let mut j = index + 1;
            let mut count = 0;
            while j < src.len() && count < 8 && src.ch(j).is_ascii_hexdigit() {
                digits.push(src.ch(j));
                j += 1;
                count += 1;
            }
        } else if ('0'..='7').contains(&escaped) {
            is_octal = true;
            let mut j = index;
            let mut count = 0;
            while j < src.len() && count < 3 && ('0'..='7').contains(&src.ch(j)) {
                digits.push(src.ch(j));
                j += 1;
                count += 1;
            }
        }
        if !digits.is_empty() {
            let point = u32::from_str_radix(&digits, if is_octal { 8 } else { 16 }).unwrap_or(u32::MAX);
            if point == 0 || point > 0x10ffff || (0xd800..=0xdfff).contains(&point) {
                return Err("unsupported-escape".to_string());
            }
            let Some(ch) = char::from_u32(point) else {
                return Err("unsupported-escape".to_string());
            };
            value.push(ch);
            let digits_len = digits.chars().count();
            index = index + digits_len - if is_octal { 1 } else { 0 };
            index += 1;
            continue;
        }
        if dialect == Dialect::Posix
            || (dialect == Dialect::Bash && (escaped == 'c' || (!allow_unicode && matches!(escaped, 'u' | 'U'))))
            || (dialect == Dialect::Zsh && "CMxuU".contains(escaped))
        {
            return Err("unsupported-escape".to_string());
        }
        if dialect == Dialect::Bash {
            value.push('\\');
        }
        value.push(escaped);
        index += 1;
    }
    Err("unterminated-quote".to_string())
}

struct HeredocDelimiter {
    heredoc: BashHeredoc,
    end: usize,
}

fn bash_heredoc_delimiter(src: &Source, start: usize, tabs: bool, dialect: Dialect) -> Option<HeredocDelimiter> {
    let mut delimiter = String::new();
    let mut dash_delimiter: Option<String> = None;
    let mut quoted = false;
    let mut quote: Option<char> = None;
    let mut end = start;
    let mut started = false;
    let mut index = start;
    while index < src.len() {
        let ch = src.ch(index);
        if !started && (ch == ' ' || ch == '\t') {
            index += 1;
            continue;
        }
        if !started && ch == '#' {
            return None;
        }
        if quote.is_none() && " \t\n;&|()<>".contains(ch) {
            if started {
                return Some(HeredocDelimiter {
                    heredoc: BashHeredoc {
                        delimiter,
                        dash_delimiter,
                        quoted,
                        tabs,
                        binding: false,
                        owned: false,
                        command: None,
                        start: None,
                    },
                    end,
                });
            }
            return None;
        }
        if quote.is_none() && ch == '$' && src.at(index + 1) == Some('\\') && src.at(index + 2) == Some('\n') {
            return None;
        }
        if quote.is_none() && src.starts_with(index, "$'") {
            let Ok(literal) = bash_ansi_quote(src, index + 1, dialect, false) else {
                return None;
            };
            if Some(literal.end) != src.find_char('\'', index + 2) {
                return None;
            }
            let piece = src.slice(index + 2, literal.end);
            let base = dash_delimiter.clone().unwrap_or_else(|| delimiter.clone());
            dash_delimiter = Some(format!("{base}${piece}"));
            delimiter.push_str(&literal.value);
            quoted = true;
            started = true;
            index = literal.end;
            end = index;
            index += 1;
            continue;
        }
        if quote.is_none() && src.starts_with(index, "$\"") {
            return None;
        }
        if quote == Some(ch) {
            quote = None;
            end = index;
            index += 1;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            let next = src.at(index + 1)?;
            if next == '\n' {
                index += 2;
                continue;
            }
            if quote.is_none() || "$`\"\\".contains(next) {
                quoted = true;
                started = true;
                index += 1;
                let escaped = src.ch(index);
                if let Some(d) = &mut dash_delimiter {
                    d.push(escaped);
                }
                delimiter.push(escaped);
                end = index;
                index += 1;
                continue;
            }
        }
        if quote.is_none() && (ch == '\'' || ch == '"') {
            quote = Some(ch);
            quoted = true;
            started = true;
            end = index;
            index += 1;
            continue;
        }
        if let Some(d) = &mut dash_delimiter {
            d.push(ch);
        }
        delimiter.push(ch);
        started = true;
        end = index;
        index += 1;
    }
    if started && quote.is_none() {
        Some(HeredocDelimiter {
            heredoc: BashHeredoc {
                delimiter,
                dash_delimiter,
                quoted,
                tabs,
                binding: false,
                owned: false,
                command: None,
                start: None,
            },
            end,
        })
    } else {
        None
    }
}

struct HeredocBody {
    body_start: usize,
    body_end: usize,
    end: usize,
}

fn bash_heredoc(src: &Source, start: usize, delimiter: &BashHeredoc) -> Option<HeredocBody> {
    let body_start = start;
    let mut line_start = start;
    let mut line = String::new();
    let mut backslashes = 0usize;
    let mut seg_start = start;
    let mut index = start;
    loop {
        if index > src.len() {
            break;
        }
        if index < src.len() && src.ch(index) != '\n' {
            index += 1;
            continue;
        }
        let text_raw = src.slice(seg_start, index);
        let text: String = if delimiter.tabs && seg_start == line_start {
            text_raw.trim_start_matches('\t').to_string()
        } else {
            text_raw.to_string()
        };
        let tcs: Vec<char> = text.chars().collect();
        let mut run = 0usize;
        while run < tcs.len() && tcs[tcs.len() - 1 - run] == '\\' {
            run += 1;
        }
        backslashes = if run == tcs.len() { backslashes + run } else { run };
        let continued = !delimiter.quoted && backslashes % 2 == 1 && index < src.len();
        let max_len = delimiter
            .delimiter
            .chars()
            .count()
            .max(delimiter.dash_delimiter.as_ref().map(|d| d.chars().count()).unwrap_or(0));
        if line.chars().count() <= max_len {
            if continued {
                let without_last: String = tcs.iter().take(tcs.len().saturating_sub(1)).collect();
                line.push_str(&without_last);
            } else {
                line.push_str(&text);
            }
        }
        if continued {
            backslashes = backslashes.saturating_sub(1);
            seg_start = index + 1;
            index += 1;
            continue;
        }
        if let Some(dash) = &delimiter.dash_delimiter {
            if &line == dash {
                return Some(HeredocBody {
                    body_start,
                    body_end: line_start,
                    end: index,
                });
            }
        }
        if line == delimiter.delimiter {
            if seg_start > line_start && src.slice_from_contains(index + 1, &delimiter.delimiter) {
                return None;
            }
            return Some(HeredocBody {
                body_start,
                body_end: line_start,
                end: index,
            });
        }
        line.clear();
        backslashes = 0;
        seg_start = index + 1;
        line_start = seg_start;
        index += 1;
        if index > src.len() {
            break;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// PowerShell
// ---------------------------------------------------------------------------

fn powershell_escape(src: &Source, start: usize, line_continuation: bool, skipped: Option<&HashSet<usize>>) -> Option<(String, usize)> {
    let mut next = start + 1;
    while skipped.is_some_and(|s| s.contains(&next)) {
        next += 1;
    }
    let ch = src.at(next)?;
    if ch == '\r' || ch == '\n' {
        let crlf = line_continuation && ch == '\r' && src.at(next + 1) == Some('\n');
        let value = if crlf { "\r\n".to_string() } else { ch.to_string() };
        return Some((value, if crlf { next + 1 } else { next }));
    }
    if ch == 'u' && src.at(next + 1) == Some('{') {
        // u\{([0-9a-f]{1,6})\}
        let mut j = next + 2;
        let mut digits = String::new();
        while j < src.len() && digits.len() < 6 && src.ch(j).is_ascii_hexdigit() {
            digits.push(src.ch(j));
            j += 1;
        }
        if !digits.is_empty() && src.at(j) == Some('}') {
            let code = u32::from_str_radix(&digits, 16).ok()?;
            if code > 0x10ffff {
                return None;
            }
            let c = char::from_u32(code)?;
            return Some((c.to_string(), j));
        }
    }
    let value = match ch {
        '0' => '\0',
        'a' => '\u{07}',
        'b' => '\u{08}',
        'e' => '\u{1b}',
        'f' => '\u{0c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{0b}',
        other => other,
    };
    Some((value.to_string(), next))
}

fn powershell_braced_variable(src: &Source, start: usize, skipped: Option<&HashSet<usize>>) -> Option<usize> {
    let mut index = start + 2;
    while index < src.len() {
        if skipped.is_some_and(|s| s.contains(&index)) {
            index += 1;
            continue;
        }
        if src.ch(index) == '`' {
            let (_, end) = powershell_escape(src, index, false, skipped)?;
            index = end + 1;
            continue;
        }
        if src.ch(index) == '}' {
            return if index > start + 2 { Some(index) } else { None };
        }
        index += 1;
    }
    None
}

struct SubExpression {
    skipped: HashSet<usize>,
    raw_end: Option<usize>,
}

fn powershell_sub_expression(
    src: &Source,
    start: usize,
    here_string: bool,
    budget: &mut i64,
    skipped: Option<&HashSet<usize>>,
) -> Option<SubExpression> {
    let mut next_skipped: HashSet<usize> = skipped.cloned().unwrap_or_default();
    let mut depth = 1i32;
    let mut raw_end: Option<usize> = None;
    let mut index = start;
    while index < src.len() {
        *budget -= 1;
        if *budget < 0 {
            return None;
        }
        if next_skipped.contains(&index) {
            index += 1;
            continue;
        }
        let ch = src.ch(index);
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 && raw_end.is_none() {
                raw_end = Some(index);
            }
        } else if !here_string && (ch == '"' || ch == '`') {
            let mut next = index + 1;
            while next_skipped.contains(&next) {
                next += 1;
            }
            if src.at(next) == Some('"') {
                next_skipped.insert(index);
                index = next + 1;
                continue;
            }
        }
        index += 1;
    }
    Some(SubExpression { skipped: next_skipped, raw_end })
}

fn powershell_stop_parsing(src: &Source, start: usize, skipped: Option<&HashSet<usize>>) -> usize {
    let mut quoted = false;
    let mut index = start;
    while index < src.len() {
        if skipped.is_some_and(|s| s.contains(&index)) {
            index += 1;
            continue;
        }
        if src.ch(index) == '"' {
            quoted = !quoted;
        }
        let c = src.ch(index);
        if c == '\r'
            || c == '\n'
            || ((c == '|' || (c == '&' && src.at(index + 1) == Some('&'))) && !quoted)
        {
            return index;
        }
        index += 1;
    }
    src.len()
}

struct HereStringOk {
    commands: Vec<ScannedCommand>,
    source: String,
    end: usize,
}

fn powershell_here_string(
    src: &Source,
    start: usize,
    depth: usize,
    budget: &mut i64,
    skipped: Option<&HashSet<usize>>,
) -> Result<HereStringOk, String> {
    let Some(header_len) = powershell_here_header(src, start) else {
        return Err("unterminated-quote".to_string());
    };
    let quote = src.ch(start + 1);
    let body = start + header_len;
    let mut commands: Vec<ScannedCommand> = Vec::new();
    let mut line_start = true;
    let mut index = body;
    while index < src.len() {
        *budget -= 1;
        if *budget < 0 {
            return Err("invalid-structure".to_string());
        }
        if skipped.is_some_and(|s| s.contains(&index)) {
            index += 1;
            continue;
        }
        let ch = src.ch(index);
        if line_start && ch == quote && src.at(index + 1) == Some('@') {
            let end = if index > body && src.at(index - 1) == Some('\n') && src.at(index - 2) == Some('\r') {
                index - 2
            } else if index > body {
                index - 1
            } else {
                index
            };
            return Ok(HereStringOk {
                commands,
                source: src.slice(body, end).to_string(),
                end: index + 1,
            });
        }
        if quote == '"' {
            if ch == '`' {
                let Some((_, esc_end)) = powershell_escape(src, index, false, skipped) else {
                    return Err("unterminated-escape".to_string());
                };
                index = esc_end + 1;
                line_start = false;
                continue;
            }
            if ch == '$' && src.at(index + 1) == Some('{') {
                let Some(end) = powershell_braced_variable(src, index, skipped) else {
                    return Err("invalid-structure".to_string());
                };
                index = end + 1;
                line_start = false;
                continue;
            }
            if ch == '$' && src.at(index + 1) == Some('(') {
                let Some(sub) = powershell_sub_expression(src, index + 2, true, budget, skipped) else {
                    return Err("invalid-structure".to_string());
                };
                let result = scan_powershell_list(
                    src,
                    index + 2,
                    depth + 1,
                    budget,
                    Some(')'),
                    PsHash::False,
                    Some(&sub.skipped),
                )?;
                commands.extend(result.commands);
                let raw_end = sub.raw_end.unwrap_or(0);
                index = if sub.raw_end.is_some() && raw_end > result.end { raw_end } else { result.end };
                index += 1;
                line_start = false;
                continue;
            }
        }
        line_start = ch == '\r' || ch == '\n';
        index += 1;
    }
    Err("unterminated-quote".to_string())
}

fn powershell_here_header(src: &Source, start: usize) -> Option<usize> {
    if src.at(start) != Some('@') {
        return None;
    }
    let quote = src.at(start + 1)?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let mut i = start + 2;
    while let Some(c) = src.at(i) {
        if c != '\r' && c != '\n' && c.is_whitespace() {
            i += 1;
        } else {
            break;
        }
    }
    if src.at(i) == Some('\r') && src.at(i + 1) == Some('\n') {
        Some(i + 2 - start)
    } else if matches!(src.at(i), Some('\r' | '\n')) {
        Some(i + 1 - start)
    } else {
        None
    }
}

enum RedirectParse {
    NotRedirect,
    Redirect(String),
    Invalid,
}

fn powershell_redirect(src: &Source, index: usize) -> RedirectParse {
    let mut cursor = index;
    if src.at(cursor) == Some('*') {
        cursor += 1;
    } else {
        while src.at(cursor).is_some_and(|c| c.is_ascii_digit()) {
            cursor += 1;
        }
    }
    if src.at(cursor) != Some('>') {
        return RedirectParse::NotRedirect;
    }
    cursor += 1;
    if src.at(cursor) == Some('>') {
        cursor += 1;
    }
    if src.at(cursor) == Some('&') {
        cursor += 1;
        while src.at(cursor).is_some_and(|c| c.is_ascii_digit()) {
            cursor += 1;
        }
    }
    let redirect = src.slice(index, cursor);
    let cs: Vec<char> = redirect.chars().collect();
    let valid = (|| {
        let mut i = 0;
        if i < cs.len() && ((cs[i] >= '1' && cs[i] <= '6') || cs[i] == '*') {
            i += 1;
        }
        if i < cs.len() && cs[i] == '>' {
            i += 1;
            if i < cs.len() && cs[i] == '>' {
                i += 1;
            }
            if i == cs.len() {
                return true;
            }
        }
        // second alternative [2-6*]>&1
        let mut j = 0;
        if j < cs.len() && ((cs[j] >= '2' && cs[j] <= '6') || cs[j] == '*') {
            j += 1;
        } else {
            return false;
        }
        j == cs.len() - 3 && cs[j] == '>' && cs[j + 1] == '&' && cs[j + 2] == '1'
    })();
    if valid {
        RedirectParse::Redirect(redirect.to_string())
    } else {
        RedirectParse::Invalid
    }
}

fn ps_parameter_colon(word: &str) -> bool {
    let cs: Vec<char> = word.chars().collect();
    if cs.first() != Some(&'-') || cs.last() != Some(&':') || cs.len() < 3 {
        return false;
    }
    let second = cs[1];
    if !(is_unicode_letter(second) || second == '_' || second == '?') {
        return false;
    }
    for &c in &cs[2..cs.len() - 1] {
        if !(is_unicode_letter(c) || c.is_numeric() || c == '_' || c == '?' || c == '-') {
            return false;
        }
    }
    true
}

fn ps_merge_redirect(src: &Source, index: usize) -> bool {
    src.at(index).is_some_and(|c| c.is_ascii_digit())
        && src.at(index + 1) == Some('>')
        && src.at(index + 2) == Some('&')
}

fn ps_stop_parsing_re(src: &Source, index: usize) -> bool {
    if !src.starts_with(index, "--%") {
        return false;
    }
    match src.at(index + 3) {
        None => true,
        Some(c) => c.is_whitespace() || ";|&(){}".contains(c),
    }
}

fn ps_label(src: &Source, index: usize) -> Option<usize> {
    if src.at(index) != Some(':') {
        return None;
    }
    let first = src.at(index + 1)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut i = index + 2;
    while src.at(i).is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
        i += 1;
    }
    let mut j = i;
    while src.at(j).is_some_and(|c| c.is_whitespace()) {
        j += 1;
    }
    for kw in ["while", "for", "foreach", "do", "switch"] {
        if ps_starts_with_ignore_case(src, j, kw) {
            let after = j + kw.len();
            let ok = match src.at(after) {
                None => true,
                Some(c) => c.is_whitespace() || "&(),;{|}".contains(c),
            };
            if ok {
                return Some(i - index);
            }
        }
    }
    None
}

fn ps_starts_with_ignore_case(src: &Source, index: usize, text: &str) -> bool {
    let mut i = index;
    for tc in text.chars() {
        let Some(c) = src.at(i) else {
            return false;
        };
        if c.to_ascii_lowercase() != tc.to_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    true
}

fn ps_keyword(src: &Source, index: usize) -> Option<usize> {
    let mut i = index;
    while src.at(i).is_some_and(|c| c.is_ascii_alphabetic()) {
        i += 1;
    }
    if i == index {
        return None;
    }
    let ok = match src.at(i) {
        None => true,
        Some(c) => c.is_whitespace() || "&(),;{|}".contains(c),
    };
    if ok { Some(i - index) } else { None }
}

fn ps_foreach(src: &Source, index: usize) -> bool {
    if !ps_starts_with_ignore_case(src, index, "foreach") {
        return false;
    }
    let mut i = index + 7;
    while src.at(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    src.at(i) == Some('(')
}

fn ps_param(src: &Source, index: usize) -> bool {
    if !ps_starts_with_ignore_case(src, index, "param") {
        return false;
    }
    let mut i = index + 5;
    while src.at(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    src.at(i) == Some('(')
}

fn ps_in(src: &Source, index: usize) -> bool {
    if !ps_starts_with_ignore_case(src, index, "in") {
        return false;
    }
    match src.at(index + 2) {
        None => true,
        Some(c) => c.is_whitespace() || "&(),;{|}".contains(c),
    }
}

fn ps_at_opener(src: &Source, index: usize) -> bool {
    match src.at(index) {
        Some(c) => "({'\"".contains(c) || is_unicode_wordish(c) || c == '?',
        None => false,
    }
}

fn ps_indexable_var(src: &Source, index: usize) -> bool {
    if src.at(index) == Some(':') {
        let mut j = index + 1;
        let first = src.at(j);
        if !first.is_some_and(|c| is_unicode_wordish(c) || c == '?') {
            return false;
        }
        j += 1;
        while src.at(j).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
            j += 1;
        }
        return true;
    }
    let first = src.at(index);
    if !first.is_some_and(|c| is_unicode_letter(c) || c.is_numeric() || c == '_') {
        return false;
    }
    let mut j = index + 1;
    while src.at(j).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
        j += 1;
    }
    true
}

fn ps_expression_start(src: &Source, index: usize) -> bool {
    // Port of POWERSHELL_EXPRESSION_RE (sticky, case-insensitive).
    let i = index;
    // Alternative A: !* (++|--|+|-)? $...
    let mut j = i;
    while src.at(j) == Some('!') {
        j += 1;
    }
    if src.starts_with(j, "++") || src.starts_with(j, "--") {
        j += 2;
    } else if matches!(src.at(j), Some('+' | '-')) {
        j += 1;
    }
    if src.at(j) == Some('$') {
        let after = j + 1;
        match src.at(after) {
            Some('{') => return true,
            Some('?' | '$' | '^') => {
                return match src.at(after + 1) {
                    None => true,
                    Some(c) => c.is_whitespace() || ";|&(){},#>".contains(c),
                };
            }
            Some(':') => {
                let mut k = after + 1;
                if src.at(k).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
                    k += 1;
                    while src.at(k).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
                        k += 1;
                    }
                    return true;
                }
            }
            Some(c) if is_unicode_letter(c) || c.is_numeric() || c == '_' => {
                let mut k = after + 1;
                while src.at(k).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
                    k += 1;
                }
                if src.at(k) == Some(':') {
                    let mut m = k + 1;
                    if src.at(m).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
                        while src.at(m).is_some_and(|c| is_unicode_wordish(c) || c == '?') {
                            m += 1;
                        }
                        return true;
                    }
                }
                return true;
            }
            _ => {}
        }
    }
    // B: ! not followed by unicode letter/Nl/_.digit
    if src.at(i) == Some('!') {
        let next = src.at(i + 1);
        if !next.is_some_and(|c| is_unicode_wordish(c) || c == '.') {
            return true;
        }
    }
    // C: + not followed by =letter/Nl/_.digit
    if src.at(i) == Some('+') {
        let next = src.at(i + 1);
        if !next.is_some_and(|c| c == '=' || is_unicode_wordish(c) || c == '.') {
            return true;
        }
    }
    // D: -- not followed by =
    if src.starts_with(i, "--") && src.at(i + 2) != Some('=') {
        return true;
    }
    // E: - not followed by =letter/number/_/?/.
    if src.at(i) == Some('-') {
        let next = src.at(i + 1);
        if !next.is_some_and(|c| c == '=' || is_unicode_wordish(c) || c == '?' || c == '.') {
            return true;
        }
    }
    // F: , not followed only by whitespace to end
    if src.at(i) == Some(',') {
        let mut j2 = i + 1;
        while src.at(j2).is_some_and(|c| c.is_whitespace()) {
            j2 += 1;
        }
        if j2 < src.len() {
            return true;
        }
    }
    // G: number with optional bangs/sign and suffix
    let mut j = i;
    while src.at(j) == Some('!') {
        j += 1;
    }
    if matches!(src.at(j), Some('+' | '-')) {
        j += 1;
    }
    let mut num_ok = false;
    if src.starts_with(j, "0x") || src.starts_with(j, "0X") {
        let mut k = j + 2;
        let start_digits = k;
        while src.at(k).is_some_and(|c| c.is_ascii_hexdigit()) {
            k += 1;
        }
        if k > start_digits {
            j = k;
            num_ok = true;
        }
    } else if src.starts_with(j, "0b") || src.starts_with(j, "0B") {
        let mut k = j + 2;
        let start_digits = k;
        while matches!(src.at(k), Some('0' | '1')) {
            k += 1;
        }
        if k > start_digits {
            j = k;
            num_ok = true;
        }
    } else if src.at(j).is_some_and(|c| c.is_ascii_digit()) {
        let mut k = j;
        while src.at(k).is_some_and(|c| c.is_ascii_digit()) {
            k += 1;
        }
        if src.at(k) == Some('.') && src.at(k + 1) != Some('.') {
            k += 1;
            while src.at(k).is_some_and(|c| c.is_ascii_digit()) {
                k += 1;
            }
        }
        if matches!(src.at(k), Some('e' | 'E')) {
            let mut e = k + 1;
            if matches!(src.at(e), Some('+' | '-')) {
                e += 1;
            }
            let ds = e;
            while src.at(e).is_some_and(|c| c.is_ascii_digit()) {
                e += 1;
            }
            if e > ds {
                k = e;
            }
        }
        j = k;
        num_ok = true;
    } else if src.at(j) == Some('.') && src.at(j + 1).is_some_and(|c| c.is_ascii_digit()) {
        let mut k = j + 1;
        while src.at(k).is_some_and(|c| c.is_ascii_digit()) {
            k += 1;
        }
        if matches!(src.at(k), Some('e' | 'E')) {
            let mut e = k + 1;
            if matches!(src.at(e), Some('+' | '-')) {
                e += 1;
            }
            let ds = e;
            while src.at(e).is_some_and(|c| c.is_ascii_digit()) {
                e += 1;
            }
            if e > ds {
                k = e;
            }
        }
        j = k;
        num_ok = true;
    }
    if num_ok {
        let n = src.at(j);
        let suffix1 = matches!(n, Some('d' | 'D' | 'l' | 'L' | 'n' | 'N' | 's' | 'S' | 'y' | 'Y'));
        let suffix_u = matches!(n, Some('u' | 'U'))
            && matches!(src.at(j + 1), None | Some('s' | 'S' | 'y' | 'Y' | 'l' | 'L'));
        if suffix_u {
            j += 2;
        } else if suffix1 {
            j += 1;
        }
        if src.at(j).is_some_and(|c| matches!(c.to_ascii_lowercase(), 'k' | 'm' | 'g' | 't' | 'p'))
            && matches!(src.at(j + 1), Some('b' | 'B'))
        {
            j += 2;
        }
        let ok = match src.at(j) {
            None => true,
            Some(c) => c.is_whitespace() || "!#%&()*+,-/.;<=>]|{}".contains(c),
        };
        if ok {
            return true;
        }
    }
    // H: -(not|bnot|join|[ic]?split) not followed by letter
    if src.at(i) == Some('-') {
        for kw in ["bnot", "not", "join", "split", "isplit", "csplit"] {
            if ps_starts_with_ignore_case(src, i + 1, kw) {
                let next = src.at(i + 1 + kw.len());
                if !next.is_some_and(is_unicode_letter) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PsHash {
    False,
    True,
    Clause,
    Switch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PsClause {
    Member,
    Block,
    If,
    Try,
    Clause,
    Switch,
    Paren,
    Do,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PsAfter {
    Do,
    If,
    Try,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PsIndexable {
    False,
    Variable,
    Closed,
    Member,
}

struct PsState<'a> {
    src: &'a Source,
    depth: usize,
    budget: &'a mut i64,
    skipped: Option<&'a HashSet<usize>>,
    commands: Vec<ScannedCommand>,
    nested_commands: Vec<ScannedCommand>,
    words: Vec<String>,
    raw_words: Vec<String>,
    word_ends: Vec<usize>,
    segment: usize,
    word: String,
    started: bool,
    word_start: usize,
    quote: Option<char>,
    standalone: bool,
    expression: bool,
    clause: Option<PsClause>,
    after: Option<PsAfter>,
    indexable: PsIndexable,
    member_chain_start: Option<usize>,
    has_member_access: bool,
    has_file_redirect: bool,
    stop_parsing: bool,
    command_end: usize,
    statement_head: bool,
    invalid: bool,
    redirect_target: bool,
    dangling: bool,
    invocation: bool,
    initial_expression: bool,
    initial_clause: Option<PsClause>,
}

impl<'a> PsState<'a> {
    fn previous_word(&self) -> String {
        if self.started {
            self.word.clone()
        } else {
            self.words.last().cloned().unwrap_or_default()
        }
    }
    fn after_member_operator(&self) -> bool {
        self.indexable == PsIndexable::Member
            && self
                .previous_word()
                .chars()
                .last()
                .is_some_and(|c| c == '.' || c == ':')
    }
    fn reset_member(&mut self) {
        self.indexable = PsIndexable::False;
        self.member_chain_start = None;
        self.has_member_access = false;
    }
    fn finish_word(&mut self, end: usize) {
        if !self.started {
            return;
        }
        let src = self.src;
        if self.word == "--%"
            && !self.words.is_empty()
            && !self.expression
            && self.clause.is_none()
            && !self.redirect_target
            && !matches!(src.at(self.word_start), Some('\'' | '"'))
            && !self.raw_words.last().is_some_and(|w| w.ends_with(','))
            && !self.raw_words.last().is_some_and(|w| ps_parameter_colon(w))
        {
            self.stop_parsing = true;
        }
        if !self.redirect_target {
            if self.words.is_empty() && !self.invocation {
                self.segment = self.word_start;
            }
            self.words.push(self.word.clone());
            self.raw_words.push(src.slice(self.word_start, end).to_string());
            self.word_ends.push(end);
            self.dangling = false;
        }
        self.command_end = end;
        self.redirect_target = false;
        self.word.clear();
        self.started = false;
    }
    fn finish_command(&mut self, end: usize, required: bool) {
        self.finish_word(end);
        let composite = self.words.clone();
        let should_push = !composite.is_empty() && ((!self.expression && self.clause.is_none()) || self.has_file_redirect);
        if should_push {
            let resource = self.src.slice(self.segment, self.command_end).trim_end().to_string();
            let word_ends: Vec<usize> = self.word_ends.iter().map(|v| v.saturating_sub(self.segment)).collect();
            self.commands.push(ScannedCommand {
                resource,
                words: self.words.clone(),
                raw_words: self.raw_words.clone(),
                word_ends: Some(word_ends),
                statement_head: self.statement_head
                    && !self.invocation
                    && !self.expression
                    && self.clause.is_none(),
                ..Default::default()
            });
        } else if (!self.expression && self.clause.is_none() && self.invocation)
            || (required && self.words.is_empty() && self.nested_commands.is_empty())
            || self.clause.is_some_and(|c| c != PsClause::Member)
        {
            self.invalid = true;
        }
        if self.redirect_target {
            self.invalid = true;
        }
        let nested = std::mem::take(&mut self.nested_commands);
        self.commands.extend(nested);
        self.words.clear();
        self.raw_words.clear();
        self.word_ends.clear();
        self.redirect_target = false;
        self.has_file_redirect = false;
        self.invocation = false;
        self.expression = self.initial_expression;
        self.clause = self.initial_clause;
        self.after = None;
        self.reset_member();
        self.stop_parsing = false;
    }
}

fn ps_word_for_hash_close(word: &str) -> bool {
    let cs: Vec<char> = word.chars().collect();
    if cs.is_empty() {
        return false;
    }
    if !(is_unicode_letter(cs[0]) || cs[0] == '_') {
        return false;
    }
    cs[1..]
        .iter()
        .all(|&c| is_unicode_letter(c) || c.is_numeric() || matches!(c, '_' | '.' | '#' | '+' | '`' | '\\'))
}

struct PsListResult {
    commands: Vec<ScannedCommand>,
    end: usize,
}

fn scan_powershell_list(
    src: &Source,
    start: usize,
    depth: usize,
    budget: &mut i64,
    close: Option<char>,
    hash: PsHash,
    skipped: Option<&HashSet<usize>>,
) -> Result<PsListResult, String> {
    if depth >= MAX_SUBSTITUTION_DEPTH || *budget < 0 {
        return Err("invalid-structure".to_string());
    }
    let initial_expression = matches!(hash, PsHash::True | PsHash::Clause);
    let initial_clause = if matches!(hash, PsHash::Clause | PsHash::Switch) {
        Some(PsClause::Member)
    } else {
        None
    };
    let mut state = PsState {
        src,
        depth,
        budget,
        skipped,
        commands: Vec::new(),
        nested_commands: Vec::new(),
        words: Vec::new(),
        raw_words: Vec::new(),
        word_ends: Vec::new(),
        segment: start,
        word: String::new(),
        started: false,
        word_start: start,
        quote: None,
        standalone: false,
        expression: initial_expression,
        clause: initial_clause,
        after: None,
        indexable: PsIndexable::False,
        member_chain_start: None,
        has_member_access: false,
        has_file_redirect: false,
        stop_parsing: false,
        command_end: start,
        statement_head: true,
        invalid: false,
        redirect_target: false,
        dangling: false,
        invocation: false,
        initial_expression,
        initial_clause,
    };

    let mut index = start;
    while index < src.len() {
        *state.budget -= 1;
        if *state.budget < 0 {
            return Err("invalid-structure".to_string());
        }
        if state.skipped.is_some_and(|s| s.contains(&index)) {
            index += 1;
            continue;
        }
        let ch = src.ch(index);
        let in_expression = state.expression && !state.redirect_target;
        let at_boundary = !state.started || (!in_expression && state.word.ends_with(','));
        if !state.started {
            state.word_start = index;
        }
        if state.stop_parsing {
            let stop = powershell_stop_parsing(src, index, state.skipped);
            let raw = src.slice(index, stop);
            let text = raw.trim().to_string();
            if !text.is_empty() {
                let lead = raw.chars().position(|c| !c.is_whitespace()).unwrap_or(0);
                state.word_start = index + lead;
                state.word = text;
                state.started = true;
                let end = state.word_start + state.word.chars().count();
                state.finish_word(end);
            }
            state.stop_parsing = false;
            index = stop;
            continue;
        }
        if let Some(q) = state.quote {
            let mut next_quote = index + 1;
            while state.skipped.is_some_and(|s| s.contains(&next_quote)) {
                next_quote += 1;
            }
            if ch == q && src.at(next_quote) == Some(q) {
                state.word.push(q);
                index = next_quote + 1;
                continue;
            } else if ch == q {
                state.quote = None;
                if state.standalone {
                    state.finish_word(index + 1);
                    state.indexable = PsIndexable::Closed;
                }
                index += 1;
                continue;
            } else if q == '"' && ch == '`' {
                let Some((value, end)) = powershell_escape(src, index, false, state.skipped) else {
                    return Err("unterminated-escape".to_string());
                };
                state.word.push_str(&value);
                index = end + 1;
                continue;
            } else if q == '"' && ch == '$' && src.at(index + 1) == Some('{') {
                let Some(end) = powershell_braced_variable(src, index, state.skipped) else {
                    return Err("invalid-structure".to_string());
                };
                state.word.push_str(src.slice(index, end + 1));
                index = end + 1;
                continue;
            } else if q == '"' && ch == '$' && src.at(index + 1) == Some('(') {
                let Some(sub) = powershell_sub_expression(src, index + 2, false, state.budget, state.skipped)
                else {
                    return Err("invalid-structure".to_string());
                };
                let result = scan_powershell_list(
                    src,
                    index + 2,
                    state.depth + 1,
                    state.budget,
                    Some(')'),
                    PsHash::False,
                    Some(&sub.skipped),
                )?;
                state.nested_commands.extend(result.commands);
                let end = match sub.raw_end {
                    Some(r) if r > result.end => r,
                    _ => result.end,
                };
                state.word.push_str(src.slice(index, end + 1));
                index = end + 1;
                continue;
            } else {
                state.word.push(ch);
                index += 1;
                continue;
            }
        }
        if ch == '\'' || ch == '"' {
            if !state.started && state.words.is_empty() && !state.invocation {
                state.expression = true;
            }
            state.quote = Some(ch);
            let dynamic_member = state.after_member_operator();
            state.standalone = at_boundary || (state.expression && !state.redirect_target) || dynamic_member;
            if dynamic_member {
                state.has_member_access = true;
            } else if state.standalone {
                state.member_chain_start = Some(index);
                state.has_member_access = false;
            } else {
                state.reset_member();
            }
            state.started = true;
            index += 1;
            continue;
        }
        if ch == '`' {
            let Some((value, end)) = powershell_escape(
                src,
                index,
                at_boundary || in_expression,
                state.skipped,
            ) else {
                return Err("unterminated-escape".to_string());
            };
            let raw_space = src.at(index + 1).is_some_and(|c| c.is_whitespace());
            if (in_expression || at_boundary) && state.started && raw_space {
                state.finish_word(index);
            } else if !at_boundary || !raw_space {
                state.started = true;
                let value_word = value.chars().next().is_some_and(is_unicode_wordish);
                if !(state.indexable == PsIndexable::Member && value_word) {
                    state.reset_member();
                }
                state.word.push_str(&value);
            }
            index = end + 1;
            continue;
        }
        if !state.started
            && !state.words.is_empty()
            && !state.expression
            && state.clause.is_none()
            && !state.redirect_target
            && ps_stop_parsing_re(src, index)
        {
            state.word = "--%".to_string();
            state.started = true;
            state.finish_word(index + 3);
            index += 3;
            continue;
        }
        if ch == '<'
            && src.at(index + 1) == Some('#')
            && (at_boundary || in_expression || state.indexable == PsIndexable::Member)
        {
            let member_operator = state.after_member_operator();
            if state.started {
                state.finish_word(index);
            }
            let Some(end) = src.find_sub("#>", index + 2) else {
                return Err("invalid-structure".to_string());
            };
            if !member_operator {
                state.reset_member();
            }
            index = end + 2;
            continue;
        }
        let word_hash_ok = ps_word_for_hash_close(&state.word);
        if ch == '#'
            && (at_boundary
                || state.indexable == PsIndexable::Member
                || (in_expression && !(close == Some(']') && word_hash_ok)))
        {
            let prev = state.previous_word();
            let member_operator = state.after_member_operator();
            if state.clause.is_some_and(|c| c != PsClause::Member)
                || prev.ends_with(',')
                || member_operator
            {
                state.finish_word(index);
            } else if !state.words.is_empty() || state.started || state.invocation {
                state.finish_command(index, false);
            }
            state.statement_head = !state.dangling;
            let endings: Vec<usize> = [src.find_char('\n', index), src.find_char('\r', index)]
                .into_iter()
                .flatten()
                .collect();
            let newline = endings.into_iter().min();
            let Some(newline) = newline else {
                index = src.len();
                break;
            };
            let next_index = if src.ch(newline) == '\r' && src.at(newline + 1) == Some('\n') {
                newline + 2
            } else {
                newline + 1
            };
            index = next_index;
            continue;
        }
        if in_expression && state.started && (ch == '>' || (ch == '*' && src.at(index + 1) == Some('>'))) {
            state.finish_word(index);
        }
        let maybe_redirect = !state.started
            && (ch == '>'
                || ch == '*'
                || (ch.is_ascii_digit()
                    && (!state.words.is_empty() || ps_merge_redirect(src, index))));
        if maybe_redirect {
            match powershell_redirect(src, index) {
                RedirectParse::Invalid => return Err("invalid-redirect".to_string()),
                RedirectParse::Redirect(redirect) => {
                    if state.redirect_target
                        || state.words.is_empty()
                        || state.clause.is_some_and(|c| c != PsClause::Member)
                    {
                        return Err("invalid-redirect".to_string());
                    }
                    state.redirect_target = !redirect.contains('&');
                    if state.redirect_target {
                        state.has_file_redirect = true;
                    }
                    state.reset_member();
                    index += redirect.chars().count();
                    state.command_end = index;
                    continue;
                }
                RedirectParse::NotRedirect => {}
            }
        }
        if !state.started
            && state.words.is_empty()
            && !state.invocation
            && !state.expression
            && state.clause.is_none()
            && ch == ':'
        {
            if let Some(len) = ps_label(src, index) {
                index += len;
                continue;
            }
        }
        if !state.started && !state.invocation && state.clause.is_none() && ch.is_ascii_alphabetic() {
            let words_ok = if state.words.is_empty() {
                !state.expression
            } else {
                state.words.iter().all(|w| w.starts_with('['))
            };
            if words_ok {
                if let Some(key_len) = ps_keyword(src, index) {
                    let keyword = src.slice(index, index + key_len).to_ascii_lowercase();
                    let matched = if !state.words.is_empty() {
                        (keyword == "param" && ps_param(src, index))
                            || keyword == "class"
                            || keyword == "enum"
                    } else {
                        (keyword == "param" && ps_param(src, index))
                            || (keyword == "foreach" && ps_foreach(src, index))
                            || (keyword == "until" && state.after == Some(PsAfter::Do))
                            || ((keyword == "else" || keyword == "elseif") && state.after == Some(PsAfter::If))
                            || ((keyword == "catch" || keyword == "finally") && state.after == Some(PsAfter::Try))
                            || matches!(
                                keyword.as_str(),
                                "if" | "for" | "while" | "do" | "switch" | "function" | "filter" | "workflow"
                                    | "parallel" | "sequence" | "configuration" | "try" | "begin" | "process"
                                    | "end" | "clean" | "trap" | "class" | "enum" | "data" | "dynamicparam"
                                    | "using" | "break" | "continue"
                            )
                    };
                    if matched {
                        state.expression = matches!(keyword.as_str(), "class" | "enum" | "break" | "continue");
                        state.clause = Some(if matches!(keyword.as_str(), "using" | "break" | "continue") {
                            PsClause::Member
                        } else if keyword == "param"
                            || keyword == "until"
                            || (keyword == "while" && state.after == Some(PsAfter::Do))
                        {
                            PsClause::Paren
                        } else if keyword == "do" {
                            PsClause::Do
                        } else if keyword == "if" || keyword == "elseif" {
                            PsClause::If
                        } else if keyword == "try" || keyword == "catch" {
                            PsClause::Try
                        } else if keyword == "switch" {
                            PsClause::Switch
                        } else if keyword == "class" || keyword == "enum" {
                            PsClause::Clause
                        } else {
                            PsClause::Block
                        });
                        state.after = None;
                        index += key_len;
                        continue;
                    }
                    if state.words.is_empty()
                        && matches!(keyword.as_str(), "return" | "throw" | "exit")
                    {
                        state.after = None;
                        index += key_len;
                        continue;
                    }
                }
            }
        }
        let assign = in_expression
            && state.clause.is_none()
            && (ch == '=' || (matches!(ch, '-' | '+' | '*' | '/' | '%') && src.at(index + 1) == Some('=')));
        let in_in = in_expression && close == Some(')') && !state.started && ps_in(src, index);
        if assign || in_in {
            if assign {
                state.finish_word(index);
            }
            state.words.clear();
            state.raw_words.clear();
            state.word_ends.clear();
            state.expression = false;
            state.has_file_redirect = false;
            state.reset_member();
            if !assign || ch != '=' {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if at_boundary && ch == '@' && !ps_at_opener(src, index + 1) {
            return Err("invalid-structure".to_string());
        }
        if at_boundary && ch == '@' && matches!(src.at(index + 1), Some('\'' | '"')) {
            if state.started {
                state.finish_word(index);
            }
            state.word_start = index;
            let literal = powershell_here_string(src, index, state.depth, state.budget, state.skipped)?;
            if state.words.is_empty() && !state.invocation {
                state.expression = true;
            }
            state.nested_commands.extend(literal.commands);
            state.word = literal.source;
            state.started = true;
            let lit_end = literal.end;
            state.finish_word(lit_end + 1);
            state.member_chain_start = Some(state.word_start);
            state.has_member_access = false;
            state.indexable = PsIndexable::Closed;
            index = lit_end + 1;
            continue;
        }
        if ch == '$' && src.at(index + 1) == Some('{') {
            let Some(end) = powershell_braced_variable(src, index, state.skipped) else {
                return Err("invalid-structure".to_string());
            };
            if !state.started
                && state.words.is_empty()
                && !state.invocation
                && hash != PsHash::Switch
            {
                state.expression = true;
            }
            let dynamic_member = state.after_member_operator();
            if dynamic_member {
                state.indexable = PsIndexable::Closed;
                state.has_member_access = true;
            } else if at_boundary {
                state.member_chain_start = Some(index);
                state.has_member_access = false;
                state.indexable = PsIndexable::Closed;
            } else {
                state.reset_member();
            }
            state.word.push_str(src.slice(index, end + 1));
            state.started = true;
            index = end + 1;
            if state.expression && !state.redirect_target && src.at(index) != Some('[') {
                state.finish_word(index);
            }
            continue;
        }
        let opener: Option<usize> = if (ch == '$' || (at_boundary && ch == '@'))
            && src.at(index + 1) == Some('(')
        {
            Some(index + 1)
        } else if at_boundary && ch == '@' && src.at(index + 1) == Some('{') {
            Some(index + 1)
        } else if ch == '('
            || ch == '{'
            || (ch == '['
                && (in_expression
                    || state.indexable != PsIndexable::False
                    || (!state.started
                        && !state.invocation
                        && (state.words.is_empty()
                            || state.clause == Some(PsClause::Block)
                            || state.clause == Some(PsClause::Try)))))
        {
            Some(index)
        } else {
            None
        };
        if let Some(opener) = opener {
            let token_index = index;
            let open_char = src.ch(opener);
            let dynamic_member_opener = state.after_member_operator();
            let prior_indexable = state.indexable != PsIndexable::False;
            let is_method_call = ch == '('
                && opener == token_index
                && state.member_chain_start.is_some()
                && ((state.indexable == PsIndexable::Member
                    && state.started
                    && !state.word.ends_with('.')
                    && !state.word.ends_with(':'))
                    || (state.indexable == PsIndexable::Closed
                        && !state.started
                        && state.has_member_access));
            let standalone_block =
                at_boundary || in_expression || ch == '(' || open_char == '{';
            let block_close = if open_char == '(' {
                ')'
            } else if open_char == '[' {
                ']'
            } else {
                '}'
            };
            let block_hash = if open_char == '[' {
                PsHash::True
            } else if ch == '@' && open_char == '{' {
                PsHash::True
            } else if state.clause == Some(PsClause::Switch) && open_char == '{' {
                PsHash::Switch
            } else if state.clause == Some(PsClause::Clause) && open_char == '{' {
                PsHash::Clause
            } else if close == Some(']') && ch == '(' && state.started {
                PsHash::Clause
            } else {
                PsHash::False
            };
            if state.started && (ch == '{' || ch == '(' || (ch == '@' && at_boundary)) {
                state.finish_word(index);
                if state.stop_parsing {
                    continue;
                }
                state.word_start = index;
            }
            if !state.started && state.words.is_empty() && !state.invocation {
                state.expression = true;
            }
            let result = scan_powershell_list(
                src,
                opener + 1,
                state.depth + 1,
                state.budget,
                Some(block_close),
                block_hash,
                state.skipped,
            )?;
            state.nested_commands.extend(result.commands);
            state.started = true;
            let piece = src.slice(index, result.end + 1).to_string();
            state.word.push_str(&piece);
            index = result.end + 1;
            if is_method_call && state.member_chain_start.is_some() {
                state.finish_word(index);
                let mc = state.member_chain_start.unwrap();
                let call_resource = src.slice(mc, index).to_string();
                let head = src.slice(mc, opener).to_string();
                let args = src.slice(opener, index).to_string();
                let head_len = head.chars().count();
                let call_len = call_resource.chars().count();
                state.nested_commands.push(ScannedCommand {
                    resource: call_resource,
                    words: vec![head.clone(), args.clone()],
                    raw_words: vec![head, args],
                    word_ends: Some(vec![head_len, call_len]),
                    ..Default::default()
                });
                state.indexable = PsIndexable::Closed;
                state.has_member_access = false;
            } else if open_char == '[' {
                state.indexable = PsIndexable::Closed;
                if !prior_indexable {
                    state.member_chain_start = Some(token_index);
                }
                if src.at(index) != Some('[') {
                    state.finish_word(index);
                }
            } else if standalone_block {
                state.finish_word(index);
                state.indexable = PsIndexable::Closed;
                if !dynamic_member_opener {
                    state.member_chain_start = Some(token_index);
                }
                state.has_member_access = dynamic_member_opener;
            }
            if (state.clause == Some(PsClause::Paren) && ch == '(')
                || (state.clause.is_some()
                    && state.clause != Some(PsClause::Paren)
                    && ch == '{')
            {
                let completed = match state.clause {
                    Some(PsClause::Do) => Some(PsAfter::Do),
                    Some(PsClause::If) => Some(PsAfter::If),
                    Some(PsClause::Try) => Some(PsAfter::Try),
                    _ => None,
                };
                state.clause = Some(PsClause::Member);
                state.finish_command(index, false);
                state.after = completed;
            }
            continue;
        }
        if close == Some(ch) {
            break;
        }
        if ch == '}' || ch == ')' || (ch == ']' && in_expression) {
            return Err("invalid-structure".to_string());
        }
        if !state.started
            && state.words.is_empty()
            && ((ch == '&' && src.at(index + 1) != Some('&'))
                || (ch == '.'
                    && match src.at(index + 1) {
                        None => true,
                        Some(c) => c.is_whitespace() || "\"'$(),;{|}&".contains(c),
                    }))
        {
            if state.invocation {
                return Err("invalid-structure".to_string());
            }
            state.segment = index;
            state.invocation = true;
            state.after = None;
            index += 1;
            continue;
        }
        if ch.is_whitespace() && ch != '\n' && ch != '\r' {
            let member_operator = state.after_member_operator();
            state.finish_word(index);
            if !member_operator {
                state.reset_member();
            }
            index += 1;
            continue;
        }
        let next = src.at(index + 1);
        let separator: Option<&str> = if ch == '\r' && next == Some('\n') {
            Some("\r\n")
        } else if (ch == '&' && next == Some('&')) || (ch == '|' && next == Some('|')) {
            Some(if ch == '&' { "&&" } else { "||" })
        } else if ch == ';' || ch == '|' || ch == '&' || ch == '\n' || ch == '\r' {
            Some(match ch {
                ';' => ";",
                '|' => "|",
                '&' => "&",
                '\n' => "\n",
                _ => "\r",
            })
        } else {
            None
        };
        if let Some(sep) = separator {
            if close == Some(']')
                && (sep == ";" || sep == "|" || sep == "||" || sep == "&&" || sep == "&")
            {
                return Err("invalid-structure".to_string());
            }
            if sep == "\n" || sep == "\r" || sep == "\r\n" {
                let prev = state.previous_word();
                let member_operator = state.after_member_operator();
                if state.clause.is_some_and(|c| c != PsClause::Member)
                    || prev.ends_with(',')
                    || member_operator
                {
                    state.finish_word(index);
                    index += sep.chars().count();
                    if !member_operator {
                        state.reset_member();
                    }
                    continue;
                }
                if !state.started && state.words.is_empty() && !state.invocation {
                    index += sep.chars().count();
                    state.reset_member();
                    continue;
                }
            }
            let required = state.dangling || !matches!(sep, ";" | "\n" | "\r" | "\r\n");
            state.finish_command(index, required);
            state.dangling = !matches!(sep, ";" | "&" | "\n" | "\r" | "\r\n");
            state.statement_head = !state.dangling;
            index += sep.chars().count();
            continue;
        }
        if !state.started
            && state.words.is_empty()
            && !state.invocation
            && hash != PsHash::Switch
            && ps_expression_start(src, index)
        {
            state.expression = true;
        }
        if (at_boundary || state.after_member_operator()) && ch == '$' {
            if ps_indexable_var(src, index + 1) {
                if state.after_member_operator() {
                    state.has_member_access = true;
                } else {
                    state.member_chain_start = Some(index);
                    state.has_member_access = false;
                }
                state.indexable = PsIndexable::Variable;
            } else {
                state.reset_member();
            }
        } else if state.indexable == PsIndexable::Closed {
            let new_indexable = if (ch == '.'
                && src.at(index + 1) != Some('.')
                && (src.at(index + 1).is_none_or(|c| !c.is_whitespace()) || in_expression))
                || (!state.started && ch == ':' && src.at(index + 1) == Some(':'))
                || (!state.started
                    && ch == '?'
                    && src.at(index + 1) == Some('.')
                    && src.at(index + 2) != Some('.')
                    && (src.at(index + 2).is_none_or(|c| !c.is_whitespace()) || in_expression))
            {
                PsIndexable::Member
            } else if !state.started && ch == '?' && src.at(index + 1) == Some('[') {
                PsIndexable::Closed
            } else {
                PsIndexable::False
            };
            state.indexable = new_indexable;
            if state.indexable == PsIndexable::Member {
                state.has_member_access = true;
            } else if state.indexable == PsIndexable::False {
                state.reset_member();
            }
        } else if state.indexable == PsIndexable::Variable {
            let new_indexable = if (ch == '.'
                && src.at(index + 1) != Some('.')
                && (src.at(index + 1).is_none_or(|c| !c.is_whitespace()) || in_expression))
                || (ch == ':' && src.at(index + 1) == Some(':'))
            {
                PsIndexable::Member
            } else if (ch == '.' && src.at(index + 1) == Some('.'))
                || (!is_unicode_wordish(ch) && ch != ':' && ch != '?')
            {
                PsIndexable::False
            } else {
                PsIndexable::Variable
            };
            state.indexable = new_indexable;
            if state.indexable == PsIndexable::Member {
                state.has_member_access = true;
            } else if state.indexable == PsIndexable::False {
                state.reset_member();
            }
        } else if state.indexable == PsIndexable::Member {
            let new_indexable = if ch == '.' && src.at(index + 1) == Some('.') {
                PsIndexable::False
            } else if (ch == '.'
                && (src.at(index + 1).is_none_or(|c| !c.is_whitespace()) || in_expression))
                || (ch == ':'
                    && (src.at(index + 1) == Some(':')
                        || (index > 0 && src.at(index - 1) == Some(':'))))
                || (ch == '?' && src.at(index + 1) == Some('.') && src.at(index + 2) != Some('.'))
                || is_unicode_wordish(ch)
            {
                PsIndexable::Member
            } else {
                PsIndexable::False
            };
            state.indexable = new_indexable;
            if state.indexable == PsIndexable::False {
                state.reset_member();
            }
        }
        state.after = None;
        state.started = true;
        state.dangling = false;
        state.word.push(ch);
        index += 1;
    }

    if let Some(c) = close {
        if src.at(index) != Some(c) {
            return Err("invalid-structure".to_string());
        }
    }
    if state.quote.is_some() {
        return Err("unterminated-quote".to_string());
    }
    state.finish_command(index, false);
    if state.redirect_target || state.invalid || state.dangling {
        return Err("invalid-structure".to_string());
    }
    if state
        .commands
        .iter()
        .any(|command| command.words.first().map(|w| w.is_empty()).unwrap_or(true))
    {
        return Err("dynamic-command-name".to_string());
    }
    Ok(PsListResult { commands: state.commands, end: index })
}

pub fn scan_powershell(input: &str) -> ScanResult {
    if input.chars().count() > MAX_INPUT_LENGTH {
        return opaque("invalid-structure");
    }
    if input.chars().any(|c| {
        matches!(
            c,
            '\0' | '\u{0085}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2018}' | '\u{2019}'
                | '\u{201a}' | '\u{201b}' | '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{feff}'
        )
    }) {
        return opaque("invalid-structure");
    }
    let src = Source::new(input);
    let mut budget = (MAX_INPUT_LENGTH * MAX_SUBSTITUTION_DEPTH) as i64;
    match scan_powershell_list(&src, 0, 0, &mut budget, None, PsHash::False, None) {
        Ok(result) => ScanResult::Scanned(result.commands),
        Err(reason) => opaque(&reason),
    }
}

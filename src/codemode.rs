//! Code Mode JavaScript runtime (upstream `packages/core/src/codemode/*`).
//!
//! The model-facing `execute` tool runs a JavaScript program body in an
//! embedded QuickJS runtime (rquickjs, synchronous `Runtime` driven with
//! `Promise::finish`). Nested tool calls, HTTP fetch and filesystem helpers
//! are synchronous host callbacks on the JS thread that block on a channel;
//! an async loop on the session executor services those requests (running
//! real tools through the engine) and returns their JSON results.

use crate::session::Engine;
use crate::types::ToolDef;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

pub(crate) const TOOL_NAME: &str = "execute";

/// Upstream `CodeModeTool.description(full, repl)`.
pub(crate) fn execute_description(full: bool, repl: bool) -> String {
    [
        if full {
            "Run JavaScript in a confined Code Mode runtime to work with files and data, script tool calls and HTTP requests, and compose results."
        } else {
            "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results."
        },
        "Send plain JavaScript exactly as written: no code fence, JSON or other wrapper.",
        "The `sessionID` global is the calling session's ID.",
        if repl {
            "Persistent REPL: top-level variables, functions and classes persist across calls (redeclarable, no `globalThis` needed).\nReturned values and logs enter conversation context; variables stay in the REPL. Keep intermediate results in variables, process them programmatically, and return only what you need for the next decision. Inspect stored results in subsequent calls instead of repeating work."
        } else {
            "Each call is a fresh program; nothing carries over from earlier calls."
        },
        if full {
            "Use `fetch` for HTTP requests, and `Bun.file`, `Bun.write`, and `Bun.Glob` instead of Node's `fs`. Imports and timers (`setTimeout`, sleep) aren't available; all other external access goes through `tools`."
        } else {
            "Use `fetch` for HTTP requests. Imports, direct filesystem access, and timers (`setTimeout`, sleep) aren't available; all other external access goes through `tools`."
        },
        "Inside `execute`, call only tools listed in the Code Mode catalog instructions or returned by `search`, via `tools` with their exact paths and signatures; ignore tools shown outside that catalog, which this runtime lacks. Don't infer or normalize names; keep bracket notation like `tools.<namespace>[\"tool-name\"](input)`.",
        "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result.",
        "Await every call whose completion matters; pending calls are interrupted when the script ends. Do as much as you can in one script: independent calls together with `Promise.allSettled`, dependent steps in order.",
    ]
    .into_iter()
    .chain(if full {
        vec![
            "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. You will be notified when it finishes. Don't poll, sleep, or run it again.",
            "Put multi-line text in an input block and read it as `inputs.<name>`; nothing in it needs escaping. Pick a tag absent from the text and close with a line of just that tag, not a comment; for a trailing newline, leave an empty line before it.",
            "// @input: readme <<'END'",
            "Run `npm run ${task}` from C:\\work\\app",
            "END",
            "await tools.write({ path: \"README.md\", content: inputs.readme })",
            "A multi-line command works the same way: `tools.shell({ command: inputs.cmd })`.",
        ]
    } else {
        Vec::new()
    })
    .collect::<Vec<_>>()
    .join("\n")
}

pub(crate) fn execute_tool_def(full: bool, repl: bool) -> ToolDef {
    let parameters = if full {
        json!({
            "type": "object",
            "properties": {
                "code": {"type": "string"},
                "timeout": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("Optional time in milliseconds to wait for the script before moving it to the background (default {}). The script keeps running in the background after that; it is never stopped. With `background: true` the call returns immediately instead.", 2 * 60 * 1000)
                },
                "background": {
                    "type": "boolean",
                    "description": "Start the script in the background and return its job ID at once, for work you don't need to wait on."
                }
            },
            "required": ["code"]
        })
    } else {
        json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "required": ["code"]
        })
    };
    ToolDef {
        name: TOOL_NAME.to_string(),
        description: execute_description(full, repl),
        parameters,
        freeform: Some(json!({"type": "text", "field": "code"})),
    }
}

/// Code Mode catalog instructions appended to the step system prompt.
pub(crate) fn catalog_instructions(directory: &str, full_codemode: bool, codemode_agents: bool) -> Option<String> {
    let defs = crate::tools::visible_tool_defs_shared(directory);
    if !defs.iter().any(|def| def.name == TOOL_NAME) {
        return None;
    }
    let mut text = String::from(
        "# Code Mode\n\nThe tools and namespaces below, and `search`, cannot be called directly: they only work as JavaScript inside `execute`. Every other tool you have is a normal tool call: call it directly, never inside `execute`.\n\nTools with signatures below are ready to call on `tools` with `await`. For any other tool (standalone tools without signatures, or tools in a namespace) call `search(...)` first and use the exact `path` and `signature` it returns, for example `await tools.github.get_issue({ ... })`. Search before saying you can't do something. Never guess names or arguments.\n",
    );
    if codemode_agents {
        text.push_str("\n## llm() in Code Mode\n\nCall `llm(prompt, options?)` inside `execute` for a focused model call. Use `agent(prompt, options?)` to delegate work to a subagent.\n");
        if full_codemode {
            text.push_str(
                "Use `await agent(\"task\", { agent: \"general\", label: \"label\" })` to run a subagent and get its final text.\n",
            );
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for def in defs.iter().filter(|def| def.name != TOOL_NAME && def.name != "cancel") {
        let first = def.description.lines().next().unwrap_or("").trim();
        let sentence = first
            .split_once(". ")
            .map(|(sentence, _)| format!("{sentence}."))
            .unwrap_or_else(|| first.to_string());
        let path = crate::tools::canonical_machine_tool_name(&def.name)
            .map(|_| def.name.replace('_', "."))
            .unwrap_or_else(|| def.name.clone());
        if sentence.is_empty() {
            lines.push(format!("- `tools.{path}`"));
        } else {
            lines.push(format!("- `tools.{path}` // {sentence}"));
        }
    }
    if !lines.is_empty() {
        text.push_str("\nTools available inside `execute`:\n");
        text.push_str(&lines.join("\n"));
        text.push('\n');
    }
    Some(text)
}

// ---------------------------------------------------------------------------
// Input blocks (`// @input: name <<'TAG'`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ParsedInputBlocks {
    pub code: String,
    pub inputs: Option<Map<String, Value>>,
    pub collision: Option<(usize, usize)>,
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn parse_opener(line: &str) -> Option<(String, String)> {
    let trimmed = strip_cr(line).trim();
    let rest = trimmed.strip_prefix("//")?.trim_start();
    let rest = rest.strip_prefix("@input:")?.trim_start();
    let (name_part, tag_part) = rest.split_once("<<")?;
    let name = name_part.trim();
    if !is_js_ident(name) {
        return None;
    }
    let tag_part = tag_part.trim();
    let tag = if let Some(rest) = tag_part.strip_prefix('\'') {
        rest.strip_suffix('\'')?
    } else if let Some(rest) = tag_part.strip_prefix('"') {
        rest.strip_suffix('"')?
    } else {
        tag_part
    };
    if !is_js_ident(tag) {
        return None;
    }
    Some((name.to_string(), tag.to_string()))
}

fn is_js_ident(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

pub(crate) fn parse_input_blocks(source: &str) -> Result<ParsedInputBlocks, String> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();
    let mut openers: Vec<(String, usize)> = Vec::new();
    let mut program: Vec<String> = Vec::new();
    let mut started = false;
    let mut index = 0usize;
    while index < lines.len() {
        let opener = parse_opener(lines[index]);
        let close = opener.as_ref().and_then(|(_, tag)| {
            lines
                .iter()
                .enumerate()
                .skip(index + 1)
                .find(|(_, line)| strip_cr(line) == tag)
                .map(|(at, _)| at)
        });
        if opener.is_none() || (close.is_none() && started) {
            if !lines[index].trim().is_empty() {
                started = true;
            }
            program.push(lines[index].to_string());
            index += 1;
            continue;
        }
        let (name, tag) = opener.unwrap();
        let Some(close) = close else {
            return Err(format!(
                "SyntaxError: input block \"{name}\" has no closing {tag} line\n    at <program>:{}:1",
                index + 1
            ));
        };
        if inputs.contains_key(&name) {
            return Err(format!(
                "SyntaxError: duplicate input block name \"{name}\"\n    at <program>:{}:1",
                index + 1
            ));
        }
        let body: Vec<&str> = lines[index + 1..close].to_vec();
        let joined = body.join("\n");
        inputs.insert(name, strip_cr(&joined).to_string());
        openers.push((tag, index));
        for _ in index..=close {
            program.push(String::new());
        }
        index = close + 1;
    }
    let collision = program.iter().enumerate().find_map(|(idx, line)| {
        let clean = strip_cr(line);
        openers
            .iter()
            .rev()
            .find(|(tag, opener)| tag == clean && *opener < idx)
            .map(|(_, opener)| (idx + 1, opener + 1))
    });
    let input_values = if inputs.is_empty() {
        None
    } else {
        let mut map = Map::new();
        for (key, value) in inputs {
            map.insert(key, Value::String(value));
        }
        Some(map)
    };
    Ok(ParsedInputBlocks {
        code: program.join("\n"),
        inputs: input_values,
        collision,
    })
}

fn explain_collision(message: &str, collision: Option<(usize, usize)>) -> String {
    let Some((line, opener)) = collision else {
        return message.to_string();
    };
    if !message.starts_with("SyntaxError") {
        return message.to_string();
    }
    let hint = format!(
        "Line {line} equals the tag of the input block opened at line {opener}; if the block ended early before line {line}, pick a tag the text doesn't contain."
    );
    if let Some(at) = message.find("\n    at ") {
        let text = message[..at].trim_end_matches('.');
        format!("{text}. {hint}{}", &message[at..])
    } else {
        let text = message.trim_end_matches('.');
        format!("{text}. {hint}")
    }
}

// ---------------------------------------------------------------------------
// Program execution
// ---------------------------------------------------------------------------

pub(crate) struct ExecuteOutcome {
    pub output_text: String,
    /// Nested call rows including per-call metadata (execute metadata.toolCalls).
    pub tool_calls_metadata: Vec<Value>,
    /// Nested call rows without metadata (`output.toolCalls`).
    pub output_tool_calls: Vec<Value>,
    pub files: Vec<Value>,
    pub error: bool,
    pub content: Vec<Value>,
    pub job_id: Option<String>,
}

impl ExecuteOutcome {
    pub(crate) fn metadata(&self) -> Value {
        let mut map = json!({"toolCalls": self.tool_calls_metadata});
        if self.error {
            map["error"] = json!(true);
        }
        if let Some(job_id) = &self.job_id {
            map["jobID"] = json!(job_id);
        }
        map
    }
}

#[derive(Clone, Debug)]
struct NestedRecord {
    tool: String,
    status: String,
    input: Option<Value>,
    metadata: Option<Value>,
}

impl NestedRecord {
    fn to_output_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("tool".into(), json!(self.tool));
        out.insert("status".into(), json!(self.status));
        if let Some(input) = &self.input {
            out.insert("input".into(), input.clone());
        }
        Value::Object(out)
    }

    fn to_metadata_value(&self) -> Value {
        let mut value = self.to_output_value();
        if let Some(metadata) = &self.metadata {
            if metadata.as_object().is_some_and(|map| !map.is_empty()) {
                value["metadata"] = metadata.clone();
            }
        }
        value
    }
}

struct HostRequest {
    kind: String,
    payload: Value,
    reply: std_mpsc::Sender<Value>,
}

#[derive(Clone)]
struct HostBridge {
    tx: tokio::sync::mpsc::UnboundedSender<HostRequest>,
}

struct ReplRequest {
    program: String,
    config: Value,
    bridge: HostBridge,
    initial_snapshot: Option<String>,
    reply: std_mpsc::Sender<JsProgramResult>,
}

struct ReplHandle {
    tx: std_mpsc::Sender<ReplRequest>,
    location: String,
}

static REPL_HANDLES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, ReplHandle>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Forget a session's warm REPL interpreter (session delete / mode reset).
pub(crate) fn forget_repl_session(session_id: &str) {
    let prefix = format!("{session_id}\u{0}");
    let mut map = REPL_HANDLES.lock().unwrap_or_else(|error| error.into_inner());
    map.retain(|key, _| !key.starts_with(&prefix));
}

fn canonical_location(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|value| value.display().to_string())
        .unwrap_or_else(|_| path.to_string())
}

/// Drop warm interpreters last used at a location when that location shuts
/// down (persisted snapshots stay intact for lazy restore).
pub(crate) fn forget_repl_location(location: &str) {
    let wanted = canonical_location(location);
    let mut map = REPL_HANDLES.lock().unwrap_or_else(|error| error.into_inner());
    map.retain(|_, handle| canonical_location(&handle.location) != wanted);
}

fn error_program_result(message: impl Into<String>) -> JsProgramResult {
    JsProgramResult {
        kind: "error".into(),
        raw: None,
        error: Some(message.into()),
        logs: Vec::new(),
        warnings: Vec::new(),
        snapshot: None,
    }
}

const REPL_KV_PREFIX: &str = "codemode_repl:";

#[derive(Clone, Debug)]
struct PersistedReplState {
    mode_key: String,
    visible_seq: i64,
    snapshot: String,
}

#[derive(Clone, Debug)]
struct PendingReplSnapshot {
    assistant_id: String,
    mode_key: String,
    snapshot: String,
}

static PENDING_REPL_SNAPSHOTS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, PendingReplSnapshot>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn repl_kv_key(session_id: &str) -> String {
    format!("{REPL_KV_PREFIX}{session_id}")
}

fn read_persisted_repl(db: &crate::storage::Db, session_id: &str) -> Option<PersistedReplState> {
    let value = db.get_kv(&repl_kv_key(session_id)).ok().flatten()?;
    let mode_key = value.get("modeKey").and_then(Value::as_str)?.to_string();
    let visible_seq = value.get("visibleSeq").and_then(Value::as_i64).unwrap_or(0);
    let snapshot = value.get("snapshot").and_then(Value::as_str)?.to_string();
    Some(PersistedReplState {
        mode_key,
        visible_seq,
        snapshot,
    })
}

fn write_persisted_repl(db: &crate::storage::Db, session_id: &str, mode_key: &str, visible_seq: i64, snapshot: &str) {
    let value = json!({
        "modeKey": mode_key,
        "visibleSeq": visible_seq,
        "snapshot": snapshot,
    });
    if let Err(error) = db.put_kv(&repl_kv_key(session_id), &value) {
        tracing::warn!(target: "codemode", session = session_id, error = %error, "failed to persist Code Mode REPL state");
    }
}

fn repl_snapshot_has_bindings(snapshot: &str) -> bool {
    serde_json::from_str::<Value>(snapshot)
        .ok()
        .and_then(|value| value.get("bindings").and_then(Value::as_array).map(|items| !items.is_empty()))
        .unwrap_or(false)
}

/// Mode-switch reset + lazy persistent snapshot read before a REPL cell. Drops
/// warm interpreters for other modes and deletes a stale persisted row from a
/// different mode (upstream runtime row mode mismatch semantics).
pub(crate) fn prepare_repl_state(engine: &Engine, session_id: &str, mode_key: &str) -> Option<String> {
    let prefix = format!("{session_id}\u{0}");
    let exact = format!("{session_id}\u{0}{mode_key}");
    {
        let mut map = REPL_HANDLES.lock().unwrap_or_else(|error| error.into_inner());
        map.retain(|key, _| !key.starts_with(&prefix) || key == &exact);
    }
    match read_persisted_repl(&engine.db, session_id) {
        Some(state) if state.mode_key == mode_key => Some(state.snapshot),
        Some(_) => {
            let _ = engine.db.delete_kv(&repl_kv_key(session_id));
            None
        }
        None => None,
    }
}

/// Record a REPL snapshot after a cell. If the assistant message containing the
/// execute call has not been committed yet, the snapshot waits for the next
/// message insert so `visible_seq` tracks the real message seq.
pub(crate) fn record_repl_snapshot(
    engine: &Engine,
    session_id: &str,
    assistant_id: &str,
    mode_key: &str,
    snapshot: String,
    result_kind: &str,
) {
    let existing = read_persisted_repl(&engine.db, session_id);
    if result_kind == "error" && existing.is_none() && !repl_snapshot_has_bindings(&snapshot) {
        return;
    }
    let seq = engine.db.message_seq(session_id, assistant_id).ok().flatten();
    if let Some(seq) = seq {
        let visible_seq = existing
            .as_ref()
            .filter(|state| state.mode_key == mode_key)
            .map(|state| state.visible_seq.max(seq))
            .unwrap_or(seq);
        write_persisted_repl(&engine.db, session_id, mode_key, visible_seq, &snapshot);
    } else {
        PENDING_REPL_SNAPSHOTS.lock().unwrap_or_else(|error| error.into_inner()).insert(
            session_id.to_string(),
            PendingReplSnapshot {
                assistant_id: assistant_id.to_string(),
                mode_key: mode_key.to_string(),
                snapshot,
            },
        );
    }
}

/// Flush a pending REPL snapshot once the assistant message row exists.
pub(crate) fn flush_pending_repl_snapshot(engine: &Engine, session_id: &str) {
    let pending = PENDING_REPL_SNAPSHOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(session_id);
    let Some(pending) = pending else {
        return;
    };
    let existing = read_persisted_repl(&engine.db, session_id);
    let seq = engine
        .db
        .message_seq(session_id, &pending.assistant_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| engine.db.next_message_seq(session_id).unwrap_or(1).saturating_sub(1));
    let visible_seq = existing
        .as_ref()
        .filter(|state| state.mode_key == pending.mode_key)
        .map(|state| state.visible_seq.max(seq))
        .unwrap_or(seq);
    write_persisted_repl(&engine.db, session_id, &pending.mode_key, visible_seq, &pending.snapshot);
}

/// Whether the session's REPL for `mode_key` has no warm or restorable state.
pub(crate) fn repl_is_empty(db: &crate::storage::Db, session_id: &str, mode_key: &str) -> bool {
    let exact = format!("{session_id}\u{0}{mode_key}");
    if REPL_HANDLES.lock().unwrap_or_else(|error| error.into_inner()).contains_key(&exact) {
        return false;
    }
    match read_persisted_repl(db, session_id) {
        Some(state) => state.mode_key != mode_key,
        None => true,
    }
}

pub(crate) fn repl_release_session(db: &crate::storage::Db, session_id: &str) {
    forget_repl_session(session_id);
    PENDING_REPL_SNAPSHOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(session_id);
    let _ = db.delete_kv(&repl_kv_key(session_id));
}

pub(crate) fn repl_release_from(db: &crate::storage::Db, session_id: &str, boundary_seq: i64) {
    forget_repl_session(session_id);
    if let Some(state) = read_persisted_repl(db, session_id)
        && state.visible_seq >= boundary_seq
    {
        let _ = db.delete_kv(&repl_kv_key(session_id));
    }
}

pub(crate) fn repl_fork(db: &crate::storage::Db, source_id: &str, target_id: &str, through_seq: Option<i64>) {
    forget_repl_session(target_id);
    if source_id == target_id {
        return;
    }
    let Some(through_seq) = through_seq else {
        return;
    };
    let Some(state) = read_persisted_repl(db, source_id) else {
        return;
    };
    if state.visible_seq > through_seq {
        return;
    }
    write_persisted_repl(db, target_id, &state.mode_key, state.visible_seq, &state.snapshot);
}

pub(crate) const REPL_NOTICE_KIND: &str = "repl-reset";
pub(crate) const REPL_EMPTY_NOTICE: &str = "The Code Mode REPL is empty: variables, functions, and classes from earlier execute calls do not exist here (even if a compaction summary lists them). Redefine what you need before using it, and check before repeating side-effecting actions.";

/// Upstream `CodeModeRepl.needsEmptyNotice`: true when history contains a
/// completed compaction or completed `execute` tool call more recent than the
/// last empty-REPL synthetic notice.
pub(crate) fn needs_empty_notice(messages: &[Value]) -> bool {
    for message in messages.iter().rev() {
        let ty = message.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "synthetic" && message.pointer("/metadata/notice").and_then(Value::as_str) == Some(REPL_NOTICE_KIND) {
            return false;
        }
        if ty == "compaction" && message.get("status").and_then(Value::as_str) == Some("completed") {
            return true;
        }
        if ty == "assistant"
            && message.get("content").and_then(Value::as_array).is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("type").and_then(Value::as_str) == Some("tool")
                        && part.get("name").and_then(Value::as_str) == Some(TOOL_NAME)
                        && part.pointer("/state/status").and_then(Value::as_str) == Some("completed")
                })
            })
        {
            return true;
        }
    }
    false
}

/// Emit the upstream empty-REPL synthetic notice before a model step when the
/// session has prior execute/compaction history but no warm or restorable REPL
/// state for its current mode.
pub(crate) fn maybe_emit_repl_empty_notice(engine: &Engine, session_id: &str, session_dir: &str) {
    let flags = crate::config::resolved_feature_flags(session_dir);
    let flag = |key: &str| flags.get(key).and_then(Value::as_bool).unwrap_or(false);
    if !flag("full_codemode") || !flag("codemode_repl") {
        return;
    }
    if !crate::tools::tool_defs_shared().iter().any(|def| def.name == TOOL_NAME) {
        return;
    }
    let mode_key = format!("full:{}", if flag("codemode_agents") { "agents" } else { "plain" });
    if !engine.active_context_with(session_id, needs_empty_notice) {
        return;
    }
    if !repl_is_empty(&engine.db, session_id, &mode_key) {
        return;
    }
    if let Err(error) = engine.add_synthetic_full(
        None,
        session_id,
        REPL_EMPTY_NOTICE.to_string(),
        Some("Code Mode REPL reset"),
        Some(json!({"notice": REPL_NOTICE_KIND})),
    ) {
        tracing::warn!(target: "codemode", session = session_id, error = %error, "failed to add Code Mode REPL reset notice");
    }
}

impl HostBridge {
    fn call(&self, kind: String, payload: String) -> String {
        let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
        let (reply_tx, reply_rx) = std_mpsc::channel();
        if self
            .tx
            .send(HostRequest {
                kind,
                payload,
                reply: reply_tx,
            })
            .is_err()
        {
            return json!({"ok": false, "error": "Code Mode host is unavailable"}).to_string();
        }
        match reply_rx.recv_timeout(Duration::from_secs(600)) {
            Ok(value) => value.to_string(),
            Err(_) => json!({"ok": false, "error": "Code Mode host did not respond"}).to_string(),
        }
    }
}

const JS_PRELUDE: &str = r##"
"use strict";
const __config = Object.freeze(__CONFIG__);
const __logs = [];
const __warnings = [];
globalThis.__opencode_logs = __logs;
globalThis.__opencode_warnings = __warnings;
function __fmt(v) {
  if (typeof v === "string") return v;
  if (typeof v === "undefined") return "undefined";
  if (v instanceof Error) return v.stack || ("Error: " + v.message);
  if (typeof v === "function") return String(v);
  try { return JSON.stringify(v); } catch (e) { return String(v); }
}
globalThis.console = {
  log: (...a) => { __logs.push(a.map(__fmt).join(" ")); },
  info: (...a) => { __logs.push(a.map(__fmt).join(" ")); },
  debug: (...a) => { __logs.push(a.map(__fmt).join(" ")); },
  warn: (...a) => { __logs.push(a.map(__fmt).join(" ")); },
  error: (...a) => { __logs.push(a.map(__fmt).join(" ")); },
};
function __host(kind, payload) {
  const raw = __hostCall(kind, JSON.stringify(payload === undefined ? null : payload));
  let r;
  try { r = JSON.parse(raw); } catch (e) { throw new Error("Invalid host response"); }
  if (!r || !r.ok) throw new Error(r && r.error ? r.error : "host call failed");
  return r.value;
}
function __hostAsync(kind, payload) {
  try { return Promise.resolve(__host(kind, payload)); }
  catch (e) { return Promise.reject(e); }
}
function __makeTool(path) {
  const fn = function(...args) {
    let input;
    if (args.length === 0) input = {};
    else if (args.length === 1) input = args[0];
    else input = args;
    return __hostAsync("tool", { tool: path, input });
  };
  return new Proxy(fn, {
    get(t, p) {
      if (typeof p === "symbol") return t[p];
      if (p === "then") return undefined;
      if (p === "toString") return () => "[Function: tools." + path + "]";
      if (p === "valueOf") return () => t;
      if (Object.prototype.hasOwnProperty.call(t, p)) return t[p];
      return __makeTool(path + "." + String(p));
    },
    apply(t, thisArg, args) { return t(...args); },
  });
}
globalThis.tools = new Proxy({}, {
  get(_t, p) {
    if (typeof p === "symbol") return undefined;
    return __makeTool(String(p));
  },
});
globalThis.sessionID = __config.sessionID;
if (__config.inputs) globalThis.inputs = __config.inputs;

function __normParts(parts) {
  const out = [];
  for (const part of parts) {
    if (part === undefined || part === null || part === "") continue;
    out.push(String(part));
  }
  return out;
}
const __posix = (() => {
  function normalize(p) {
    const absolute = p.startsWith("/");
    const pieces = [];
    for (const piece of p.split("/")) {
      if (piece === "" || piece === ".") continue;
      if (piece === "..") {
        if (pieces.length && pieces[pieces.length - 1] !== "..") pieces.pop();
        else if (!absolute) pieces.push("..");
      } else pieces.push(piece);
    }
    const out = (absolute ? "/" : "") + pieces.join("/");
    return out === "" ? "." : out;
  }
  const api = { sep: "/", delimiter: ":" };
  api.normalize = normalize;
  api.join = (...parts) => normalize(__normParts(parts).join("/"));
  api.resolve = (...parts) => {
    const list = __normParts(parts);
    let absolute = false;
    let acc = "";
    for (let i = list.length - 1; i >= 0; i--) {
      const part = list[i];
      if (part.startsWith("/")) { acc = part; absolute = true; break; }
      acc = acc ? part + "/" + acc : part;
    }
    if (!absolute) acc = __config.directory + "/" + acc;
    return normalize(acc);
  };
  api.basename = (p, ext) => {
    let s = String(p).replace(/\/+$/, "");
    const at = s.lastIndexOf("/");
    let base = at >= 0 ? s.slice(at + 1) : s;
    if (ext && base.endsWith(ext)) base = base.slice(0, -ext.length);
    return base;
  };
  api.dirname = (p) => {
    const s = String(p).replace(/\/+$/, "");
    const at = s.lastIndexOf("/");
    if (at < 0) return ".";
    if (at === 0) return "/";
    return s.slice(0, at);
  };
  api.extname = (p) => {
    const base = api.basename(p);
    const at = base.lastIndexOf(".");
    if (at <= 0) return "";
    return base.slice(at);
  };
  api.relative = (from, to) => {
    const a = api.resolve(from).split("/").filter(Boolean);
    const b = api.resolve(to).split("/").filter(Boolean);
    let i = 0;
    while (i < a.length && i < b.length && a[i] === b[i]) i++;
    const up = a.slice(i).map(() => "..");
    return up.concat(b.slice(i)).join("/") || "";
  };
  return api;
})();
const __win32 = (() => {
  function normalize(p) {
    const source = String(p).replace(/\\/g, "/");
    let prefix = "";
    let rest = source;
    const drive = /^([A-Za-z]:)(.*)$/.exec(source);
    if (drive) { prefix = drive[1]; rest = drive[2]; }
    const absolute = rest.startsWith("/");
    const pieces = [];
    for (const piece of rest.split("/")) {
      if (piece === "" || piece === ".") continue;
      if (piece === "..") {
        if (pieces.length && pieces[pieces.length - 1] !== "..") pieces.pop();
        else if (!absolute) pieces.push("..");
      } else pieces.push(piece);
    }
    let joined = prefix + (absolute ? "\\" : "") + pieces.join("\\");
    if (!joined) joined = ".";
    if (prefix && absolute && joined === prefix + "\\") joined = prefix + "\\";
    return joined;
  }
  const api = { sep: "\\", delimiter: ";" };
  api.normalize = normalize;
  api.join = (...parts) => {
    const list = __normParts(parts).map((s) => s.replace(/\//g, "\\"));
    return normalize(list.join("\\"));
  };
  api.resolve = (...parts) => {
    const list = __normParts(parts).map((s) => s.replace(/\//g, "\\"));
    let acc = "";
    for (let i = list.length - 1; i >= 0; i--) {
      const part = list[i];
      if (/^[A-Za-z]:\\/.test(part) || part.startsWith("\\")) { acc = part; break; }
      acc = acc ? part + "\\" + acc : part;
    }
    if (!acc.startsWith("\\") && !/^[A-Za-z]:\\/.test(acc)) acc = "\\" + acc;
    return normalize(acc);
  };
  api.basename = (p, ext) => __posix.basename(String(p).replace(/\\/g, "/"), ext);
  api.dirname = (p) => __posix.dirname(String(p).replace(/\\/g, "/")).replace(/\//g, "\\");
  api.extname = (p) => __posix.extname(String(p).replace(/\\/g, "/"));
  api.relative = (from, to) =>
    __posix.relative(String(from).replace(/\\/g, "/"), String(to).replace(/\\/g, "/")).replace(/\//g, "\\");
  return api;
})();
__posix.posix = __posix;
__posix.win32 = __win32;
__win32.posix = __posix;
__win32.win32 = __win32;
globalThis.path = __posix;

function __base64Encode(bytes) {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const a = bytes[i];
    const b = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const c = i + 2 < bytes.length ? bytes[i + 2] : 0;
    out += chars[a >> 2];
    out += chars[((a & 3) << 4) | (b >> 4)];
    out += i + 1 < bytes.length ? chars[((b & 15) << 2) | (c >> 6)] : "=";
    out += i + 2 < bytes.length ? chars[c & 63] : "=";
  }
  return out;
}
function __base64Decode(text) {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const clean = String(text).replace(/[^A-Za-z0-9+/]/g, "");
  const out = [];
  for (let i = 0; i < clean.length; i += 4) {
    const a = chars.indexOf(clean[i]);
    const b = chars.indexOf(clean[i + 1] || "A");
    const c = chars.indexOf(clean[i + 2] || "A");
    const d = chars.indexOf(clean[i + 3] || "A");
    out.push((a << 2) | (b >> 4));
    if (i + 2 < clean.length) out.push(((b & 15) << 4) | (c >> 2));
    if (i + 3 < clean.length) out.push(((c & 3) << 6) | d);
  }
  return new Uint8Array(out);
}
function __makeResponse(r) {
  const headers = new Map(Object.entries(r.headers || {}).map(([k, v]) => [k.toLowerCase(), String(v)]));
  let bytes = null;
  let textValue = null;
  const getBytes = () => {
    if (!bytes) bytes = __base64Decode(r.bodyBase64 || "");
    return bytes;
  };
  const getText = () => {
    if (textValue === null) textValue = r.bodyText !== undefined && r.bodyText !== null ? String(r.bodyText) : "";
    return textValue;
  };
  return {
    ok: r.status >= 200 && r.status < 300,
    status: r.status,
    statusText: r.statusText || "",
    url: r.url || "",
    headers: {
      get: (name) => headers.has(String(name).toLowerCase()) ? headers.get(String(name).toLowerCase()) : null,
      has: (name) => headers.has(String(name).toLowerCase()),
      entries: () => headers.entries(),
      keys: () => headers.keys(),
      values: () => headers.values(),
      forEach: (cb) => headers.forEach((v, k) => cb(v, k)),
      [Symbol.iterator]: () => headers.entries(),
    },
    text: async () => getText(),
    json: async () => JSON.parse(getText()),
    arrayBuffer: async () => {
      const arr = getBytes();
      return arr.buffer.slice(arr.byteOffset, arr.byteOffset + arr.byteLength);
    },
    bytes: async () => new Uint8Array(getBytes()),
    clone: () => __makeResponse(r),
  };
}
globalThis.__HostResponse = { make: __makeResponse, b64encode: __base64Encode, b64decode: __base64Decode };
function __normHeaders(headers) {
  const out = {};
  if (!headers) return out;
  if (Array.isArray(headers)) {
    for (const pair of headers) if (pair && pair.length >= 2) out[String(pair[0])] = String(pair[1]);
  } else if (headers instanceof Map) {
    for (const [k, v] of headers.entries()) out[String(k)] = String(v);
  } else if (headers && headers.__opencodeHeaders === true) {
    for (const [k, v] of headers._entries.entries()) out[String(k)] = String(v);
  } else if (typeof headers.forEach === "function" && !(headers instanceof Object && Object.keys(headers).length)) {
    try { headers.forEach((v, k) => { out[String(k)] = String(v); }); } catch (e) {}
  } else if (typeof headers === "object") {
    for (const k of Object.keys(headers)) out[k] = String(headers[k]);
  }
  return out;
}
globalThis.Headers = class Headers {
  constructor(init) {
    this.__opencodeHeaders = true;
    this._entries = new Map();
    if (init) {
      if (init.__opencodeHeaders === true) {
        for (const [k, v] of init._entries.entries()) this._entries.set(String(k).toLowerCase(), String(v));
      } else {
        const obj = __normHeaders(init);
        for (const k of Object.keys(obj)) this._entries.set(String(k).toLowerCase(), String(obj[k]));
      }
    }
  }
  get(name) { const v = this._entries.get(String(name).toLowerCase()); return v === undefined ? null : v; }
  set(name, value) { this._entries.set(String(name).toLowerCase(), String(value)); }
  append(name, value) {
    const key = String(name).toLowerCase();
    const prev = this._entries.get(key);
    this._entries.set(key, prev === undefined ? String(value) : prev + ", " + String(value));
  }
  has(name) { return this._entries.has(String(name).toLowerCase()); }
  delete(name) { this._entries.delete(String(name).toLowerCase()); }
  entries() { return this._entries.entries(); }
  keys() { return this._entries.keys(); }
  values() { return this._entries.values(); }
  forEach(cb, thisArg) { this._entries.forEach((v, k) => cb.call(thisArg, v, k, this)); }
  [Symbol.iterator]() { return this._entries.entries(); }
};
globalThis.fetch = async function(input, init) {
  init = init || {};
  let rawUrl = String(input);
  if (rawUrl.indexOf("#") >= 0) rawUrl = rawUrl.slice(0, rawUrl.indexOf("#"));
  let body = init.body;
  const headers = __normHeaders(init.headers);
  if (body && body.__opencodeBunFile === true) {
    if (!Object.keys(headers).some((k) => k.toLowerCase() === "content-type")) {
      headers["content-type"] = String(body.type || "application/octet-stream");
    }
    body = await body.bytes();
  }
  if (body instanceof Uint8Array) body = { encoding: "base64", value: __base64Encode(body) };
  else if (body instanceof ArrayBuffer) body = { encoding: "base64", value: __base64Encode(new Uint8Array(body)) };
  else if (body && typeof body === "object" && body.constructor && body.constructor.name === "URLSearchParams")
    body = { encoding: "text", value: body.toString() };
  else if (body === undefined || body === null) body = null;
  else if (typeof body === "string") body = { encoding: "text", value: body };
  else throw new TypeError("A fetch body must be a string, a Uint8Array, an ArrayBuffer, URLSearchParams, or a file from Bun.file().");
  const method = String(init.method || "GET").toUpperCase();
  if ((method === "GET" || method === "HEAD") && body !== null) {
    throw new TypeError("Request with GET/HEAD method cannot have body.");
  }
  let redirect = init.redirect || "follow";
  const r = await __hostAsync("fetch", {
    url: rawUrl,
    method,
    headers,
    body,
    redirect,
    sessionID: sessionID,
  });
  return __makeResponse(r);
};
globalThis.URLSearchParams = class URLSearchParams {
  constructor(init) {
    this._pairs = [];
    if (init) {
      if (typeof init === "string") {
        for (const piece of init.replace(/^\?/, "").split("&")) {
          if (!piece) continue;
          const at = piece.indexOf("=");
          const k = at >= 0 ? piece.slice(0, at) : piece;
          const v = at >= 0 ? piece.slice(at + 1) : "";
          this._pairs.push([decodeURIComponent(k.replace(/\+/g, " ")), decodeURIComponent(v.replace(/\+/g, " "))]);
        }
      } else if (Array.isArray(init)) {
        for (const pair of init) this._pairs.push([String(pair[0]), String(pair[1])]);
      } else if (typeof init === "object") {
        for (const k of Object.keys(init)) this._pairs.push([String(k), String(init[k])]);
      }
    }
  }
  append(k, v) { this._pairs.push([String(k), String(v)]); }
  set(k, v) { this.delete(k); this.append(k, v); }
  delete(k) { this._pairs = this._pairs.filter(([key]) => key !== String(k)); }
  get(k) { const found = this._pairs.find(([key]) => key === String(k)); return found ? found[1] : null; }
  toString() {
    return this._pairs.map(([k, v]) => encodeURIComponent(k) + "=" + encodeURIComponent(v)).join("&");
  }
};
globalThis.URL = class URL {
  constructor(input, base) {
    let raw = String(input);
    if (base !== undefined && !/^[A-Za-z][A-Za-z0-9+.-]*:/.test(raw)) {
      const b = new URL(String(base));
      if (raw.startsWith("//")) raw = b.protocol + raw;
      else if (raw.startsWith("/")) raw = b.protocol + "//" + b.host + raw;
      else {
        const dir = b.pathname.slice(0, b.pathname.lastIndexOf("/") + 1);
        raw = b.protocol + "//" + b.host + dir + raw;
      }
    }
    const m = /^([A-Za-z][A-Za-z0-9+.-]*):(?:\/\/([^\/?#]*))?([^?#]*)(\?[^#]*)?(#.*)?$/.exec(raw);
    if (!m) throw new TypeError("Invalid URL");
    this.protocol = m[1].toLowerCase() + ":";
    const authority = m[2] || "";
    const at = authority.lastIndexOf("@");
    let userinfo = "";
    let hostport = authority;
    if (at >= 0) {
      userinfo = authority.slice(0, at);
      hostport = authority.slice(at + 1);
    }
    const colon = userinfo.indexOf(":");
    this.username = colon >= 0 ? userinfo.slice(0, colon) : userinfo;
    this.password = colon >= 0 ? userinfo.slice(colon + 1) : "";
    let host = hostport;
    let port = "";
    if (host.startsWith("[")) {
      const end = host.indexOf("]");
      if (end >= 0) {
        const tail = host.slice(end + 1);
        if (tail.startsWith(":")) port = tail.slice(1);
        host = host.slice(0, end + 1);
      }
    } else {
      const c = host.lastIndexOf(":");
      if (c >= 0 && /^\d*$/.test(host.slice(c + 1))) {
        port = host.slice(c + 1);
        host = host.slice(0, c);
      }
    }
    this.hostname = host.toLowerCase();
    this.port = port;
    this.host = this.hostname + (port ? ":" + port : "");
    this.pathname = m[3] || "/";
    if ((authority || this.protocol === "http:" || this.protocol === "https:") && !this.pathname.startsWith("/")) {
      this.pathname = "/" + this.pathname;
    }
    this.search = m[4] || "";
    this.hash = m[5] || "";
    this.origin = (this.protocol === "http:" || this.protocol === "https:")
      ? this.protocol + "//" + this.host
      : "null";
  }
  get href() {
    const auth = this.username ? this.username + (this.password ? ":" + this.password : "") + "@" : "";
    const slashes = this.protocol === "http:" || this.protocol === "https:" || this.host ? "//" : "";
    return this.protocol + slashes + auth + this.host + this.pathname + this.search + this.hash;
  }
  get searchParams() { return new URLSearchParams(this.search); }
  toString() { return this.href; }
  toJSON() { return this.href; }
};
const __Bun = {
  file(path) {
    const rawPath = String(path);
    const stat = () => __host("fs_stat", { path: rawPath });
    const mark = (file) => {
      Object.defineProperty(file, "__opencodeBunFile", { value: true, enumerable: false });
      return file;
    };
    const make = (start, end, typeOverride) => {
      const sliceStart = start === undefined ? 0 : Number(start);
      const sliceEnd = end === undefined ? undefined : Number(end);
      const rangeStat = () => {
        const s = stat();
        const len = s.size;
        let a = sliceStart < 0 ? len + sliceStart : sliceStart;
        let b = sliceEnd === undefined ? len : (sliceEnd < 0 ? len + sliceEnd : sliceEnd);
        a = Math.max(0, Math.min(len, a));
        b = Math.max(a, Math.min(len, b));
        return { offset: a, length: b - a };
      };
      const readSlice = () => {
        if (start === undefined && end === undefined) return __base64Decode(__host("fs_read_b64", { path: rawPath }));
        const r = rangeStat();
        return __base64Decode(__host("fs_read_b64", { path: rawPath, offset: r.offset, length: r.length }));
      };
      const file = {
        name: rawPath,
        get size() { return start === undefined && end === undefined ? stat().size : rangeStat().length; },
        get type() { return typeOverride || stat().mime || "application/octet-stream"; },
        exists: async () => stat().exists,
        text: async () => new TextDecoder().decode(readSlice()),
        json: async () => JSON.parse(new TextDecoder().decode(readSlice())),
        bytes: async () => readSlice(),
        arrayBuffer: async () => {
          const arr = readSlice();
          return arr.buffer.slice(arr.byteOffset, arr.byteOffset + arr.byteLength);
        },
        slice(a, b, type) {
          const nextType = typeof a === "string" ? a : typeof b === "string" ? b : typeof type === "string" ? type : typeOverride;
          const nextStart = typeof a === "number" ? sliceStart + (a < 0 ? Math.max(stat().size + a, 0) : a) : sliceStart;
          const nextEnd = typeof b === "number" ? sliceStart + (b < 0 ? Math.max(stat().size + b, 0) : b) : sliceEnd;
          return mark(make(nextStart, nextEnd, nextType));
        },
        delete: async () => { __host("fs_delete", { path: rawPath }); return true; },
        unlink: async () => { __host("fs_delete", { path: rawPath }); return true; },
        write: async (data) => __Bun.write(file, data),
      };
      return mark(file);
    };
    return make(undefined, undefined, undefined);
  },
  async write(dest, data, options) {
    options = options || {};
    if (Object.prototype.hasOwnProperty.call(options, "mode"))
      throw new Error('Bun.write does not support the "mode" option in Code Mode. Supported options: createPath.');
    const createPath = options.createPath !== false;
    let payload;
    if (typeof data === "string") payload = { encoding: "text", value: data };
    else if (data instanceof Uint8Array) payload = { encoding: "base64", value: __base64Encode(data) };
    else if (data instanceof ArrayBuffer) payload = { encoding: "base64", value: __base64Encode(new Uint8Array(data)) };
    else if (data && typeof data.arrayBuffer === "function") {
      const buf = await data.arrayBuffer();
      payload = { encoding: "base64", value: __base64Encode(new Uint8Array(buf)) };
    } else payload = { encoding: "text", value: String(data) };
    const target = typeof dest === "string" ? dest : (dest && dest.name ? dest.name : String(dest));
    return __host("fs_write", { path: target, data: payload, createPath });
  },
  Glob: class BunGlob {
    constructor(pattern) {
      this.pattern = String(pattern);
    }
    scanSync(options) {
      options = options || {};
      if (options.followSymlinks) throw new TypeError("Bun.Glob.scan does not support followSymlinks");
      return __host("glob", {
        pattern: this.pattern,
        cwd: options.cwd || ".",
        dot: options.dot === true,
        onlyFiles: options.onlyFiles !== false,
        absolute: options.absolute === true,
      });
    }
    scan(options) {
      try { return Promise.resolve(this.scanSync(options)); }
      catch (e) { return Promise.reject(e); }
    }
    match(path) {
      return __host("glob_match", { pattern: this.pattern, path: String(path) });
    }
  },
};
__Bun.writeSync = null;
if (__config.full) globalThis.Bun = __Bun;
globalThis.require = function(name) {
  if (name === "path" || name === "node:path" || name === "path/posix") return __posix;
  if (name === "path/win32") return __win32;
  if (name === "bun") {
    if (!__config.full) throw new Error('Cannot import "bun" in Code Mode without full_codemode.');
    return __Bun;
  }
  throw new Error('Cannot import "' + String(name) + '": imports are not available in Code Mode.');
};

if (__config.agents) {
  const __agentRun = { stopped: undefined };
  const __agentWorkers = new Set();
  async function __hostRaw(kind, payload) {
    let raw;
    try {
      raw = __hostCall(kind, JSON.stringify(payload === undefined ? null : payload));
    } catch (e) {
      return { ok: false, error: String(e && e.message ? e.message : e) };
    }
    try {
      return JSON.parse(String(raw));
    } catch (e) {
      return { ok: false, error: "Invalid host response" };
    }
  }
  function __agentOpts(name, value, keys) {
    if (value === undefined) return {};
    const all = keys.join(", ");
    if (value === null || typeof value !== "object" || Array.isArray(value)) {
      throw new TypeError(name + "() options are invalid (valid options: " + all + ").");
    }
    for (const key of Object.keys(value)) {
      if (keys.indexOf(key) === -1) {
        throw new TypeError(name + "() options are invalid (valid options: " + all + "): Unknown option " + key);
      }
    }
    for (const key of ["agent", "model", "label", "system"]) {
      if (value[key] !== undefined && typeof value[key] !== "string") {
        throw new TypeError(name + "() options are invalid (valid options: " + all + "): " + key + " must be a string");
      }
    }
    if (value.retries !== undefined) {
      if (typeof value.retries !== "number" || !Number.isInteger(value.retries) || value.retries < 0 || value.retries > 3) {
        throw new TypeError(name + "() options are invalid (valid options: " + all + "): retries must be an integer between 0 and 3");
      }
    }
    if (value.schema !== undefined && (value.schema === null || typeof value.schema !== "object" || Array.isArray(value.schema))) {
      throw new TypeError(name + "(): schema must be a JSON Schema object.");
    }
    return value;
  }
  function __agentPrompt(name, prompt) {
    if (typeof prompt !== "string" || prompt.trim() === "") {
      throw new TypeError(name + "(prompt, options?) needs a non-empty prompt string.");
    }
    return prompt;
  }
  function __agentSchema(name, schema) {
    if (schema === undefined) return undefined;
    if (schema === null || typeof schema !== "object" || Array.isArray(schema)) {
      throw new TypeError(name + "(): schema must be a JSON Schema object.");
    }
    return schema;
  }
  async function __agentInvoke(kind, op, payload, retries) {
    function stoppedMessage() {
      const prefix = kind === "llm" ? "llm()" : "agent()";
      return prefix + " was not started: an earlier call hit a limit (" + __agentRun.stopped + ").";
    }
    if (__agentRun.stopped !== undefined) throw new Error(stoppedMessage());
    let attempt = 0;
    while (true) {
      if (__agentRun.stopped !== undefined) throw new Error(stoppedMessage());
      const r = await __hostRaw(op, payload);
      if (r && r.ok) return r.value === undefined ? null : r.value;
      const message = r && r.error !== undefined ? String(r.error) : "call failed";
      if (r && r.limit) {
        if (__agentRun.stopped === undefined) __agentRun.stopped = message;
        throw new Error(message);
      }
      if (attempt < (retries || 0)) {
        attempt++;
        continue;
      }
      throw new Error(message);
    }
  }
  const agent = async function(prompt, options) {
    __agentPrompt("agent", prompt);
    const opts = __agentOpts("agent", options, ["agent", "model", "label", "schema", "retries"]);
    const schema = __agentSchema("agent", opts.schema);
    return await __agentInvoke("agent", "agent_run", {
      sessionID: __config.sessionID,
      prompt,
      agent: opts.agent,
      model: opts.model,
      label: opts.label,
      schema,
      retries: opts.retries === undefined ? 0 : opts.retries,
    }, 0);
  };
  agent.start = async function(options) {
    const opts = __agentOpts("agent.start", options === undefined ? {} : options, ["agent", "model", "label"]);
    const created = await __agentInvoke("agent", "worker_start", {
      sessionID: __config.sessionID,
      agent: opts.agent,
      model: opts.model,
      label: opts.label,
    }, 0);
    const id = created && created.id;
    const handle = {
      id,
      ask: async function(message, askOptions) {
        __agentPrompt("handle.ask", message);
        const ask = __agentOpts("handle.ask", askOptions, ["schema", "retries"]);
        const schema = __agentSchema("handle.ask", ask.schema);
        return await __agentInvoke("agent", "worker_ask", {
          sessionID: id,
          message,
          schema,
        }, ask.retries === undefined ? 0 : ask.retries);
      },
      jobs: async function() {
        const r = await __hostRaw("worker_jobs", { sessionID: id });
        if (!r || !r.ok) throw new Error(r && r.error ? String(r.error) : "call failed");
        return r.value === undefined ? [] : r.value;
      },
      stop: async function() {
        const r = await __hostRaw("worker_stop", { sessionID: id });
        if (!r || !r.ok) throw new Error(r && r.error ? String(r.error) : "call failed");
        return undefined;
      },
      close: async function() {
        try {
          const r = await __hostRaw("worker_close", { sessionID: id });
          if (!r || !r.ok) throw new Error(r && r.error ? String(r.error) : "call failed");
          return undefined;
        } finally {
          __agentWorkers.delete(id);
        }
      },
    };
    __agentWorkers.add(id);
    return handle;
  };
  const llm = async function(prompt, options) {
    __agentPrompt("llm", prompt);
    const opts = __agentOpts("llm", options, ["model", "system", "label", "schema", "retries"]);
    const schema = __agentSchema("llm", opts.schema);
    return await __agentInvoke("llm", "llm", {
      sessionID: __config.sessionID,
      prompt,
      system: opts.system,
      model: opts.model,
      label: opts.label,
      schema,
    }, opts.retries === undefined ? 0 : opts.retries);
  };
  globalThis.agent = agent;
  globalThis.llm = llm;
  globalThis.__opencode_reset_agents = function() {
    __agentRun.stopped = undefined;
    return undefined;
  };
  globalThis.__opencode_cleanup_agents = function() {
    for (const id of Array.from(__agentWorkers)) {
      try { __host("worker_close", { sessionID: id }); } catch (_) {}
      __agentWorkers.delete(id);
    }
    return undefined;
  };
}

// ---------------------------------------------------------------------------
// Persistent REPL state snapshot (JSON-safe values + function/class source).
// ---------------------------------------------------------------------------
globalThis.__opencode_baseline_globals = new Set(
  Object.getOwnPropertyNames(globalThis).filter(
    (name) => !name.startsWith("__opencode") && name !== "inputs",
  ),
);
function __replEncode(value, seen, depth) {
  if (value === undefined) return { kind: "undefined" };
  if (value === null) return { kind: "json", value: null };
  const type = typeof value;
  if (type === "boolean" || type === "string") return { kind: "json", value };
  if (type === "number") {
    if (Number.isFinite(value)) return { kind: "json", value };
    if (Number.isNaN(value)) return { kind: "special", value: "NaN" };
    return { kind: "special", value: value > 0 ? "Infinity" : "-Infinity" };
  }
  if (type === "bigint") return { kind: "bigint", value: value.toString() };
  if (type === "symbol") return undefined;
  if (type === "function") {
    let source;
    try {
      source = Function.prototype.toString.call(value);
    } catch (_) {
      return undefined;
    }
    if (!source || source.indexOf("[native code]") >= 0) return undefined;
    return { kind: "function", source };
  }
  if (value instanceof Date) return { kind: "date", value: value.toISOString() };
  if (value instanceof RegExp) return { kind: "regexp", source: value.source, flags: value.flags };
  if (typeof value.then === "function") return undefined;
  if (seen.has(value) || depth > 24) return undefined;
  seen.add(value);
  try {
    if (Array.isArray(value)) {
      const items = [];
      for (const item of value) {
        const encoded = __replEncode(item, seen, depth + 1);
        if (encoded === undefined) return undefined;
        items.push(encoded);
      }
      return { kind: "array", items };
    }
    if (value instanceof Map) {
      const entries = [];
      for (const [key, item] of value.entries()) {
        const ek = __replEncode(key, seen, depth + 1);
        const ev = __replEncode(item, seen, depth + 1);
        if (ek === undefined || ev === undefined) return undefined;
        entries.push([ek, ev]);
      }
      return { kind: "map", entries };
    }
    if (value instanceof Set) {
      const values = [];
      for (const item of value.values()) {
        const ev = __replEncode(item, seen, depth + 1);
        if (ev === undefined) return undefined;
        values.push(ev);
      }
      return { kind: "set", values };
    }
    if (type === "object") {
      const proto = Object.getPrototypeOf(value);
      if (proto !== Object.prototype && proto !== null) return undefined;
      const entries = [];
      for (const key of Object.keys(value)) {
        const encoded = __replEncode(value[key], seen, depth + 1);
        if (encoded === undefined) return undefined;
        entries.push([key, encoded]);
      }
      return { kind: "object", entries };
    }
  } finally {
    seen.delete(value);
  }
  return undefined;
}
function __replDecode(encoded) {
  if (!encoded || typeof encoded !== "object") return undefined;
  switch (encoded.kind) {
    case "undefined":
      return undefined;
    case "json":
      return encoded.value;
    case "special":
      return encoded.value === "NaN" ? NaN : encoded.value === "Infinity" ? Infinity : -Infinity;
    case "bigint":
      return BigInt(encoded.value);
    case "date":
      return new Date(encoded.value);
    case "regexp":
      return new RegExp(encoded.source, encoded.flags || "");
    case "array":
      return (encoded.items || []).map(__replDecode);
    case "object": {
      const out = {};
      for (const entry of encoded.entries || []) out[entry[0]] = __replDecode(entry[1]);
      return out;
    }
    case "map":
      return new Map((encoded.entries || []).map((entry) => [__replDecode(entry[0]), __replDecode(entry[1])]));
    case "set":
      return new Set((encoded.values || []).map(__replDecode));
    case "function":
      return new Function("return (" + encoded.source + ")")();
  }
  return undefined;
}
globalThis.__opencode_restore_repl = function(snapshotText) {
  let state;
  try {
    state = JSON.parse(String(snapshotText || "{}"));
  } catch (_) {
    return false;
  }
  if (!state || !Array.isArray(state.bindings)) return false;
  for (const item of state.bindings) {
    if (!item || typeof item.name !== "string") continue;
    try {
      globalThis[item.name] = __replDecode(item);
    } catch (_) {}
  }
  return true;
};
globalThis.__opencode_capture_repl = function() {
  const baseline = globalThis.__opencode_baseline_globals || new Set();
  const bindings = [];
  const names = Object.getOwnPropertyNames(globalThis).sort();
  for (const name of names) {
    if (name === "globalThis" || name === "inputs" || name.startsWith("__opencode") || baseline.has(name)) continue;
    let value;
    try {
      value = globalThis[name];
    } catch (_) {
      continue;
    }
    const encoded = __replEncode(value, new Set(), 0);
    if (encoded === undefined) continue;
    encoded.name = name;
    bindings.push(encoded);
  }
  try {
    return JSON.stringify({ bindings });
  } catch (_) {
    return "{}";
  }
};
"##;

fn preprocess_imports(code: &str, full: bool) -> String {
    let mut out = String::with_capacity(code.len());
    for line in code.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("import ") && !trimmed.starts_with("import(") {
            if let Some(from_at) = trimmed.rfind(" from ") {
                let clause = trimmed["import ".len()..from_at].trim();
                let module = trimmed[from_at + " from ".len()..].trim().trim_end_matches(';').trim();
                let module = module.trim_matches('"').trim_matches('\'');
                if module == "path" || module == "node:path" || module == "path/posix" || module == "path/win32" || module == "bun" {
                    let binding = if module == "bun" {
                        if full { "Bun" } else { "null" }
                    } else if module == "path/win32" {
                        "path.win32"
                    } else {
                        "path"
                    };
                    if clause.starts_with('{') {
                        let rest = clause.trim_start_matches('{').trim_end_matches('}');
                        let pairs: Vec<String> = rest
                            .split(',')
                            .filter_map(|piece| {
                                let piece = piece.trim();
                                if piece.is_empty() {
                                    return None;
                                }
                                if let Some((orig, alias)) = piece.split_once(" as ") {
                                    Some(format!("{}: {}", orig.trim(), alias.trim()))
                                } else {
                                    Some(piece.to_string())
                                }
                            })
                            .collect();
                        out.push_str(&format!("const {{ {} }} = {};\n", pairs.join(", "), binding));
                    } else if let Some(rest) = clause.strip_prefix("* as ") {
                        out.push_str(&format!("const {} = {};\n", rest.trim(), binding));
                    } else {
                        out.push_str(&format!("const {} = {};\n", clause.trim(), binding));
                    }
                    continue;
                }
                out.push_str(&format!(
                    "throw new Error('Cannot import \"{}\": imports are not available in Code Mode.');\n",
                    module.replace('\'', "\\'")
                ));
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !code.ends_with('\n') {
        // preserve trailing line shape; harmless extra newline is fine for JS
    }
    out
}

/// Whether the program contains a top-level `return` keyword (outside
/// strings/comments/templates and nested blocks). Programs with an explicit
/// return are wrapped in an async function; others run as async scripts so
/// the final expression's completion value is the result.
fn has_top_level_return(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut template_stack: Vec<i32> = Vec::new();
    let mut last_ident = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' | b'"' => {
                let quote = b;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                last_ident.clear();
            }
            b'`' => {
                i += 1;
                let mut nested = 0i32;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                        nested += 1;
                        template_stack.push(depth);
                        depth += 1;
                        i += 2;
                        break;
                    }
                    if bytes[i] == b'`' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if nested > 0 {
                    continue;
                }
                last_ident.clear();
            }
            b'{' | b'(' | b'[' => {
                depth += 1;
                i += 1;
                last_ident.clear();
            }
            b'}' | b')' | b']' => {
                depth = (depth - 1).max(0);
                if b == b'}' && template_stack.last() == Some(&depth) {
                    template_stack.pop();
                    i += 1;
                    // resume template literal
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b'`' {
                            i += 1;
                            break;
                        }
                        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                            template_stack.push(depth);
                            depth += 1;
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    last_ident.clear();
                    continue;
                }
                i += 1;
                last_ident.clear();
            }
            _ if b.is_ascii_alphabetic() || b == b'_' || b == b'$' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                    i += 1;
                }
                let ident = &code[start..i];
                if ident == "return" && depth == 0 {
                    return true;
                }
                last_ident = ident.to_string();
            }
            _ => {
                let _ = &last_ident;
                i += 1;
            }
        }
    }
    false
}

struct JsProgramResult {
    kind: String,
    raw: Option<String>,
    error: Option<String>,
    logs: Vec<String>,
    warnings: Vec<String>,
    snapshot: Option<String>,
}

fn js_stringify_exception<'js>(ctx: &rquickjs::Ctx<'js>, exception: &rquickjs::Exception<'js>) -> String {
    let message = exception.message().unwrap_or_else(|| "Error".to_string());
    let stack = exception.stack().unwrap_or_default();
    let mut out = message;
    if stack.contains("<program>") {
        if let Some(at) = stack.find("    at ") {
            out.push('\n');
            out.push_str(&stack[at..]);
        }
    }
    // Normalize QuickJS' `<eval_script>` file name.
    let _ = ctx;
    out.replace("<eval_script>", "<program>")
}

fn js_value_to_string<'js>(ctx: &rquickjs::Ctx<'js>, value: &rquickjs::Value<'js>) -> String {
    if let Some(exception) = value.as_exception() {
        return js_stringify_exception(ctx, exception);
    }
    ctx.json_stringify(value.clone())
        .ok()
        .flatten()
        .and_then(|s| s.to_string().ok())
        .unwrap_or_else(|| format!("{value:?}"))
}

fn extract_error(ctx: &rquickjs::Ctx<'_>) -> String {
    let caught = ctx.catch();
    if let Some(exception) = caught.as_exception() {
        return js_stringify_exception(ctx, exception);
    }
    if let Some(object) = caught.as_object() {
        if let Ok(message) = object.get::<_, String>("message") {
            let stack = object.get::<_, Option<String>>("stack").ok().flatten().unwrap_or_default();
            if let Some(at) = stack.find("    at ") {
                return format!("{message}\n{}", stack[at..].replace("<eval_script>", "<program>"));
            }
            return message;
        }
    }
    js_value_to_string(ctx, &caught)
}

fn split_location(message: &str) -> (String, Option<(usize, usize)>) {
    if let Some(pos) = message.find("\n    at ") {
        let head = message[..pos].trim_end().to_string();
        let tail = &message[pos..];
        let loc = tail.split("<program>:").nth(1).and_then(|rest| {
            let mut parts = rest.split(|ch: char| !ch.is_ascii_digit());
            let line = parts.next()?.parse::<usize>().ok()?;
            let col = parts.next()?.parse::<usize>().ok()?;
            Some((line, col))
        });
        (head, loc)
    } else {
        (message.trim_end().to_string(), None)
    }
}

fn format_syntax_error(raw: &str, source: &str) -> String {
    let (head, loc) = split_location(raw);
    let mut message = if head.starts_with("SyntaxError:") || head.starts_with("TypeError:") {
        head
    } else {
        format!("SyntaxError: {head}")
    };
    if !message.contains("Code must be plain JavaScript written as a program body.") {
        if !message.ends_with('.') {
            message.push('.');
        }
        message.push_str(" Code must be plain JavaScript written as a program body.");
    }
    if let Some((line, col)) = loc {
        message.push_str(&format!("\n    at <program>:{line}:{col}"));
        let lines: Vec<&str> = source.split('\n').collect();
        if line >= 1 && line <= lines.len() {
            let start = line.saturating_sub(1).max(1);
            message.push_str("\n\n");
            for n in start..=line {
                let prefix = if n == line { "> " } else { "  " };
                message.push_str(&format!("{prefix}{n} | {}\n", lines[n - 1]));
            }
            let carets = " ".repeat(col.saturating_sub(1).min(200));
            message.push_str(&format!("    | {carets}^"));
        }
    }
    message
}

fn format_runtime_error(raw: &str) -> String {
    let (head, loc) = split_location(raw);
    let mut message = if head.starts_with("Error:") || head.contains("Error:") {
        head
    } else {
        format!("Error: {head}")
    };
    if let Some((line, col)) = loc {
        let stack = raw
            .lines()
            .find(|line| line.contains("<program>"))
            .map(str::to_string)
            .unwrap_or_else(|| format!("    at <program>:{line}:{col}"));
        message.push('\n');
        message.push_str(&stack.replace("<eval> ", ""));
    }
    message
}

fn evaluate_program(code: &str, config: Value, bridge: HostBridge) -> JsProgramResult {
    let runtime = match rquickjs::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            return JsProgramResult {
                kind: "error".into(),
                raw: None,
                error: Some(format!("Code Mode runtime failed: {error}")),
                logs: Vec::new(),
                warnings: Vec::new(),
                snapshot: None,
            };
        }
    };
    runtime.set_memory_limit(256 * 1024 * 1024);
    runtime.set_max_stack_size(4 * 1024 * 1024);
    let context = match rquickjs::Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            return JsProgramResult {
                kind: "error".into(),
                raw: None,
                error: Some(format!("Code Mode context failed: {error}")),
                logs: Vec::new(),
                warnings: Vec::new(),
                snapshot: None,
            };
        }
    };
    context.with(|ctx| {
        let host_call = match rquickjs::Function::new(ctx.clone(), move |kind: String, payload: String| -> String {
            bridge.call(kind, payload)
        }) {
            Ok(function) => function,
            Err(error) => {
                return JsProgramResult {
                    kind: "error".into(),
                    raw: None,
                    error: Some(format!("Code Mode host bridge failed: {error}")),
                    logs: Vec::new(),
                    warnings: Vec::new(),
                    snapshot: None,
                };
            }
        };
        if let Err(error) = ctx.globals().set("__hostCall", host_call) {
            return JsProgramResult {
                kind: "error".into(),
                raw: None,
                error: Some(format!("Code Mode host bridge failed: {error}")),
                logs: Vec::new(),
                warnings: Vec::new(),
                snapshot: None,
            };
        }
        let config_json = serde_json::to_string(&config).unwrap_or_else(|_| "{}".to_string());
        let prelude = JS_PRELUDE.replace("__CONFIG__", &config_json);
        if let Err(error) = ctx.eval::<(), _>(prelude) {
            let caught = ctx.catch();
            return JsProgramResult {
                kind: "error".into(),
                raw: None,
                error: Some(format!("Code Mode prelude failed: {caught:?}")),
                logs: Vec::new(),
                warnings: Vec::new(),
                snapshot: None,
            };
        }
        // Capture console output after program execution.
        let capture_logs = |ctx: &rquickjs::Ctx<'_>| -> (Vec<String>, Vec<String>) {
            let logs = ctx
                .eval::<rquickjs::Value, _>("globalThis.__opencode_logs || []")
                .ok()
                .and_then(|value| ctx.json_stringify(value).ok().flatten())
                .and_then(|s| s.to_string().ok())
                .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
                .map(|items| {
                    items
                        .into_iter()
                        .map(|item| item.as_str().map(str::to_string).unwrap_or_else(|| item.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let warnings = ctx
                .eval::<rquickjs::Value, _>("globalThis.__opencode_warnings || []")
                .ok()
                .and_then(|value| ctx.json_stringify(value).ok().flatten())
                .and_then(|s| s.to_string().ok())
                .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
                .map(|items| {
                    items
                        .into_iter()
                        .map(|item| item.as_str().map(str::to_string).unwrap_or_else(|| item.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            (logs, warnings)
        };

        let explicit_return = has_top_level_return(code);
        let mut options = rquickjs::context::EvalOptions::default();
        options.filename = Some("<program>".to_string());
        let eval_result: Result<rquickjs::Promise<'_>, rquickjs::Error> = if explicit_return {
            // Explicit `return` only parses inside a function; evaluate the
            // async IIFE as a normal expression so its promise is the value.
            let wrapped = format!("(async function __program__() {{\n{code}\n}})()");
            ctx.eval_with_options(wrapped.as_str(), options)
        } else {
            // Async eval supports top-level await and resolves to
            // `{ value: <last expression completion> }`.
            options.promise = true;
            ctx.eval_with_options(code, options)
        };
        let outcome: Result<(String, Option<String>), (String, bool)> = match eval_result {
            Ok(promise) => match promise.finish::<rquickjs::Value>() {
                Ok(value) => {
                    let value = if explicit_return {
                        value
                    } else if let Some(object) = value.as_object() {
                        object.get::<_, rquickjs::Value>("value").unwrap_or(value)
                    } else {
                        value
                    };
                    if value.is_undefined() {
                        Ok(("undefined".to_string(), None))
                    } else if value.is_null() {
                        Ok(("null".to_string(), Some("null".to_string())))
                    } else if let Some(text) = value.as_string() {
                        Ok(("string".to_string(), Some(text.to_string_lossy().unwrap_or_default())))
                    } else {
                        let stringified = ctx.json_stringify(value.clone()).ok().flatten().and_then(|s| s.to_string().ok());
                        match stringified {
                            Some(text) => Ok(("json".to_string(), Some(text))),
                            None => Ok(("undefined".to_string(), None)),
                        }
                    }
                }
                Err(error) => {
                    let message = if matches!(error, rquickjs::Error::Exception) {
                        format_runtime_error(&extract_error(&ctx))
                    } else if matches!(error, rquickjs::Error::WouldBlock) {
                        "QuickJS job queue would block (timers are not available in Code Mode)".to_string()
                    } else {
                        error.to_string()
                    };
                    Err((message, false))
                }
            },
            Err(error) => {
                let message = if matches!(error, rquickjs::Error::Exception) {
                    format_syntax_error(&extract_error(&ctx), code)
                } else {
                    error.to_string()
                };
                Err((message, true))
            }
        };
        // Close any agent.start() workers the script left open, on return or
        // error (upstream scope finalizers).
        let _ = ctx.eval::<rquickjs::Value, _>(
            "typeof globalThis.__opencode_cleanup_agents === 'function' ? globalThis.__opencode_cleanup_agents() : undefined",
        );
        let (logs, warnings) = capture_logs(&ctx);
        match outcome {
            Ok((kind, raw)) => JsProgramResult {
                kind,
                raw,
                error: None,
                logs,
                warnings,
                snapshot: None,
            },
            Err((error, _parse)) => JsProgramResult {
                kind: "error".into(),
                raw: None,
                error: Some(error),
                logs,
                warnings,
                snapshot: None,
            },
        }
    })
}

fn skip_js_string(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_js_line_comment(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_js_block_comment(bytes: &[u8], mut i: usize) -> usize {
    i += 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_js_template(bytes: &[u8], mut i: usize) -> usize {
    // `i` points just after the opening backtick.
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => return i + 1,
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => {
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'\'' | b'"' => i = skip_js_string(bytes, i, bytes[i]),
                        b'`' => i = skip_js_template(bytes, i + 1),
                        b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => i = skip_js_line_comment(bytes, i),
                        b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => i = skip_js_block_comment(bytes, i),
                        b'{' => {
                            depth += 1;
                            i += 1;
                        }
                        b'}' => {
                            depth -= 1;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

fn is_js_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_js_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn skip_js_ws(bytes: &[u8], mut i: usize) -> usize {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i = skip_js_line_comment(bytes, i);
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = skip_js_block_comment(bytes, i);
            continue;
        }
        break;
    }
    i
}

fn read_js_identifier(bytes: &[u8], i: usize) -> Option<(String, usize)> {
    if i >= bytes.len() || !is_js_ident_start(bytes[i]) {
        return None;
    }
    let mut end = i + 1;
    while end < bytes.len() && is_js_ident_char(bytes[end]) {
        end += 1;
    }
    Some((String::from_utf8_lossy(&bytes[i..end]).into_owned(), end))
}

fn scan_repl_statement_end(code: &str, start: usize) -> usize {
    let bytes = code.as_bytes();
    let mut i = start;
    let mut depth = 0i32;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => i = skip_js_string(bytes, i, bytes[i]),
            b'`' => i = skip_js_template(bytes, i + 1),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => i = skip_js_line_comment(bytes, i),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => i = skip_js_block_comment(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b';' if depth == 0 => return i + 1,
            b'\n' if depth == 0 => {
                let before = code[start..i].trim_end();
                let tail_cont = before.chars().last().is_some_and(|ch| "+-*/%?:&|,.<>=!".contains(ch));
                let next = code[i + 1..].trim_start();
                let head_cont = next.chars().next().is_some_and(|ch| "?.+-*/%&|".contains(ch));
                if !tail_cont && !head_cont {
                    return i;
                }
                i += 1;
            }
            _ => {
                if bytes[i] >= 128 {
                    i += code[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                } else {
                    i += 1;
                }
            }
        }
    }
    i
}

fn split_top_level(text: &str, needle: u8) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => i = skip_js_string(bytes, i, bytes[i]),
            b'`' => i = skip_js_template(bytes, i + 1),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => i = skip_js_line_comment(bytes, i),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => i = skip_js_block_comment(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b if b == needle && depth == 0 => {
                out.push(text[start..i].to_string());
                i += 1;
                start = i;
            }
            _ => {
                if bytes[i] >= 128 {
                    i += text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                } else {
                    i += 1;
                }
            }
        }
    }
    out.push(text[start..].to_string());
    out
}

fn find_top_level_assignment(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => i = skip_js_string(bytes, i, bytes[i]),
            b'`' => i = skip_js_template(bytes, i + 1),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => i = skip_js_line_comment(bytes, i),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => i = skip_js_block_comment(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b'=' if depth == 0 => {
                let prev = if i > 0 { bytes[i - 1] } else { 0 };
                let next = bytes.get(i + 1).copied().unwrap_or(0);
                if !matches!(prev, b'=' | b'!' | b'<' | b'>') && !matches!(next, b'=' | b'>') {
                    return Some(i);
                }
                i += 1;
            }
            _ => {
                if bytes[i] >= 128 {
                    i += text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                } else {
                    i += 1;
                }
            }
        }
    }
    None
}

fn rewrite_pattern_target(pattern: &str) -> Option<String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if let Some((name, end)) = read_js_identifier(bytes, 0)
        && end == bytes.len()
    {
        return Some(format!("globalThis.{name}"));
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut parts: Vec<String> = Vec::new();
        for item in split_top_level(inner, b',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            if let Some(rest) = item.strip_prefix("...") {
                parts.push(format!("...{}", rewrite_pattern_target(rest)?));
                continue;
            }
            if let Some(colon) = find_top_level_assignment(item).filter(|_| false) {
                let _ = colon;
            }
            // Find a top-level colon (outside nested patterns/expressions).
            let mut colon_at = None;
            let mut depth = 0i32;
            let ib = item.as_bytes();
            let mut i = 0usize;
            while i < ib.len() {
                match ib[i] {
                    b'\'' | b'"' => i = skip_js_string(ib, i, ib[i]),
                    b'`' => i = skip_js_template(ib, i + 1),
                    b'(' | b'[' | b'{' => {
                        depth += 1;
                        i += 1;
                    }
                    b')' | b']' | b'}' => {
                        depth = (depth - 1).max(0);
                        i += 1;
                    }
                    b':' if depth == 0 => {
                        colon_at = Some(i);
                        break;
                    }
                    _ => i += 1,
                }
            }
            if let Some(colon) = colon_at {
                let key = item[..colon].trim();
                let value = item[colon + 1..].trim();
                let rewritten = if let Some(eq) = find_top_level_assignment(value) {
                    let target = rewrite_pattern_target(value[..eq].trim())?;
                    format!("{target} = {}", value[eq + 1..].trim())
                } else {
                    rewrite_pattern_target(value)?
                };
                parts.push(format!("{key}: {rewritten}"));
            } else if let Some(eq) = find_top_level_assignment(item) {
                let target = rewrite_pattern_target(item[..eq].trim())?;
                parts.push(format!("{}: {target} = {}", item[..eq].trim(), item[eq + 1..].trim()));
            } else if let Some((name, end)) = read_js_identifier(ib, 0)
                && end == ib.len()
            {
                parts.push(format!("{name}: globalThis.{name}"));
            } else {
                return None;
            }
        }
        return Some(format!("{{ {} }}", parts.join(", ")));
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut parts: Vec<String> = Vec::new();
        for item in split_top_level(inner, b',') {
            let item = item.trim();
            if item.is_empty() {
                parts.push(String::new());
                continue;
            }
            if let Some(rest) = item.strip_prefix("...") {
                parts.push(format!("...{}", rewrite_pattern_target(rest)?));
                continue;
            }
            if let Some(eq) = find_top_level_assignment(item) {
                let target = rewrite_pattern_target(item[..eq].trim())?;
                parts.push(format!("{target} = {}", item[eq + 1..].trim()));
            } else if let Some(rewritten) = rewrite_pattern_target(item) {
                parts.push(rewritten);
            } else {
                parts.push(item.to_string());
            }
        }
        return Some(format!("[{}]", parts.join(", ")));
    }
    None
}

fn rewrite_repl_declaration(decl: &str) -> Option<String> {
    let body = decl.trim().trim_end_matches(';');
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for declarator in split_top_level(trimmed, b',') {
        let declarator = declarator.trim();
        if declarator.is_empty() {
            continue;
        }
        if let Some(eq) = find_top_level_assignment(declarator) {
            let pattern = declarator[..eq].trim();
            let init = declarator[eq + 1..].trim();
            let rewritten = rewrite_pattern_target(pattern)?;
            if rewritten.starts_with("globalThis.") {
                out.push(format!("{rewritten} = {init}"));
            } else {
                out.push(format!("({rewritten} = {init})"));
            }
        } else if let Some(rewritten) = rewrite_pattern_target(declarator) {
            if rewritten.starts_with("globalThis.") {
                out.push(format!("{rewritten} = undefined"));
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(out.join("; ") + ";")
}

fn transform_repl_declarations(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = String::with_capacity(code.len() + 64);
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut prev_sig: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' => {
                let end = skip_js_string(bytes, i, b);
                out.push_str(&code[i..end]);
                prev_sig = Some(0);
                i = end;
            }
            b'`' => {
                let end = skip_js_template(bytes, i + 1);
                out.push_str(&code[i..end]);
                prev_sig = Some(0);
                i = end;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                let end = skip_js_line_comment(bytes, i);
                out.push_str(&code[i..end]);
                i = end;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                let end = skip_js_block_comment(bytes, i);
                out.push_str(&code[i..end]);
                i = end;
            }
            b'{' | b'(' | b'[' => {
                depth += 1;
                out.push(b as char);
                prev_sig = Some(b);
                i += 1;
            }
            b'}' | b')' | b']' => {
                depth = (depth - 1).max(0);
                out.push(b as char);
                prev_sig = Some(b);
                i += 1;
            }
            _ if is_js_ident_start(b) => {
                let (ident, end) = read_js_identifier(bytes, i).unwrap_or((String::new(), i + 1));
                let after_ident = end;
                let can_declare = depth == 0 && prev_sig != Some(b'.');
                if can_declare && (ident == "const" || ident == "let" || ident == "var") {
                    let stmt_end = scan_repl_statement_end(code, after_ident);
                    let decl = &code[after_ident..stmt_end];
                    let newlines = decl.matches('\n').count();
                    if let Some(rewritten) = rewrite_repl_declaration(decl) {
                        out.push_str(&rewritten);
                        for _ in 0..newlines {
                            out.push('\n');
                        }
                        prev_sig = Some(b';');
                        i = stmt_end;
                        continue;
                    }
                }
                if can_declare && (ident == "async" || ident == "function") {
                    let mut j = after_ident;
                    let mut async_prefix = false;
                    if ident == "async" {
                        j = skip_js_ws(bytes, j);
                        if let Some((next_ident, next_end)) = read_js_identifier(bytes, j)
                            && next_ident == "function"
                        {
                            async_prefix = true;
                            j = skip_js_ws(bytes, next_end);
                        } else {
                            out.push_str(&ident);
                            prev_sig = Some(b'c');
                            i = after_ident;
                            continue;
                        }
                    } else {
                        j = skip_js_ws(bytes, j);
                    }
                    let mut star = false;
                    if j < bytes.len() && bytes[j] == b'*' {
                        star = true;
                        j = skip_js_ws(bytes, j + 1);
                    }
                    if let Some((name, name_end)) = read_js_identifier(bytes, j) {
                        out.push_str("globalThis.");
                        out.push_str(&name);
                        out.push_str(" = ");
                        if async_prefix {
                            out.push_str("async ");
                        }
                        out.push_str(if star { "function* " } else { "function " });
                        out.push_str(&name);
                        prev_sig = Some(0);
                        i = name_end;
                        continue;
                    }
                }
                if can_declare && ident == "class" {
                    let j = skip_js_ws(bytes, after_ident);
                    if let Some((name, name_end)) = read_js_identifier(bytes, j) {
                        out.push_str("globalThis.");
                        out.push_str(&name);
                        out.push_str(" = class ");
                        out.push_str(&name);
                        prev_sig = Some(0);
                        i = name_end;
                        continue;
                    }
                }
                out.push_str(&ident);
                prev_sig = Some(0);
                i = after_ident;
            }
            _ => {
                if b >= 128 {
                    let len = code[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                    out.push_str(&code[i..i + len]);
                    prev_sig = Some(0);
                    i += len;
                } else {
                    out.push(b as char);
                    if !b.is_ascii_whitespace() {
                        prev_sig = Some(b);
                    }
                    i += 1;
                }
            }
        }
    }
    out
}

fn capture_js_logs(ctx: &rquickjs::Ctx<'_>) -> (Vec<String>, Vec<String>) {
    let read = |expr: &str| -> Vec<String> {
        ctx.eval::<rquickjs::Value, _>(expr)
            .ok()
            .and_then(|value| ctx.json_stringify(value).ok().flatten())
            .and_then(|s| s.to_string().ok())
            .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
            .map(|items| {
                items
                    .into_iter()
                    .map(|item| item.as_str().map(str::to_string).unwrap_or_else(|| item.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    (
        read("globalThis.__opencode_logs || []"),
        read("globalThis.__opencode_warnings || []"),
    )
}

fn eval_program_in_ctx(ctx: &rquickjs::Ctx<'_>, code: &str) -> JsProgramResult {
    let explicit_return = has_top_level_return(code);
    let mut options = rquickjs::context::EvalOptions::default();
    options.filename = Some("<program>".to_string());
    let eval_result: Result<rquickjs::Promise<'_>, rquickjs::Error> = if explicit_return {
        let wrapped = format!("(async function __program__() {{\n{code}\n}})()");
        ctx.eval_with_options(wrapped.as_str(), options)
    } else {
        options.promise = true;
        ctx.eval_with_options(code, options)
    };
    let outcome: Result<(String, Option<String>), String> = match eval_result {
        Ok(promise) => match promise.finish::<rquickjs::Value>() {
            Ok(value) => {
                let value = if explicit_return {
                    value
                } else if let Some(object) = value.as_object() {
                    object.get::<_, rquickjs::Value>("value").unwrap_or(value)
                } else {
                    value
                };
                if value.is_undefined() {
                    Ok(("undefined".to_string(), None))
                } else if value.is_null() {
                    Ok(("null".to_string(), Some("null".to_string())))
                } else if let Some(text) = value.as_string() {
                    Ok(("string".to_string(), Some(text.to_string_lossy().unwrap_or_default())))
                } else {
                    let stringified = ctx.json_stringify(value.clone()).ok().flatten().and_then(|s| s.to_string().ok());
                    match stringified {
                        Some(text) => Ok(("json".to_string(), Some(text))),
                        None => Ok(("undefined".to_string(), None)),
                    }
                }
            }
            Err(error) => {
                let message = if matches!(error, rquickjs::Error::Exception) {
                    format_runtime_error(&extract_error(ctx))
                } else if matches!(error, rquickjs::Error::WouldBlock) {
                    "QuickJS job queue would block (timers are not available in Code Mode)".to_string()
                } else {
                    error.to_string()
                };
                Err(message)
            }
        },
        Err(error) => {
            let message = if matches!(error, rquickjs::Error::Exception) {
                format_syntax_error(&extract_error(ctx), code)
            } else {
                error.to_string()
            };
            Err(message)
        }
    };
    let _ = ctx.eval::<rquickjs::Value, _>(
        "typeof globalThis.__opencode_cleanup_agents === 'function' ? globalThis.__opencode_cleanup_agents() : undefined",
    );
    let (logs, warnings) = capture_js_logs(ctx);
    match outcome {
        Ok((kind, raw)) => JsProgramResult {
            kind,
            raw,
            error: None,
            logs,
            warnings,
            snapshot: None,
        },
        Err(error) => JsProgramResult {
            kind: "error".into(),
            raw: None,
            error: Some(error),
            logs,
            warnings,
            snapshot: None,
        },
    }
}

fn repl_thread_main(rx: std_mpsc::Receiver<ReplRequest>) {
    let runtime = match rquickjs::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            while let Ok(request) = rx.recv() {
                let _ = request
                    .reply
                    .send(error_program_result(format!("Code Mode runtime failed: {error}")));
            }
            return;
        }
    };
    runtime.set_memory_limit(256 * 1024 * 1024);
    runtime.set_max_stack_size(4 * 1024 * 1024);
    let context = match rquickjs::Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            while let Ok(request) = rx.recv() {
                let _ = request
                    .reply
                    .send(error_program_result(format!("Code Mode context failed: {error}")));
            }
            return;
        }
    };
    let mut initialized = false;
    while let Ok(request) = rx.recv() {
        let ReplRequest {
            program,
            config,
            bridge,
            initial_snapshot,
            reply,
        } = request;
        let result = context.with(|ctx| {
            let host_call = match rquickjs::Function::new(ctx.clone(), move |kind: String, payload: String| -> String {
                bridge.call(kind, payload)
            }) {
                Ok(function) => function,
                Err(error) => return error_program_result(format!("Code Mode host bridge failed: {error}")),
            };
            if let Err(error) = ctx.globals().set("__hostCall", host_call) {
                return error_program_result(format!("Code Mode host bridge failed: {error}"));
            }
            if !initialized {
                let config_json = serde_json::to_string(&config).unwrap_or_else(|_| "{}".to_string());
                let prelude = JS_PRELUDE.replace("__CONFIG__", &config_json);
                if let Err(error) = ctx.eval::<(), _>(prelude) {
                    let caught = ctx.catch();
                    return error_program_result(format!("Code Mode prelude failed: {caught:?}"));
                }
                if let Some(snapshot) = initial_snapshot.as_deref() {
                    let literal = serde_json::to_string(snapshot).unwrap_or_else(|_| "\"{}\"".to_string());
                    let _ = ctx.eval::<rquickjs::Value, _>(format!("globalThis.__opencode_restore_repl({literal})"));
                }
                initialized = true;
            } else {
                let _ = ctx.eval::<(), _>(
                    "if (globalThis.__opencode_logs) globalThis.__opencode_logs.length = 0;\n\
                     if (globalThis.__opencode_warnings) globalThis.__opencode_warnings.length = 0;\n\
                     if (globalThis.__opencode_reset_agents) globalThis.__opencode_reset_agents();",
                );
            }
            match config.get("inputs") {
                Some(value) if !value.is_null() => {
                    let literal = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
                    let _ = ctx.eval::<(), _>(format!("globalThis.inputs = {literal};").as_str());
                }
                _ => {
                    let _ = ctx.eval::<(), _>("delete globalThis.inputs;");
                }
            }
            let transformed = transform_repl_declarations(&program);
            let mut result = eval_program_in_ctx(&ctx, &transformed);
            let snapshot = ctx
                .eval::<rquickjs::Value, _>("globalThis.__opencode_capture_repl()")
                .ok()
                .and_then(|value| value.as_string().and_then(|s| s.to_string().ok()));
            result.snapshot = snapshot;
            result
        });
        let _ = reply.send(result);
    }
}

fn repl_sender(key: &str, location: &str) -> Result<std_mpsc::Sender<ReplRequest>, String> {
    let mut map = REPL_HANDLES.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(handle) = map.get(key) {
        return Ok(handle.tx.clone());
    }
    let (tx, rx) = std_mpsc::channel::<ReplRequest>();
    std::thread::Builder::new()
        .name("codemode-repl".to_string())
        .spawn(move || repl_thread_main(rx))
        .map_err(|error| format!("failed to start Code Mode REPL: {error}"))?;
    map.insert(
        key.to_string(),
        ReplHandle {
            tx: tx.clone(),
            location: location.to_string(),
        },
    );
    Ok(tx)
}

fn evaluate_repl_program(
    key: &str,
    location: &str,
    program: String,
    config: Value,
    bridge: HostBridge,
    initial_snapshot: Option<String>,
) -> JsProgramResult {
    let (reply_tx, reply_rx) = std_mpsc::channel();
    let request = ReplRequest {
        program,
        config,
        bridge,
        initial_snapshot,
        reply: reply_tx,
    };
    let tx = match repl_sender(key, location) {
        Ok(tx) => tx,
        Err(error) => return error_program_result(error),
    };
    let mut request = Some(request);
    match tx.send(request.take().expect("request present")) {
        Ok(()) => {}
        Err(_) => {
            REPL_HANDLES.lock().unwrap_or_else(|error| error.into_inner()).remove(key);
            let tx = match repl_sender(key, location) {
                Ok(tx) => tx,
                Err(error) => return error_program_result(error),
            };
            // Resending the same request requires reconstructing it; the
            // previous send only fails when the channel receiver is gone, so
            // the program is still intact in the failed SendError. Rebuild via
            // a fresh caller retry instead (rare crashed-thread case).
            let _ = tx;
            return error_program_result("Code Mode REPL thread was restarted; run the cell again");
        }
    }
    match reply_rx.recv() {
        Ok(result) => result,
        Err(_) => error_program_result("Code Mode REPL thread is unavailable"),
    }
}

fn format_value(kind: &str, raw: Option<&str>) -> String {
    match kind {
        "string" => raw.unwrap_or("").to_string(),
        "null" => "null".to_string(),
        "undefined" => "undefined".to_string(),
        _ => raw.unwrap_or("null").to_string(),
    }
}

fn call_line(row: &Value, limit: usize) -> String {
    let tool = row.get("tool").and_then(Value::as_str).unwrap_or("tool");
    let input = row.get("input").cloned().unwrap_or_else(|| json!({}));
    let text = input.to_string();
    let short = if text.chars().count() > limit {
        let mut cut: String = text.chars().take(limit).collect();
        cut.push('…');
        cut
    } else {
        text
    };
    format!("{tool}({short})")
}

fn format_result(result: &JsProgramResult, records: &[NestedRecord]) -> (String, bool) {
    let calls: Vec<Value> = records.iter().map(|r| r.to_output_value()).collect();
    let (output, error) = if result.kind == "error" {
        let base = result.error.clone().unwrap_or_else(|| "Error".to_string());
        let failed: Vec<&Value> = calls
            .iter()
            .filter(|call| call.get("status").and_then(Value::as_str) == Some("error"))
            .collect();
        let mut lines = vec![base];
        if failed.len() == 1 && calls.len() >= 2 {
            lines.push(String::new());
            lines.push(format!("Failed call: {}", call_line(failed[0], 300)));
        }
        let ran: Vec<&Value> = calls
            .iter()
            .filter(|call| matches!(call.get("status").and_then(Value::as_str), Some("completed" | "interrupted")))
            .collect();
        if !ran.is_empty() {
            lines.push(String::new());
            lines.push("Tool calls that already ran; a failed script doesn't undo them:".to_string());
            if ran.len() > 10 {
                lines.push(format!("- … {} earlier calls", ran.len() - 10));
            }
            for call in ran.iter().skip(ran.len().saturating_sub(10)) {
                let interrupted = call.get("status").and_then(Value::as_str) == Some("interrupted");
                lines.push(format!(
                    "- {}{}",
                    call_line(call, 150),
                    if interrupted {
                        " (interrupted; it may have partly run)"
                    } else {
                        ""
                    }
                ));
            }
        }
        (lines.join("\n").trim().to_string(), true)
    } else {
        (format_value(&result.kind, result.raw.as_deref()), false)
    };
    let warnings = if !result.warnings.is_empty() {
        Some(format!(
            "Warnings:\n{}",
            result
                .warnings
                .iter()
                .map(|item| format!("- {item}"))
                .collect::<Vec<_>>()
                .join("\n")
        ))
    } else {
        None
    };
    let logs = if !result.logs.is_empty() {
        Some(format!("Logs:\n{}", result.logs.join("\n")))
    } else {
        None
    };
    let value = if result.kind == "null" && (warnings.is_some() || logs.is_some()) {
        None
    } else {
        Some(output)
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(value) = value {
        if !value.is_empty() {
            parts.push(value);
        }
    }
    if let Some(warnings) = warnings {
        if !warnings.is_empty() {
            parts.push(warnings);
        }
    }
    if let Some(logs) = logs {
        if !logs.is_empty() {
            parts.push(logs);
        }
    }
    (parts.join("\n\n"), error)
}

/// Cap a nested call's input for display rows (upstream `ROW_STRING_CHARS` /
/// `ROW_PREVIEW_CHARS` / `ROW_BUDGET_CHARS`).
fn cap_input(input: &Value, shown: &mut usize) -> Option<Value> {
    fn cap_value(value: &Value, shown: &mut usize) -> Value {
        match value {
            Value::String(text) => {
                let limit = if *shown < 1_000_000 { 16_000 } else { 200 };
                let len = text.chars().count();
                *shown += len.min(limit);
                if len > limit {
                    let head: String = text.chars().take(limit).collect();
                    Value::String(format!("{head}… [{} more chars]", len - limit))
                } else {
                    value.clone()
                }
            }
            Value::Array(items) => Value::Array(items.iter().map(|item| cap_value(item, shown)).collect()),
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(key.clone(), cap_value(item, shown));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    match input {
        Value::Null => None,
        Value::Object(map) if map.is_empty() => None,
        Value::Object(_) => Some(cap_value(input, shown)),
        other => {
            let mut map = Map::new();
            map.insert("input".to_string(), cap_value(other, shown));
            Some(Value::Object(map))
        }
    }
}

fn error_outcome(message: String) -> ExecuteOutcome {
    ExecuteOutcome {
        output_text: message.clone(),
        tool_calls_metadata: Vec::new(),
        output_tool_calls: Vec::new(),
        files: Vec::new(),
        error: true,
        content: vec![json!({"type": "text", "text": message})],
        job_id: None,
    }
}

fn validate_program_syntax(code: &str) -> Result<(), String> {
    if code.trim().is_empty() {
        return Err(format_syntax_error("SyntaxError: Unexpected end of input", code));
    }
    let runtime = rquickjs::Runtime::new().map_err(|error| format!("Code Mode runtime failed: {error}"))?;
    let context = rquickjs::Context::full(&runtime).map_err(|error| format!("Code Mode context failed: {error}"))?;
    context.with(|ctx| {
        let wrapped = format!("(async function __program__() {{\n{code}\n}})");
        match ctx.eval::<rquickjs::Value, _>(wrapped.as_str()) {
            Ok(_) => Ok(()),
            Err(error) => {
                let raw = if matches!(error, rquickjs::Error::Exception) {
                    extract_error(&ctx)
                } else {
                    error.to_string()
                };
                Err(format_syntax_error(&raw, code))
            }
        }
    })
}

fn waited_label(timeout_ms: Option<u64>) -> String {
    match timeout_ms {
        None => "2 minutes".to_string(),
        Some(ms) if ms % 60_000 == 0 => {
            let minutes = ms / 60_000;
            format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
        }
        Some(ms) => {
            let seconds = ms as f64 / 1000.0;
            format!("{seconds} seconds")
        }
    }
}

fn background_receipt(job_id: &str, text: String) -> ExecuteOutcome {
    ExecuteOutcome {
        content: vec![json!({"type": "text", "text": text.clone()})],
        output_text: text,
        tool_calls_metadata: Vec::new(),
        output_tool_calls: Vec::new(),
        files: Vec::new(),
        error: false,
        job_id: Some(job_id.to_string()),
    }
}

async fn run_codemode_program(
    engine: std::sync::Arc<Engine>,
    session_id: String,
    agent: String,
    message_id: String,
    call_id: String,
    directory: String,
    full: bool,
    program: String,
    config: Value,
    collision: Option<(usize, usize)>,
) -> ExecuteOutcome {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HostRequest>();
    let bridge = HostBridge { tx };
    let repl_enabled = full && crate::config::feature_flag_enabled(&directory, "codemode_repl");
    let agents_flag = config.get("agents").and_then(Value::as_bool).unwrap_or(false);
    let mode_key = format!("full:{}", if agents_flag { "agents" } else { "plain" });
    let repl_key = format!("{session_id}\u{0}{mode_key}");
    let initial_snapshot = if repl_enabled {
        prepare_repl_state(&engine, &session_id, &mode_key)
    } else {
        None
    };
    let js_config = config;
    let js_program = program;
    let js_location = directory.clone();
    let js_handle = tokio::task::spawn_blocking(move || {
        if repl_enabled {
            evaluate_repl_program(&repl_key, &js_location, js_program, js_config, bridge, initial_snapshot)
        } else {
            evaluate_program(&js_program, js_config, bridge)
        }
    });
    tokio::pin!(js_handle);

    let mut records: Vec<NestedRecord> = Vec::new();
    let mut shown_chars = 0usize;
    let mut output_files: Vec<Value> = Vec::new();
    let js_result = loop {
        tokio::select! {
            joined = &mut js_handle => {
                break match joined {
                    Ok(result) => {
                        if result.kind == "error" {
                            if let Some(error) = result.error {
                                let explained = explain_collision(&error, collision);
                                if explained != error {
                                    JsProgramResult { error: Some(explained), ..result }
                                } else {
                                    JsProgramResult { error: Some(error), ..result }
                                }
                            } else {
                                result
                            }
                        } else {
                            result
                        }
                    }
                    Err(error) => JsProgramResult {
                        kind: "error".into(),
                        raw: None,
                        error: Some(format!("Code Mode task failed: {error}")),
                        logs: Vec::new(),
                        warnings: Vec::new(),
                        snapshot: None,
                    },
                };
            }
            Some(request) = rx.recv() => {
                let HostRequest { kind, payload, reply } = request;
                let response = handle_host_request(
                    &engine,
                    &session_id,
                    &agent,
                    &message_id,
                    &call_id,
                    &directory,
                    full,
                    agents_flag,
                    kind,
                    payload,
                    &mut records,
                    &mut shown_chars,
                    &mut output_files,
                ).await;
                let _ = reply.send(response);
            }
        }
    };
    if repl_enabled && let Some(snapshot) = js_result.snapshot.clone() {
        record_repl_snapshot(&engine, &session_id, &message_id, &mode_key, snapshot, &js_result.kind);
    }
    let (output_text, error) = format_result(&js_result, &records);
    let output_tool_calls: Vec<Value> = records.iter().map(NestedRecord::to_output_value).collect();
    let tool_calls_metadata: Vec<Value> = records.iter().map(NestedRecord::to_metadata_value).collect();
    let mut value = json!({
        "output": output_text,
        "toolCalls": output_tool_calls,
        "files": output_files,
    });
    if error {
        value["error"] = json!(true);
    }
    let mut content = vec![json!({"type": "text", "text": output_text})];
    for file in &output_files {
        if let (Some(data), Some(mime)) = (file.get("data").and_then(Value::as_str), file.get("mime").and_then(Value::as_str)) {
            let mut part = json!({
                "type": "file",
                "uri": format!("data:{mime};base64,{data}"),
                "mime": mime,
            });
            if let Some(name) = file.get("name").and_then(Value::as_str) {
                part["name"] = json!(name);
            }
            content.push(part);
        }
    }
    ExecuteOutcome {
        output_text,
        tool_calls_metadata,
        output_tool_calls,
        files: output_files,
        error,
        content,
        job_id: None,
    }
}

type SharedOutcome = std::sync::Arc<tokio::sync::Mutex<Option<ExecuteOutcome>>>;

/// Build the reported text for a settled Code Mode job: bound the text once
/// with `ToolOutput.truncate`, save file attachments to the tool-output
/// directory and append their paths (upstream `CodeModeJob.finish`).
fn format_job_output(engine: &Engine, session_id: &str, outcome: &ExecuteOutcome) -> String {
    let directory = engine.session_directory(session_id);
    let mut body = if outcome.output_text.is_empty() {
        String::new()
    } else {
        crate::tool_output::truncate(&outcome.output_text, &directory).text
    };
    let mut paths: Vec<String> = Vec::new();
    for part in &outcome.content {
        if part.get("type").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let Some(uri) = part.get("uri").and_then(Value::as_str) else {
            continue;
        };
        let mime = part.get("mime").and_then(Value::as_str);
        match crate::tool_output::save_data_uri(uri, mime) {
            Ok(path) => paths.push(path.display().to_string()),
            Err(_) => paths.push(format!("Could not save {} attachment.", mime.unwrap_or("application/octet-stream"))),
        }
    }
    if !paths.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&paths.join("\n"));
    }
    body
}

#[allow(clippy::too_many_arguments)]
async fn deliver_codemode_job(
    engine: std::sync::Arc<Engine>,
    job_id: String,
    notice_id: String,
    session_id: String,
    outcome: SharedOutcome,
    done: tokio::sync::watch::Receiver<bool>,
) {
    let mut done = done;
    while !*done.borrow() {
        if done.changed().await.is_err() {
            break;
        }
    }
    let jobs = engine.jobs_store();
    let current = jobs.as_ref().and_then(|store| store.get(&job_id));
    if current.is_none() && jobs.is_some() {
        // Quietly cancelled: no notice and the outbox row is gone.
        let _ = engine.db.delete_job_row(&notice_id);
        return;
    }
    let result = outcome.lock().await.take();
    let (status, state, body) = if current.as_ref().is_some_and(|info| info.status == crate::job::JobStatus::Cancelled) {
        (crate::job::JobStatus::Cancelled, "cancelled", "cancelled".to_string())
    } else {
        match result {
            Some(outcome) if outcome.error => {
                let body = format_job_output(&engine, &session_id, &outcome);
                (
                    crate::job::JobStatus::Error,
                    "error",
                    if body.is_empty() { "error".to_string() } else { body },
                )
            }
            Some(outcome) => {
                let body = format_job_output(&engine, &session_id, &outcome);
                (
                    crate::job::JobStatus::Completed,
                    "completed",
                    if body.is_empty() { "completed".to_string() } else { body },
                )
            }
            None => (
                crate::job::JobStatus::Cancelled,
                "cancelled",
                "Interrupted by server restart.".to_string(),
            ),
        }
    };
    if let Some(store) = &jobs {
        if let Some(info) = store.finish(&job_id, status) {
            crate::job::publish_updated(&engine.bus, &info);
        }
    }
    let text = format!("<background-result kind=\"codemode\" id=\"{job_id}\" state=\"{state}\">\n{body}\n</background-result>");
    let metadata = json!({
        "source": "codemode",
        "jobID": job_id,
        "state": state,
    });
    let payload = json!({
        "text": text,
        "description": "Script",
        "metadata": metadata,
    });
    let _ = engine.enqueue_with_id_checked_wake(&session_id, &notice_id, "synthetic", payload, "steer", true);
    let _ = engine.db.delete_job_row(&notice_id);
    // Wake the session once its current execution settles; the synthetic
    // notice materializes during the wake.
    spawn_codemode_notice_wake(engine, jobs, session_id, notice_id);
}

fn spawn_codemode_notice_wake(
    engine: std::sync::Arc<Engine>,
    jobs: Option<std::sync::Arc<crate::job::JobStore>>,
    session_id: String,
    notice_id: String,
) {
    tokio::spawn(async move {
        engine.wait_until_idle(&session_id).await;
        if !engine.exists(&session_id) {
            return;
        }
        let has_notice = engine
            .list_inbox(&session_id)
            .iter()
            .any(|item| item.get("id").and_then(Value::as_str) == Some(notice_id.as_str()));
        if !has_notice {
            return;
        }
        let result = engine.run_prompt_wake_supervised(&session_id).await;
        if let Some(store) = &jobs {
            crate::job::finish_subagent(&engine, store, &engine.bus, &session_id, result.is_ok());
        }
    });
}

/// Run the `execute` Code Mode tool. `input` is the decoded tool input
/// object (`{code, timeout?, background?}`).
pub(crate) async fn execute(
    engine: &std::sync::Arc<Engine>,
    session_id: &str,
    agent: &str,
    message_id: &str,
    call_id: &str,
    input: &Value,
) -> Result<ExecuteOutcome, String> {
    let directory = engine.session_directory(session_id);
    let full = crate::config::feature_flag_enabled(&directory, "full_codemode");
    let agents_flag = crate::config::feature_flag_enabled(&directory, "codemode_agents");
    if full && crate::routes_misc::handoff_active() {
        return Err("The server is restarting, so this Code Mode script was not started. Run it again after the restart.".to_string());
    }
    let code = input
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid arguments for tool \"execute\": code must be a string".to_string())?
        .to_string();
    let mut timeout_ms: Option<u64> = None;
    let mut background = false;
    if full {
        if let Some(timeout) = input.get("timeout")
            && !timeout.is_null()
        {
            match timeout.as_i64().filter(|value| *value > 0) {
                Some(value) => timeout_ms = Some(value as u64),
                None => {
                    return Err("Invalid arguments for tool \"execute\": timeout must be a positive integer".to_string());
                }
            }
        }
        if let Some(value) = input.get("background")
            && !value.is_null()
        {
            if !value.is_boolean() {
                return Err("Invalid arguments for tool \"execute\": background must be a boolean".to_string());
            }
            background = value.as_bool().unwrap_or(false);
        }
    }
    let parsed = match parse_input_blocks(&code) {
        Ok(parsed) => parsed,
        Err(message) => return Ok(error_outcome(message)),
    };
    let program = preprocess_imports(&parsed.code, full);
    if full {
        if let Err(message) = validate_program_syntax(&program) {
            return Ok(error_outcome(message));
        }
    }
    let config = json!({
        "sessionID": session_id,
        "directory": directory,
        "full": full,
        "agents": agents_flag,
        "inputs": parsed.inputs,
    });
    if !full {
        return Ok(run_codemode_program(
            engine.clone(),
            session_id.to_string(),
            agent.to_string(),
            message_id.to_string(),
            call_id.to_string(),
            directory,
            full,
            program,
            config,
            parsed.collision,
        )
        .await);
    }

    let job_id = crate::types::gen_id("cm");
    let notice_id = format!("msg_{}", job_id.strip_prefix("cm_").unwrap_or(&job_id));
    let outcome: SharedOutcome = std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let (done_tx, done_rx) = tokio::sync::watch::channel(false);
    let task_engine = engine.clone();
    let task_outcome = outcome.clone();
    let task_session = session_id.to_string();
    let task_agent = agent.to_string();
    let task_message = message_id.to_string();
    let task_call = call_id.to_string();
    let task_directory = directory.clone();
    let task_program = program;
    let task_config = config;
    let task_collision = parsed.collision;
    let task = tokio::spawn(async move {
        let result = run_codemode_program(
            task_engine,
            task_session,
            task_agent,
            task_message,
            task_call,
            task_directory,
            true,
            task_program,
            task_config,
            task_collision,
        )
        .await;
        *task_outcome.lock().await = Some(result);
        let _ = done_tx.send(true);
    });
    let abort_handle = task.abort_handle();
    let wait_abort = abort_handle.clone();
    let jobs = engine.jobs_store();
    if let Some(store) = &jobs {
        let started = store.start(crate::job::JobStart {
            id: job_id.clone(),
            session_id: session_id.to_string(),
            title: Some("Code Mode script".to_string()),
            spec: crate::job::JobSpec::CodeMode,
            background: background,
            cancel: Some(Box::new(move || {
                abort_handle.abort();
            })),
        });
        crate::job::publish_updated(&engine.bus, &started);
        let now = crate::types::now_ms();
        let _ = engine.db.put_job_row(&crate::storage::JobRow {
            notification_id: notice_id.clone(),
            id: job_id.clone(),
            session_id: session_id.to_string(),
            child_session_id: None,
            kind: "codemode".to_string(),
            title: Some("Code Mode script".to_string()),
            status: "running".to_string(),
            output: None,
            error: None,
            recovery: json!({
                "kind": "codemode",
                "sessionID": session_id,
                "jobID": job_id,
            }),
            time_created: now,
            time_updated: now,
        });
    }
    let hint = " You'll be notified when it finishes. Don't poll, sleep, or run it again.";
    if background {
        tokio::spawn(deliver_codemode_job(
            engine.clone(),
            job_id.clone(),
            notice_id,
            session_id.to_string(),
            outcome,
            done_rx,
        ));
        let text = format!("Script {job_id} started in the background.{hint}");
        return Ok(background_receipt(&job_id, text));
    }
    let wait_ms = timeout_ms.unwrap_or(2 * 60 * 1000);
    let mut wait_rx = done_rx.clone();
    let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    let mut completed = false;
    let mut cancelled_wait = false;
    loop {
        if *wait_rx.borrow() {
            completed = true;
            break;
        }
        if crate::session::lock_unpoisoned(&engine.cancelled).contains(session_id) {
            cancelled_wait = true;
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= wait_deadline {
            break;
        }
        let sleep_for = (wait_deadline - now).min(Duration::from_millis(25));
        tokio::select! {
            changed = wait_rx.changed() => {
                if changed.is_err() {
                    completed = true;
                    break;
                }
            }
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
    if cancelled_wait {
        if let Some(store) = &jobs {
            let _ = store.cancel_with_options(&job_id, true);
        } else {
            wait_abort.abort();
        }
        let _ = engine.db.delete_job_row(&notice_id);
        return Err("Tool execution interrupted".to_string());
    }
    if completed {
        if let Some(store) = &jobs {
            if store
                .get(&job_id)
                .is_some_and(|info| info.status == crate::job::JobStatus::Cancelled)
            {
                let _ = engine.db.delete_job_row(&notice_id);
                return Err("Tool execution interrupted".to_string());
            }
        }
        let result = outcome
            .lock()
            .await
            .take()
            .unwrap_or_else(|| error_outcome("Code Mode task failed".to_string()));
        if let Some(store) = &jobs {
            let status = if result.error {
                crate::job::JobStatus::Error
            } else {
                crate::job::JobStatus::Completed
            };
            if let Some(info) = store.finish(&job_id, status) {
                crate::job::publish_updated(&engine.bus, &info);
            }
        }
        let _ = engine.db.delete_job_row(&notice_id);
        Ok(result)
    } else {
        if let Some(store) = &jobs {
            if let Some(info) = store.background_job(&job_id) {
                crate::job::publish_updated(&engine.bus, &info);
            }
        }
        tokio::spawn(deliver_codemode_job(
            engine.clone(),
            job_id.clone(),
            notice_id,
            session_id.to_string(),
            outcome,
            done_rx,
        ));
        let text = format!(
            "Script {job_id} is still running after {} and moved to the background.{hint}",
            waited_label(timeout_ms)
        );
        Ok(background_receipt(&job_id, text))
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_host_request(
    engine: &std::sync::Arc<Engine>,
    session_id: &str,
    agent: &str,
    message_id: &str,
    call_id: &str,
    directory: &str,
    full: bool,
    agents: bool,
    kind: String,
    payload: Value,
    records: &mut Vec<NestedRecord>,
    shown_chars: &mut usize,
    output_files: &mut Vec<Value>,
) -> Value {
    if !full
        && matches!(
            kind.as_str(),
            "fs_stat" | "fs_read_text" | "fs_read_b64" | "fs_write" | "fs_delete" | "glob"
        )
    {
        return json!({"ok": false, "error": "Filesystem access requires full_codemode."});
    }
    if !agents
        && matches!(
            kind.as_str(),
            "llm" | "agent_run" | "worker_start" | "worker_ask" | "worker_jobs" | "worker_stop" | "worker_close"
        )
    {
        return json!({"ok": false, "error": "Code Mode agents are not enabled."});
    }
    match kind.as_str() {
        "tool" => {
            let raw_tool = payload.get("tool").and_then(Value::as_str).unwrap_or("").to_string();
            let tool = raw_tool.clone();
            let raw_input = payload.get("input").cloned().unwrap_or_else(|| json!({}));
            let input_display = cap_input(&raw_input, shown_chars);
            let index = records.len();
            records.push(NestedRecord {
                tool: raw_tool.clone(),
                status: "running".to_string(),
                input: input_display,
                metadata: None,
            });
            let result = engine
                .codemode_nested_tool(session_id, agent, message_id, call_id, &tool, &raw_input)
                .await;
            match result {
                Ok(value) => {
                    if let Some(files) = value.get("__files").and_then(Value::as_array).cloned() {
                        for file in files {
                            if !output_files.contains(&file) {
                                output_files.push(file);
                            }
                        }
                    }
                    let metadata = value.get("metadata").cloned().filter(|v| v.is_object());
                    let js_value = value.get("value").cloned().unwrap_or(Value::Null);
                    records[index].status = "completed".to_string();
                    records[index].metadata = metadata;
                    json!({"ok": true, "value": js_value})
                }
                Err(error) => {
                    records[index].status = "error".to_string();
                    json!({"ok": false, "error": error})
                }
            }
        }
        "fetch" => {
            let url = payload.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("GET").to_uppercase();
            if url.starts_with("file:") {
                return json!({"ok": false, "error": "fetch cannot be used for filesystem access."});
            }
            if url.starts_with("opencode:") {
                // Upstream asks shell permission for the equivalent
                // `opencode api <method> <path>` command before dispatch.
                let path = url
                    .strip_prefix("opencode:///")
                    .map(|rest| format!("/{rest}"))
                    .filter(|path| path.starts_with("/api/"));
                let Some(path) = path else {
                    return json!({
                        "ok": false,
                        "error": format!("Invalid opencode URI \"{url}\": use opencode:///api/..., for example \"opencode:///api/session\".")
                    });
                };
                let resource = format!("opencode api {} {}", method.to_ascii_lowercase(), path);
                let display = json!({"method": method, "url": url});
                if let Err(error) = engine
                    .codemode_permission_assert(
                        session_id,
                        agent,
                        message_id,
                        call_id,
                        "shell",
                        vec![resource],
                        vec!["opencode *".to_string()],
                        display,
                    )
                    .await
                {
                    return json!({"ok": false, "error": error});
                }
                match crate::routes_misc::codemode_host_fetch(
                    engine,
                    &url,
                    &method,
                    payload.get("headers").cloned().unwrap_or_else(|| json!({})),
                    payload.get("body").cloned(),
                    Some(session_id),
                )
                .await
                {
                    Ok(response) => return json!({"ok": true, "value": response}),
                    Err(error) => return json!({"ok": false, "error": error}),
                }
            }
            // Reject URL credentials and non-http(s) schemes.
            let parsed = match reqwest::Url::parse(&url) {
                Ok(parsed) => parsed,
                Err(_) => return json!({"ok": false, "error": format!("Invalid URL: {url}")}),
            };
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return json!({"ok": false, "error": "fetch cannot be used with credentials in the URL."});
            }
            if !matches!(parsed.scheme(), "http" | "https") {
                return json!({"ok": false, "error": format!("fetch cannot use {} URLs.", parsed.scheme())});
            }
            let original_url = url.clone();
            let display = json!({"method": method, "url": url});
            if let Err(error) = engine
                .codemode_permission_assert(
                    session_id,
                    agent,
                    message_id,
                    call_id,
                    "webfetch",
                    vec![url.clone()],
                    crate::tools::permission_site(&url),
                    display,
                )
                .await
            {
                return json!({"ok": false, "error": error});
            }
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default();
            let redirect_mode = payload.get("redirect").and_then(Value::as_str).unwrap_or("follow").to_string();
            let mut current_method = method.clone();
            let mut current_headers: Vec<(String, String)> = payload
                .get("headers")
                .and_then(Value::as_object)
                .map(|headers| {
                    headers
                        .iter()
                        .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let mut current_body: Option<Vec<u8>> = match payload.get("body").and_then(Value::as_object) {
                Some(body) => {
                    let encoding = body.get("encoding").and_then(Value::as_str).unwrap_or("text");
                    let value = body.get("value").and_then(Value::as_str).unwrap_or("");
                    if encoding == "base64" {
                        crate::session::base64_decode(value)
                    } else {
                        Some(value.as_bytes().to_vec())
                    }
                }
                None => None,
            };
            let mut current_url = parsed;
            let mut redirects = 0usize;
            loop {
                let req_method = reqwest::Method::from_bytes(current_method.as_bytes()).unwrap_or(reqwest::Method::GET);
                let mut request = client.request(req_method, current_url.clone());
                for (key, value) in &current_headers {
                    if let (Ok(name), Ok(header_value)) = (
                        reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                        reqwest::header::HeaderValue::from_str(value),
                    ) {
                        request = request.header(name, header_value);
                    }
                }
                if let Some(bytes) = &current_body {
                    request = request.body(bytes.clone());
                }
                let response = match request.send().await {
                    Ok(response) => response,
                    Err(error) => return json!({"ok": false, "error": error.to_string()}),
                };
                let status = response.status();
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let redirect_status = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308);
                if redirect_status && location.is_some() && redirect_mode != "manual" {
                    if redirect_mode == "error" {
                        return json!({
                            "ok": false,
                            "error": format!(
                                "fetch got a redirect from {} with redirect: \"error\".",
                                current_url.as_str()
                            )
                        });
                    }
                    if redirects >= 20 {
                        return json!({"ok": false, "error": "Too many redirects (more than 20)"});
                    }
                    let next = match current_url.join(location.as_deref().unwrap_or("")) {
                        Ok(next) => next,
                        Err(_) => return json!({"ok": false, "error": "Invalid redirect URL"}),
                    };
                    if !matches!(next.scheme(), "http" | "https") {
                        return json!({
                            "ok": false,
                            "error": format!("fetch cannot follow a redirect to {}: URLs.", next.scheme())
                        });
                    }
                    if !next.username().is_empty() || next.password().is_some() {
                        return json!({
                            "ok": false,
                            "error": "fetch cannot follow a redirect with credentials in the URL."
                        });
                    }
                    let mut next = next;
                    next.set_fragment(None);
                    let next_display = json!({
                        "method": method,
                        "url": next.as_str(),
                        "redirectedFrom": original_url,
                    });
                    if let Err(error) = engine
                        .codemode_permission_assert(
                            session_id,
                            agent,
                            message_id,
                            call_id,
                            "webfetch",
                            vec![next.as_str().to_string()],
                            crate::tools::permission_site(next.as_str()),
                            next_display,
                        )
                        .await
                    {
                        return json!({"ok": false, "error": error});
                    }
                    let method_upper = current_method.to_ascii_uppercase();
                    let to_get = if status.as_u16() == 303 {
                        method_upper != "HEAD"
                    } else {
                        matches!(status.as_u16(), 301 | 302) && method_upper == "POST"
                    };
                    if to_get {
                        current_method = "GET".to_string();
                        current_body = None;
                        current_headers.retain(|(key, _)| {
                            !matches!(
                                key.to_ascii_lowercase().as_str(),
                                "content-type" | "content-length" | "content-encoding" | "content-language" | "content-location"
                            )
                        });
                    }
                    let same_origin = current_url.scheme() == next.scheme()
                        && current_url.host_str() == next.host_str()
                        && current_url.port_or_known_default() == next.port_or_known_default();
                    if !same_origin {
                        current_headers.retain(|(key, _)| {
                            !matches!(
                                key.to_ascii_lowercase().as_str(),
                                "authorization" | "cookie" | "proxy-authorization"
                            )
                        });
                    }
                    current_url = next;
                    redirects += 1;
                    continue;
                }
                let status_u = status.as_u16();
                let status_text = status.canonical_reason().unwrap_or("").to_string();
                let headers: Map<String, Value> = response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_string(), Value::String(value.to_string())))
                    })
                    .collect();
                const MAX_CODEMODE_FETCH_BYTES: usize = 16 * 1024 * 1024;
                let bytes = match crate::upload::read_response_bounded(response, MAX_CODEMODE_FETCH_BYTES).await {
                    Ok(bytes) => bytes,
                    Err(error) => return json!({"ok": false, "error": error}),
                };
                let body_text = crate::simd::lossy_utf8_owned(&bytes);
                let body_b64 = crate::pty_ws::base64_encode(&bytes);
                return json!({
                    "ok": true,
                    "value": {
                        "status": status_u,
                        "statusText": status_text,
                        "headers": headers,
                        "bodyText": body_text,
                        "bodyBase64": body_b64,
                        "url": current_url.as_str(),
                    }
                });
            }
        }
        "llm" => match engine.codemode_llm_call(session_id, &payload).await {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "agent_run" => match engine
            .codemode_agent_call(engine, session_id, agent, message_id, call_id, &payload)
            .await
        {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "worker_start" => match engine.codemode_worker_start(session_id, agent, message_id, call_id, &payload).await {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "worker_ask" => match engine.codemode_worker_ask(engine, &payload, session_id).await {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "worker_jobs" => match engine.codemode_worker_jobs(&payload, session_id) {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "worker_stop" => match engine.codemode_worker_stop(&payload, session_id).await {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "worker_close" => match engine.codemode_worker_close(&payload, session_id).await {
            Ok(value) => json!({"ok": true, "value": value}),
            Err(error) => json!({"ok": false, "error": error.message, "limit": error.limit}),
        },
        "fs_stat" => {
            let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let (path, resource) = match codemode_confine_path(directory, raw_path) {
                Ok(value) => value,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            if let Err(error) = codemode_assert_permission(
                engine,
                session_id,
                agent,
                message_id,
                call_id,
                "read",
                vec![resource.clone()],
                vec!["*".to_string()],
                json!({"path": resource}),
            )
            .await
            {
                return json!({"ok": false, "error": error});
            }
            match std::fs::metadata(&path) {
                Ok(meta) => {
                    let mime = match path.extension().and_then(|ext| ext.to_str()) {
                        Some("json") => "application/json",
                        Some("txt") | Some("md") => "text/plain;charset=utf-8",
                        Some("html") => "text/html",
                        Some("js") => "application/javascript",
                        Some("css") => "text/css",
                        Some("png") => "image/png",
                        Some("jpg") | Some("jpeg") => "image/jpeg",
                        Some("svg") => "image/svg+xml",
                        _ => "application/octet-stream",
                    };
                    json!({"ok": true, "value": {"exists": path.exists(), "size": meta.len(), "mime": mime}})
                }
                Err(_) => json!({"ok": true, "value": {"exists": false, "size": 0, "mime": "application/octet-stream"}}),
            }
        }
        "fs_read_text" | "fs_read_b64" => {
            use std::io::{Read as _, Seek as _, SeekFrom};
            const MAX_CODEMODE_READ_BYTES: u64 = 64 * 1024 * 1024;
            let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let (path, resource) = match codemode_confine_path(directory, raw_path) {
                Ok(value) => value,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            if let Err(error) = codemode_assert_permission(
                engine,
                session_id,
                agent,
                message_id,
                call_id,
                "read",
                vec![resource.clone()],
                vec!["*".to_string()],
                json!({"path": resource}),
            )
            .await
            {
                return json!({"ok": false, "error": error});
            }
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => {
                    return json!({
                        "ok": false,
                        "error": format!("EIO: not a regular file, open '{raw_path}'"),
                        "code": "EIO"
                    });
                }
                Err(error) => {
                    let code = if error.kind() == std::io::ErrorKind::NotFound {
                        "ENOENT"
                    } else {
                        "EIO"
                    };
                    return json!({"ok": false, "error": format!("{code}: no such file or directory, open '{raw_path}'"), "code": code});
                }
            };
            let total = metadata.len();
            let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0);
            let requested = payload.get("length").and_then(Value::as_u64);
            let offset = offset.min(total);
            let remaining = total - offset;
            let length = requested.unwrap_or(remaining).min(remaining);
            if length > MAX_CODEMODE_READ_BYTES {
                return json!({
                    "ok": false,
                    "error": format!("read length {length} exceeds the {MAX_CODEMODE_READ_BYTES} byte Code Mode limit"),
                    "code": "EFBIG"
                });
            }
            let read_result = (|| -> std::io::Result<Vec<u8>> {
                let mut file = std::fs::File::open(&path)?;
                file.seek(SeekFrom::Start(offset))?;
                let mut bytes = Vec::with_capacity(length as usize);
                file.take(length).read_to_end(&mut bytes)?;
                Ok(bytes)
            })();
            match read_result {
                Ok(bytes) => {
                    if kind == "fs_read_b64" {
                        json!({"ok": true, "value": crate::pty_ws::base64_encode(&bytes)})
                    } else {
                        json!({"ok": true, "value": crate::simd::lossy_utf8_owned(&bytes)})
                    }
                }
                Err(error) => {
                    let code = if error.kind() == std::io::ErrorKind::NotFound {
                        "ENOENT"
                    } else {
                        "EIO"
                    };
                    json!({"ok": false, "error": format!("{code}: no such file or directory, open '{raw_path}'"), "code": code})
                }
            }
        }
        "fs_write" => {
            let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let (path, resource) = match codemode_confine_path(directory, raw_path) {
                Ok(value) => value,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            if let Err(error) = codemode_assert_permission(
                engine,
                session_id,
                agent,
                message_id,
                call_id,
                "edit",
                vec![resource.clone()],
                vec![resource.clone()],
                json!({"path": resource}),
            )
            .await
            {
                return json!({"ok": false, "error": error});
            }
            let create_path = payload.get("createPath").and_then(Value::as_bool).unwrap_or(true);
            if let Some(parent) = path.parent()
                && !parent.exists()
                && create_path
            {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    return json!({"ok": false, "error": error.to_string()});
                }
            }
            let data = payload.get("data").cloned().unwrap_or_else(|| json!({}));
            let encoding = data.get("encoding").and_then(Value::as_str).unwrap_or("text");
            let value = data.get("value").and_then(Value::as_str).unwrap_or("");
            let bytes = if encoding == "base64" {
                crate::session::base64_decode(value).unwrap_or_default()
            } else {
                value.as_bytes().to_vec()
            };
            if let Some(parent) = path.parent()
                && !parent.exists()
                && !create_path
            {
                return json!({"ok": false, "error": "ENOENT: no such file or directory", "code": "ENOENT"});
            }
            match std::fs::write(&path, &bytes) {
                Ok(()) => json!({"ok": true, "value": bytes.len()}),
                Err(error) => json!({"ok": false, "error": error.to_string()}),
            }
        }
        "fs_delete" => {
            let raw_path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let (path, resource) = match codemode_confine_deletable(directory, raw_path) {
                Ok(value) => value,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            if let Err(error) = codemode_assert_permission(
                engine,
                session_id,
                agent,
                message_id,
                call_id,
                "edit",
                vec![resource.clone()],
                vec![resource.clone()],
                json!({"path": resource}),
            )
            .await
            {
                return json!({"ok": false, "error": error});
            }
            match std::fs::remove_file(&path) {
                Ok(()) => json!({"ok": true, "value": true}),
                Err(error) => json!({"ok": false, "error": error.to_string()}),
            }
        }
        "glob" => {
            let pattern = payload.get("pattern").and_then(Value::as_str).unwrap_or("*");
            let cwd_raw = payload.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let (root, _resource) = match codemode_confine_path(directory, cwd_raw) {
                Ok(value) => value,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            if let Err(error) = codemode_assert_permission(
                engine,
                session_id,
                agent,
                message_id,
                call_id,
                "glob",
                vec![pattern.to_string()],
                vec!["*".to_string()],
                json!({"pattern": pattern, "cwd": cwd_raw}),
            )
            .await
            {
                return json!({"ok": false, "error": error});
            }
            let dot = payload.get("dot").and_then(Value::as_bool).unwrap_or(false);
            let only_files = payload.get("onlyFiles").and_then(Value::as_bool).unwrap_or(true);
            let absolute = payload.get("absolute").and_then(Value::as_bool).unwrap_or(false);
            let results = codemode_glob(&root, pattern, dot, only_files, absolute);
            json!({"ok": true, "value": results})
        }
        "glob_match" => {
            let pattern = payload.get("pattern").and_then(Value::as_str).unwrap_or("");
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            json!({"ok": true, "value": codemode_glob_match(pattern, path)})
        }
        _ => json!({"ok": false, "error": format!("Unknown Code Mode host request: {kind}")}),
    }
}

/// Canonical workspace root, tolerating a not-yet-created session directory
/// by canonicalizing its nearest existing ancestor and re-appending the
/// missing suffix.
fn codemode_workspace_root(directory: &str) -> Result<PathBuf, String> {
    let raw = Path::new(directory);
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(raw)
    };
    let lexical = normalize_path(&abs);
    let mut ancestor = lexical.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&ancestor) {
            Ok(_) => break,
            Err(_) => match ancestor.file_name().map(|name| name.to_os_string()) {
                Some(name) => {
                    suffix.push(name);
                    ancestor.pop();
                }
                None => return Err(format!("Workspace directory cannot be resolved: {directory}")),
            },
        }
    }
    let mut resolved = ancestor
        .canonicalize()
        .map_err(|_| format!("Workspace directory cannot be resolved: {directory}"))?;
    for part in suffix.iter().rev() {
        resolved.push(part);
    }
    Ok(normalize_path(&resolved))
}

/// Resolve `raw` under `directory`, rejecting lexical escapes, dangling
/// symlinks, and symlink escapes outside the workspace root. Returns the
/// canonical path plus the workspace-relative permission resource.
fn codemode_confine_path(directory: &str, raw: &str) -> Result<(PathBuf, String), String> {
    let root = codemode_workspace_root(directory)?;
    let raw_path = Path::new(raw);
    let lexical = if raw_path.is_absolute() {
        normalize_path(raw_path)
    } else {
        normalize_path(&root.join(raw_path))
    };
    if !lexical.starts_with(&root) {
        return Err(format!("Path escapes the workspace: {raw}"));
    }
    let mut existing = lexical.as_path();
    let mut tail = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        let Some(parent) = existing.parent() else {
            break;
        };
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        existing = parent;
    }
    let canonical_existing =
        std::fs::canonicalize(existing).map_err(|_| format!("Path cannot be resolved safely inside the workspace: {raw}"))?;
    if !canonical_existing.starts_with(&root) {
        return Err(format!("Path escapes the workspace: {raw}"));
    }
    let mut resolved = canonical_existing;
    for part in tail.iter().rev() {
        resolved.push(part);
    }
    let resource = resolved
        .strip_prefix(&root)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map(|relative| relative.to_string_lossy().into_owned())
        .unwrap_or_else(|| raw.to_string());
    Ok((resolved, resource))
}

/// Resolve the parent directory safely while keeping the final component
/// lexical, so deleting a workspace symlink unlinks the link itself rather
/// than following it to its target.
fn codemode_confine_deletable(directory: &str, raw: &str) -> Result<(PathBuf, String), String> {
    let root = codemode_workspace_root(directory)?;
    let raw_path = Path::new(raw.trim());
    let Some(name) = raw_path.file_name() else {
        return Err(format!("Path cannot be deleted: {raw}"));
    };
    let parent = raw_path.parent().filter(|parent| !parent.as_os_str().is_empty());
    let parent_resolved = match parent {
        Some(parent) => codemode_confine_path(directory, &parent.to_string_lossy())?.0,
        None => root.clone(),
    };
    let target = normalize_path(&parent_resolved.join(name));
    if !target.starts_with(&root) || target == root {
        return Err(format!("Path escapes the workspace: {raw}"));
    }
    let resource = target
        .strip_prefix(&root)
        .ok()
        .map(|relative| relative.to_string_lossy().into_owned())
        .filter(|relative| !relative.is_empty())
        .unwrap_or_else(|| raw.to_string());
    Ok((target, resource))
}

#[allow(clippy::too_many_arguments)]
async fn codemode_assert_permission(
    engine: &std::sync::Arc<Engine>,
    session_id: &str,
    agent: &str,
    message_id: &str,
    call_id: &str,
    action: &str,
    resources: Vec<String>,
    save: Vec<String>,
    metadata: Value,
) -> Result<(), String> {
    engine
        .codemode_permission_assert(session_id, agent, message_id, call_id, action, resources, save, metadata)
        .await
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn codemode_glob_match(pattern: &str, text: &str) -> bool {
    fn inner(pattern: &[u8], text: &[u8]) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        if pattern.starts_with(b"**/") {
            let rest = &pattern[3..];
            let mut i = 0usize;
            loop {
                if inner(rest, &text[i..]) {
                    return true;
                }
                if i >= text.len() {
                    break;
                }
                while i < text.len() && text[i] != b'/' {
                    i += 1;
                }
                if i < text.len() {
                    i += 1;
                }
            }
            return false;
        }
        if pattern.starts_with(b"**") {
            let rest = &pattern[2..];
            for i in 0..=text.len() {
                if inner(rest, &text[i..]) {
                    return true;
                }
            }
            return false;
        }
        let p = pattern[0];
        if p == b'*' {
            let rest = &pattern[1..];
            let mut i = 0usize;
            loop {
                if inner(rest, &text[i..]) {
                    return true;
                }
                if i >= text.len() || text[i] == b'/' {
                    break;
                }
                i += 1;
            }
            return false;
        }
        if p == b'?' {
            return !text.is_empty() && text[0] != b'/' && inner(&pattern[1..], &text[1..]);
        }
        !text.is_empty() && p == text[0] && inner(&pattern[1..], &text[1..])
    }
    let pat = pattern.trim_start_matches("./");
    if inner(pat.as_bytes(), text.as_bytes()) {
        return true;
    }
    // Basename match for bare patterns.
    if !pat.contains('/') {
        return inner(pat.as_bytes(), text.rsplit('/').next().unwrap_or(text).as_bytes());
    }
    false
}

fn codemode_glob(root: &Path, pattern: &str, dot: bool, only_files: bool, absolute: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries.into_iter().rev() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !dot && name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                stack.push(path.clone());
            }
            if is_dir && only_files {
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            if codemode_glob_match(pattern, &rel) {
                if absolute {
                    out.push(path.to_string_lossy().into_owned());
                } else {
                    out.push(rel);
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_blocks_parse_and_strip_cr() {
        let source = ["", "// @input: note <<'END'", "line1", "line2", "END", "return inputs.note"].join("\n");
        let parsed = parse_input_blocks(&source).unwrap();
        assert_eq!(parsed.inputs.unwrap()["note"], json!("line1\nline2"));
        assert!(parsed.code.contains("return inputs.note"));
        assert_eq!(parsed.code.lines().count(), 6);
    }

    #[test]
    fn input_blocks_errors() {
        assert!(
            parse_input_blocks("// @input: x <<'EOF'\na")
                .unwrap_err()
                .contains("no closing EOF")
        );
        assert_eq!(
            parse_input_blocks("// @input: x <<'EOF'\n1\nEOF\n// @input: x <<'Y'\nY").unwrap_err(),
            "SyntaxError: duplicate input block name \"x\"\n    at <program>:4:1"
        );
    }

    fn eval(code: &str) -> JsProgramResult {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<HostRequest>();
        let bridge = HostBridge { tx };
        evaluate_program(
            code,
            json!({"sessionID": "ses_test", "directory": "/tmp/opencode", "full": true, "agents": false}),
            bridge,
        )
    }

    #[test]
    fn js_implicit_last_expression_and_explicit_return() {
        let implicit = eval("const x = await Promise.resolve(1); x + 1");
        assert!(implicit.error.is_none(), "implicit error: {:?}", implicit.error);
        assert_eq!((implicit.kind.as_str(), implicit.raw.as_deref()), ("json", Some("2")));

        let explicit = eval("const x = 1; return {a: x}");
        assert!(explicit.error.is_none(), "explicit error: {:?}", explicit.error);
        assert_eq!((explicit.kind.as_str(), explicit.raw.as_deref()), ("json", Some("{\"a\":1}")));

        let string = eval("return 'hello'");
        assert_eq!((string.kind.as_str(), string.raw.as_deref()), ("string", Some("hello")));

        let log_only = eval("console.log('found', 12, 'files')");
        assert!(log_only.error.is_none(), "log error: {:?}", log_only.error);
        assert_eq!(log_only.kind, "undefined");
        assert_eq!(log_only.logs, vec!["found 12 files".to_string()]);
    }

    #[test]
    fn js_errors_and_syntax_errors() {
        let thrown = eval("throw new Error('boom')");
        eprintln!("thrown: {:?}", thrown.error);
        assert_eq!(thrown.kind, "error");
        assert!(thrown.error.as_deref().unwrap_or("").contains("boom"), "{:?}", thrown.error);
        let syntax = eval("const x = ;");
        assert_eq!(syntax.kind, "error");
        eprintln!("syntax error: {:?}", syntax.error);
        assert!(syntax.error.as_deref().unwrap_or("").to_lowercase().contains("syntax"));
    }

    #[test]
    fn top_level_return_detection() {
        assert!(has_top_level_return("return 1"));
        assert!(!has_top_level_return("const x = 1; x"));
        assert!(!has_top_level_return("function f(){ return 1 } f()"));
    }

    #[test]
    fn repl_fork_release_and_empty_notice_predicate() {
        let db = crate::storage::Db::in_memory().unwrap();
        write_persisted_repl(
            &db,
            "ses_src",
            "full:plain",
            5,
            r#"{"bindings":[{"name":"x","kind":"json","value":1}]}"#,
        );
        assert!(!repl_is_empty(&db, "ses_src", "full:plain"));
        assert!(repl_is_empty(&db, "ses_src", "full:agents"));
        repl_fork(&db, "ses_src", "ses_fork", Some(5));
        assert!(!repl_is_empty(&db, "ses_fork", "full:plain"));
        assert_eq!(read_persisted_repl(&db, "ses_fork").unwrap().visible_seq, 5);
        // Mid-history fork before the latest cell leaves the fork empty.
        repl_fork(&db, "ses_src", "ses_early", Some(4));
        assert!(repl_is_empty(&db, "ses_early", "full:plain"));
        // Revert before the latest cell drops persisted state; earlier keeps it.
        repl_release_from(&db, "ses_fork", 6);
        assert!(!repl_is_empty(&db, "ses_fork", "full:plain"));
        repl_release_from(&db, "ses_fork", 5);
        assert!(repl_is_empty(&db, "ses_fork", "full:plain"));
        repl_release_session(&db, "ses_src");
        assert!(repl_is_empty(&db, "ses_src", "full:plain"));

        let checkpoint = json!({"type": "compaction", "status": "completed"});
        let notice = json!({"type": "synthetic", "metadata": {"notice": REPL_NOTICE_KIND}});
        let execute = json!({
            "type": "assistant",
            "content": [{"type": "tool", "name": "execute", "state": {"status": "completed"}}]
        });
        assert!(!needs_empty_notice(&[]));
        assert!(needs_empty_notice(&[checkpoint.clone()]));
        assert!(!needs_empty_notice(&[checkpoint.clone(), notice.clone()]));
        assert!(needs_empty_notice(&[checkpoint, notice, execute]));
    }
}

#[cfg(test)]
mod confine_regression_tests {
    use super::*;

    #[test]
    fn confine_path_rejects_escapes_and_returns_relative_resource() {
        let root = std::env::temp_dir().join(format!(
            "opencode-rust-codemode-confine-{}-{}",
            std::process::id(),
            crate::types::now_ms()
        ));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/ok.txt"), "ok").unwrap();
        let root_str = root.display().to_string();
        let (path, resource) = codemode_confine_path(&root_str, "sub/ok.txt").expect("inside path");
        assert_eq!(resource, "sub/ok.txt");
        assert!(path.starts_with(std::fs::canonicalize(&root).unwrap()));
        assert!(codemode_confine_path(&root_str, "../outside.txt").is_err());
        #[cfg(unix)]
        {
            let outside = std::env::temp_dir().join(format!(
                "opencode-rust-codemode-outside-{}-{}.txt",
                std::process::id(),
                crate::types::now_ms()
            ));
            let _ = std::fs::remove_file(&outside);
            std::os::unix::fs::symlink(&outside, root.join("dangling")).unwrap();
            assert!(
                codemode_confine_path(&root_str, "dangling").is_err(),
                "dangling symlink must not escape workspace"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

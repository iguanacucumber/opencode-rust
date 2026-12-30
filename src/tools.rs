use crate::types::ToolDef;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

const MAX_OUTPUT_BYTES: usize = 100_000;
/// Maximum bytes the read tool will ingest from one file (`/dev/zero` and
/// other special files are rejected before opening).
const READ_MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Upstream `ShellTool.CODEMODE_MAX_BYTES`: nested Code Mode shell results keep at least this much.
pub const CODEMODE_MAX_BYTES: usize = 1024 * 1024;
/// Upstream `ShellCapture.MAX_RESULT_BYTES`: upper bound for configured/Code Mode shell captures.
pub const SHELL_MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
const MAX_GREP_LINES: usize = 200;
/// Upstream `FileSystem.DEFAULT_SEARCH_LIMIT` for `glob`.
const MAX_GLOB_RESULTS: usize = 100;
/// Upstream shell tool timeout is milliseconds (default 2 minutes); a
/// direct foreground `0` falls back to the default.
const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
/// Upstream `webfetch` timeouts are seconds (default 30, max 120).
const DEFAULT_WEBFETCH_TIMEOUT_SECS: u64 = 30;
const MAX_WEBFETCH_TIMEOUT_SECS: u64 = 120;
/// Upstream `ReadToolFileSystem.MAX_READ_BYTES`, `TAIL_LINES`, and
/// `EXCERPT_CHARS`.
const MAX_READ_BYTES: usize = 50 * 1024;
const TAIL_LINES: usize = 100;
const EXCERPT_CHARS: usize = 2_000;
const DEFAULT_READ_LIMIT: usize = 2_000;
/// Upstream `webfetch.MAX_RESPONSE_BYTES` / `MAX_MARKDOWN_BYTES`.
const MAX_WEBFETCH_BYTES: usize = 5 * 1024 * 1024;

const OFFICIAL_TOOL_DEFS_JSON: &str = include_str!("../assets/official_tools.json");

/// Tool definitions as exposed by stock OpenCode v2.7.0 to an
/// OpenAI-compatible provider (captured from the upstream server).
fn official_tool_defs() -> &'static [ToolDef] {
    static CACHED: std::sync::OnceLock<Vec<ToolDef>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| serde_json::from_str(OFFICIAL_TOOL_DEFS_JSON).expect("assets/official_tools.json must be valid ToolDefs"))
        .as_slice()
}

pub fn tool_defs() -> Vec<ToolDef> {
    tool_defs_shared().to_vec()
}

pub(crate) fn tool_defs_shared() -> &'static [ToolDef] {
    static CACHED: std::sync::OnceLock<Vec<ToolDef>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let mut defs = build_tool_defs();
            // Legacy definitions remain for internal dispatch/aliases, while the
            // provider-facing definitions match upstream v2.7.0 exactly.
            for official in official_tool_defs() {
                if let Some(existing) = defs.iter_mut().find(|def| def.name == official.name) {
                    let mut official = official.clone();
                    if official.freeform.is_none() {
                        official.freeform = existing.freeform.clone();
                    }
                    *existing = official;
                } else {
                    defs.push(official.clone());
                }
            }
            defs
        })
        .as_slice()
}

/// Upstream `HandoffTool` (tool/plugin/handoff.ts): offered only in `/btw`
/// side threads. The description/input schema are verbatim.
pub fn handoff_tool_def() -> ToolDef {
    ToolDef {
        name: "handoff".into(),
        description: [
            "Pass a message from this /btw side thread to the main agent, which keeps working in the main session.",
            "Use it when the user wants the main agent to do something, such as changing files, or to know something, such as a decision.",
            "Write a short, self-contained message: the main agent hasn't seen this side thread. The user approves it before it is sent, and the main agent reads it once it finishes its current work.",
        ]
        .join("\n"),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": "What the main agent should do or know"
                }
            },
            "required": ["message"]
        }),
        freeform: None,
    }
}

fn build_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "read".into(),
            description: "Read the contents of a file or directory. Supports text files, images, and PDFs. Each text line is prefixed by its 1-based line number as `<line>: <content>`. The prefix is for reference and is not part of the file content. Directory entries are returned one per line. Use offset and limit to read large files or directories in sections.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer","exclusiveMinimum":0}},"required":["filePath"]}),
            freeform: None,
        },
        ToolDef {
            name: "write".into(),
            description: "Write a file (create/overwrite)".into(),
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"content":{"type":"string"}},"required":["filePath","content"]}),
            freeform: None,
        },
        ToolDef {
            name: "edit".into(),
            description: "Replace exact text in a file. oldString must match exactly once unless replaceAll is true; if there is no exact match, the edit retries ignoring typographic quote/dash/space variants, then trailing whitespace on each line. Existing CRLF or LF line endings are preserved.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"filePath":{"type":"string"},"oldString":{"type":"string"},"newString":{"type":"string"},"replaceAll":{"type":"boolean"}},"required":["filePath","oldString","newString"]}),
            freeform: None,
        },
        ToolDef {
            name: "grep".into(),
            description: "Search file contents using ripgrep's regular expression syntax or literal text matching. Narrow searches with `path` or `include`. Returns matching file paths, line numbers, and line previews.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"},"include":{"type":"string"},"literal":{"type":"boolean"},"caseSensitive":{"type":"boolean"},"limit":{"type":"integer"}},"required":["pattern"]}),
            freeform: None,
        },
        ToolDef {
            name: "glob".into(),
            description: "Search file paths using a glob pattern (examples: \"**/*.ts\", \"src/**/*.tsx\").".into(),
            parameters: serde_json::json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"},"hidden":{"type":"boolean"},"limit":{"type":"integer"}},"required":["pattern"]}),
            freeform: None,
        },
        ToolDef {
            name: "list".into(),
            description: "List directory contents".into(),
            parameters: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
            freeform: None,
        },
        ToolDef {
            name: "websearch".into(),
            description: "Search the web for a query and return matching titles, URLs, and snippets.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"query":{"type":"string"},"count":{"type":"integer","default":5}},"required":["query"]}),
            freeform: None,
        },
        // Native plugin tools (upstream `tool/plugin/{question,skill,todo}.ts`).
        ToolDef {
            name: "question".into(),
            description: "Use this tool when you need to ask the user questions during execution. This allows you to:\n1. Gather user preferences or requirements\n2. Clarify ambiguous instructions\n3. Get decisions on implementation choices as you work\n4. Offer choices to the user about what direction to take.\n\nUsage notes:\n- A \"Type your own answer\" option is added automatically; don't include a separate option for free form answers\n- Set `multiple: true` to allow selecting more than one option\n- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Questions to ask",
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": {"type": "string", "description": "Complete question"},
                                "header": {"type": "string", "description": "Very short label (max 30 chars)"},
                                "options": {
                                    "type": "array",
                                    "description": "Available choices",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": {"type": "string", "description": "Display text (1-5 words, concise)"},
                                            "description": {"type": "string", "description": "Explanation of choice"}
                                        },
                                        "required": ["label", "description"]
                                    }
                                },
                                "multiple": {"type": "boolean", "description": "Allow selecting multiple choices"}
                            },
                            "required": ["question", "header", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }),
            freeform: None,
        },
        ToolDef {
            name: "skill".into(),
            description: "Load a specialized skill's instructions and resources into the current conversation when the task at hand matches its description.\n\nThe skill ID must match an available skill or a skill explicitly referenced by the user.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "The ID of an available skill or a skill explicitly referenced by the user"}
                },
                "required": ["id"]
            }),
            freeform: None,
        },
        ToolDef {
            name: "patch".into(),
            description: r#"Use the `patch` tool to edit files. Your patch language is a stripped‑down, file‑oriented diff format designed to be easy to parse and safe to apply. You can think of it as a high‑level envelope:

*** Begin Patch
[ one or more file sections ]
*** End Patch

Within that envelope, you get a sequence of file operations.
You MUST include a header to specify the action you are taking.
Each operation starts with one of three headers:

*** Add File: <path> - create a new file. Every following line is a + line (the initial contents).
*** Delete File: <path> - remove an existing file. Nothing follows.
*** Update File: <path> - patch an existing file in place (optionally with a rename).

Example patch:

```
*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-print("Hi")
+print("Hello, world!")
*** Delete File: obsolete.txt
*** End Patch
```

It is important to remember:

- You must include a header with your intended action (Add/Delete/Update)
- You must prefix new lines with `+` even when creating a new file"#.into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "patchText": {"type": "string", "description": "The full patch text describing add, update, and delete operations"}
                },
                "required": ["patchText"]
            }),
            freeform: Some(serde_json::json!({
                "type": "lark",
                "grammar": crate::patch_tool::PATCH_GRAMMAR,
            })),
        },
        ToolDef {
            name: "subagent".into(),
            description: "Spawns an agent in a child session to work on the specified task.\nSubagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message when the child goes idle.\nKeep working on non-overlapping tasks, or briefly tell the user what you launched and end your response. Do not sleep, poll, or proactively check on the child's progress.\nNew child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.\nPass the returned sessionID to continue that specific child conversation. A follow-up to a running child joins its current run.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string", "description": "The type of specialized agent to use for this task. If the user asks for a subagent by a name that is not one of the available subagents, they most likely mean a model: pick a suitable agent and pass the name through the model parameter instead."},
                    "description": {"type": "string", "description": "A short 3-5 word label for the task, displayed to the user"},
                    "prompt": {"type": "string", "description": "The task for the subagent to perform"},
                    "model": {"type": "string", "description": "NEVER set this unless the user explicitly asks for a particular model or variant. It must be a chat model; image and decision models can't run subagents. The value is written as \"providerID/modelID\", or \"providerID/modelID#variant\" to include a variant. Do not guess the ID: look the model up with the models tool, filtering to your own provider first."},
                    "sessionID": {"type": "string", "description": "Send a follow-up to an existing subagent, running or finished. Omit to start a new one."}
                },
                "required": ["agent", "description", "prompt"]
            }),
            freeform: None,
        },
        ToolDef {
            name: "todowrite".into(),
            description: "Create and update a todo list for the current session. The user sees it as your working plan.\n\nUse it proactively when a task has 3 or more distinct steps, or when the user gives several tasks or asks for a todo list. Skip it for a single simple task or a purely conversational request. When in doubt, use it.\n\n- Send the full list on every call; it replaces the previous one.\n- Mark items `in_progress` when you start them and `completed` as soon as they're actually done.\n- Only call it when the list changes.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "description": "The updated todo list",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string", "description": "Brief description of the task"},
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed", "cancelled"],
                                    "description": "Current status of the task: pending, in_progress, completed, cancelled"
                                }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }),
            freeform: None,
        },
        // Machine tools (round46 P3, upstream `tool/plugin/machine.ts`):
        // registered under the `machine` editor namespace upstream; the
        // provider-facing name is the flattened effective name
        // `machine_<tool>` (`tool/runtime.ts:379-382` `effectiveName`:
        // `${namespace}_${name}`), matching Rust's attached-MCP mapped
        // names (`session.rs` `attached_mcp_mapped_name`). Descriptions
        // are upstream's verbatim. Visibility is gated on the machines
        // flag in [`visible_tool_defs`]; [`tool_defs`] stays the full
        // unconditional catalog other callers (usage accounting) read.
        ToolDef {
            name: "machine_list".into(),
            description: "List the machines: each one's name (`id`) and `status`: `online` with its system, chip and worker version (`os`, `arch`, `version`), `offline`, `unpaired` while it is still waiting to join, or `incompatible` with the `reason` its worker was refused.".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
            freeform: None,
        },
        ToolDef {
            name: "machine_copy".into(),
            description: "Copy one file between two machines, or between a machine and this server. A path names a machine (`gpu:~/data.bin`) or this server (`/tmp/data.bin`, `local:~/data.bin`); two machines transfer directly, while a transfer with this server streams through the server. Only single files, not directories.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"from":{"type":"string","description":"The file to read: a machine path such as `gpu:~/data.bin`, or on this server such as `/tmp/data.bin`."},"to":{"type":"string","description":"Where it goes: on a machine such as `pro:/srv/data.bin`, or on this server such as `/tmp/data.bin` (or `local:~/data.bin`). Its directory must exist; a file there is replaced."}},"required":["from","to"]}),
            freeform: None,
        },
        ToolDef {
            name: "machine_move".into(),
            description: "Move one file between two machines, or between a machine and this server. A path names a machine (`gpu:~/data.bin`) or this server (`/tmp/data.bin`, `local:~/data.bin`); two machines transfer directly, while a transfer with this server streams through the server. The source is removed once the copy is written. Only single files, not directories.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"from":{"type":"string","description":"The file to read: a machine path such as `gpu:~/data.bin`, or on this server such as `/tmp/data.bin`."},"to":{"type":"string","description":"Where it goes: on a machine such as `pro:/srv/data.bin`, or on this server such as `/tmp/data.bin` (or `local:~/data.bin`). Its directory must exist; a file there is replaced."}},"required":["from","to"]}),
            freeform: None,
        },
        ToolDef {
            name: "machine_forward".into(),
            description: "Map a loopback port on one machine to a loopback port on another: each connection to `from` reaches `to`, directly between the two machines, until `machine_unforward` or either machine disconnects. Returns the forward's id.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"from":{"type":"object","description":"The machine and loopback port to listen on","properties":{"machine":{"type":"string"},"port":{"type":"integer","minimum":1,"maximum":65535}},"required":["machine","port"]},"to":{"type":"object","description":"The machine and loopback port each connection reaches","properties":{"machine":{"type":"string"},"port":{"type":"integer","minimum":1,"maximum":65535}},"required":["machine","port"]}},"required":["from","to"]}),
            freeform: None,
        },
        ToolDef {
            name: "machine_unforward".into(),
            description: "End a forward `machine_forward` started.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"id":{"type":"string","description":"The id `machine.forward` returned"}},"required":["id"]}),
            freeform: None,
        },
        // Automation tools (upstream `tool/plugin/automation.ts` namespace
        // `automation`; effective names flattened with `_`). Event-trigger
        // automations can only be created from a local session tool call.
        ToolDef {
            name: "automation_create".into(),
            description: "Create an automation that runs a prompt, a Code Mode script, or a shell command once at a set time, on an interval, on a cron, or when an MCP server sends an event.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "trigger": {"type": "object"},
                    "action": {"type": "object"},
                    "expires": {"type": "string"},
                    "timeout": {"type": "string"},
                    "state": {}
                },
                "required": ["name", "trigger", "action"]
            }),
            freeform: None,
        },
        ToolDef {
            name: "automation_update".into(),
            description: "Update an automation in place; omitted fields stay unchanged.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "name": {"type": "string"},
                    "trigger": {"type": "object"},
                    "action": {"type": "object"},
                    "expires": {"anyOf": [{"type": "string"}, {"enum": [false]}]},
                    "timeout": {"anyOf": [{"type": "string"}, {"enum": [false]}]},
                    "state": {}
                },
                "required": ["id"]
            }),
            freeform: None,
        },
        ToolDef {
            name: "automation_list".into(),
            description: "List this project's automations with their status and next run, and the current time.".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
            freeform: None,
        },
        ToolDef {
            name: "automation_pause".into(),
            description: "Pause an automation. It keeps its settings and does not run until resumed.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
            freeform: None,
        },
        ToolDef {
            name: "automation_resume".into(),
            description: "Resume a paused automation. A missed `at` runs once; repeating timers resume at their next slot. Event watches request replay from their saved cursor.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
            freeform: None,
        },
        ToolDef {
            name: "automation_delete".into(),
            description: "Delete an automation for good.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
            freeform: None,
        },
        ToolDef {
            name: "opencode_list_mcp_events".into(),
            description: "List the events an MCP server sends. Use one as an automation's event trigger.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"server": {"type": "string", "description": "MCP server name as configured"}},
                "required": ["server"]
            }),
            freeform: None,
        },
        crate::codemode::execute_tool_def(false, false),
        ToolDef {
            name: "cancel".into(),
            description: "Cancel background work by the id from its <background-result> tag or the call that started it. A cancelled job sends no <background-result>; this call's result is the last word on it.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "minItems": 1,
                        "items": {"type": "string"},
                        "description": "Ids of the background work to cancel."
                    }
                },
                "required": ["ids"]
            }),
            freeform: None,
        },
    ]
}

pub(crate) fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    let joined = if pb.is_absolute() { pb } else { cwd.join(pb) };
    // normalize away `.` components so emitted paths stay clean (cwd/./a.rs -> cwd/a.rs)
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

fn non_empty_str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    str_arg(args, key).filter(|s| !s.is_empty())
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    let v = args.get(key)?;
    if let Some(u) = v.as_u64() {
        Some(u)
    } else if let Some(i) = v.as_i64() {
        u64::try_from(i).ok()
    } else {
        None
    }
}

fn usize_arg(args: &Value, key: &str) -> Option<usize> {
    usize::try_from(u64_arg(args, key)?).ok()
}

fn bool_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Signed integer argument (upstream `read` offset is a signed `Int`:
/// negative counts back from the end of a file). Fractional values
/// truncate toward zero, like the `bash` timeout tolerance below.
fn i64_arg(args: &Value, key: &str) -> Option<i64> {
    let v = args.get(key)?;
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
}

/// File path argument for `read`/`write`/`edit`: the local `filePath`
/// name wins, upstream core's `path` is accepted as an alias
/// (`packages/core/src/tool/plugin/read.ts`, `edit.ts`, `write.ts`).
fn file_path_arg<'a>(args: &'a Value) -> Option<&'a str> {
    non_empty_str_arg(args, "filePath").or_else(|| non_empty_str_arg(args, "path"))
}

/// Classify a built-in tool's rendered failure text (the legacy executor
/// returns errors as strings). Used by the session prompt loop and Code Mode
/// to settle tool parts as `status: "error"` like upstream ToolFailure.
pub(crate) fn builtin_tool_failure(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if trimmed.starts_with("Error:")
        || trimmed.starts_with("File not found:")
        || trimmed.starts_with("Search path does not exist:")
        || trimmed.starts_with("Search path is not a directory:")
        || trimmed.starts_with("Limit must be")
        || trimmed.starts_with("Cannot read binary file:")
        || trimmed.starts_with("Unable to ")
        || trimmed.starts_with("Invalid arguments for tool")
        || trimmed.starts_with("No such file")
        || trimmed.starts_with("Could not find oldString")
        || trimmed.starts_with("Found ") && trimmed.contains("matches for oldString")
        || trimmed.starts_with("Path is a directory, not a file:")
        || trimmed.starts_with("oldString must not be empty")
        || trimmed.starts_with("A negative offset only works for files")
        || trimmed.starts_with("Media exceeds ")
    {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("permission denied") || lower.starts_with("file not found") {
        return Some(trimmed.to_string());
    }
    None
}

/// Display name upstream calls the target `resource`: the path as given
/// for relative input, or relative to the working directory when an
/// absolute path inside it was given (upstream
/// `tool-write.test.ts` "Created file successfully: absolute.txt").
pub(crate) fn resource_name(cwd: &Path, resolved: &Path, given: &str) -> String {
    if Path::new(given).is_absolute() {
        if let Ok(rel) = resolved.strip_prefix(cwd) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    given.to_string()
}

/// Physical path for permission matching: resolve symlinks through the
/// nearest existing ancestor so a workspace symlink cannot mask the real
/// target resource from read/write/edit/list policy rules. Falls back to the
/// lexical path when nothing can be canonicalized.
fn permission_file_resource(cwd: &Path, given: &str) -> String {
    let lexical = resolve(cwd, given);
    let canonical_root = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut ancestor = lexical.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let canonical = loop {
        match std::fs::symlink_metadata(&ancestor) {
            Ok(_) => match ancestor.canonicalize() {
                Ok(mut resolved) => {
                    for part in suffix.iter().rev() {
                        resolved.push(part);
                    }
                    break Some(resolved);
                }
                Err(_) => break None,
            },
            Err(_) => match ancestor.file_name().map(|name| name.to_os_string()) {
                Some(name) => {
                    suffix.push(name);
                    ancestor.pop();
                }
                None => break None,
            },
        }
    };
    let Some(canonical) = canonical else {
        return resource_name(cwd, &lexical, given);
    };
    if canonical == canonical_root {
        let trimmed = given.trim();
        return if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
            ".".to_string()
        } else {
            resource_name(cwd, &lexical, given)
        };
    }
    if let Ok(rel) = canonical.strip_prefix(&canonical_root) {
        let rendered = rel.to_string_lossy().replace('\\', "/");
        if !rendered.is_empty() {
            return rendered;
        }
    }
    canonical.to_string_lossy().replace('\\', "/")
}

/// Error string for a failed `read` of `path`: `NotFound` (missing file,
/// missing/deleted directory, or a directory deleted between the
/// `is_dir` check and `read_dir`) is `File not found: {resource}`;
/// any other failure is the generic `Unable to read {given}` used by
/// the file branch. Extracted so the directory branch shares the
/// deleted-dir message instead of silently returning an empty listing.
fn read_path_error_message(e: &std::io::Error, resource: &str, given: &str) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("File not found: {resource}")
    } else {
        format!("Unable to read {given}")
    }
}

/// One-char-to-one-char typography folding used by upstream edit's
/// second matching tier (`plugin/edit.ts:43-48`): curly quotes, dash
/// variants, and Unicode spaces fold to ASCII. Char-level folding keeps
/// offsets aligned with the original text.
fn normalize_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

pub(crate) fn normalize_for_match(value: &str) -> String {
    value.chars().map(normalize_char).collect()
}

/// Non-overlapping occurrences of `needle` in `haystack`, as char ranges
/// (upstream `findOccurrences`, `plugin/edit.ts:50-58`).
fn find_occurrences_chars(haystack: &[char], needle: &[char]) -> Vec<(usize, usize)> {
    let mut result = Vec::new();
    if needle.is_empty() || needle.len() > haystack.len() {
        return result;
    }
    let mut offset = 0usize;
    while offset + needle.len() <= haystack.len() {
        match haystack[offset..].windows(needle.len()).position(|w| w == needle) {
            Some(rel) => {
                let start = offset + rel;
                result.push((start, start + needle.len()));
                offset = start + needle.len();
            }
            None => break,
        }
    }
    result
}

struct SrcLine {
    start: usize,
    end: usize,
    text: String,
    content_end: usize,
    newline: bool,
}

/// Split into physical lines (char indices), mirroring upstream
/// `findLineOccurrences` (`plugin/edit.ts:64-76`): a trailing segment
/// after a final newline is not a line.
fn src_lines(chars: &[char]) -> Vec<SrcLine> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\n' {
            let text_end = i;
            let text: String = chars[start..text_end].iter().collect();
            let content_end = if text.ends_with('\r') { text_end - 1 } else { text_end };
            lines.push(SrcLine {
                start,
                end: i + 1,
                text,
                content_end,
                newline: true,
            });
            start = i + 1;
        }
        i += 1;
    }
    if start < chars.len() {
        let text: String = chars[start..].iter().collect();
        let content_end = if text.ends_with('\r') { chars.len() - 1 } else { chars.len() };
        lines.push(SrcLine {
            start,
            end: chars.len(),
            text,
            content_end,
            newline: false,
        });
    }
    lines
}

/// Upstream edit's third matching tier (`plugin/edit.ts:60-96`):
/// line-by-line comparison ignoring trailing whitespace (and applying
/// the typography folding), non-overlapping, char ranges in `view`.
fn find_line_occurrences(view: &[char], search: &str) -> Vec<(usize, usize)> {
    let trailing_newline = search.ends_with('\n');
    let mut expected: Vec<&str> = search.split('\n').collect();
    if trailing_newline {
        expected.pop();
    }
    if expected.is_empty() {
        return Vec::new();
    }
    let lines = src_lines(view);
    let mut candidates = Vec::new();
    if lines.len() >= expected.len() {
        for index in 0..=(lines.len() - expected.len()) {
            let actual = &lines[index..index + expected.len()];
            if !actual
                .iter()
                .zip(expected.iter())
                .all(|(item, exp)| normalize_for_match(item.text.trim_end()) == normalize_for_match(exp.trim_end()))
            {
                continue;
            }
            let last = actual.last().expect("non-empty window");
            if trailing_newline && !last.newline {
                continue;
            }
            candidates.push((actual[0].start, if trailing_newline { last.end } else { last.content_end }));
        }
    }
    let mut result: Vec<(usize, usize)> = Vec::new();
    for candidate in candidates {
        if result.iter().any(|m| m.1 > candidate.0 && m.0 < candidate.1) {
            continue;
        }
        result.push(candidate);
    }
    result
}

fn has_bare_lf(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memchr_iter(b'\n', bytes).any(|i| i == 0 || bytes[i - 1] != b'\r')
}

/// Dominant line ending in `text`, or `fallback` (upstream
/// `plugin/edit.ts:106-112`); ties and no-newline fall back.
pub(crate) fn line_ending(text: &str, fallback: &str) -> String {
    if !text.contains("\r\n") {
        return if text.contains('\n') {
            "\n".to_string()
        } else {
            fallback.to_string()
        };
    }
    let crlf_count = text.matches("\r\n").count();
    let lf_count = text.matches('\n').count() - crlf_count;
    if crlf_count == lf_count {
        fallback.to_string()
    } else if crlf_count > lf_count {
        "\r\n".to_string()
    } else {
        "\n".to_string()
    }
}

/// Split on LF or CRLF (upstream `split(/\r?\n/)`).
fn split_flex_lines(text: &str) -> Vec<String> {
    let parts: Vec<&str> = text.split('\n').collect();
    let last = parts.len() - 1;
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if i < last {
                p.strip_suffix('\r').unwrap_or(p).to_string()
            } else {
                (*p).to_string()
            }
        })
        .collect()
}

fn flush_gap(result: &mut [Option<usize>], before: &mut Vec<usize>, after: &mut Vec<usize>) {
    for (k, &j) in after.iter().enumerate() {
        if let Some(&b) = before.get(k) {
            result[j] = Some(b);
        }
    }
    before.clear();
    after.clear();
}

/// For each `after` line, the index of the `before` line it keeps
/// (longest common subsequence) or, between kept lines, the line it
/// takes the place of; `None` for lines with no counterpart
/// (upstream `alignLines`, `plugin/edit.ts:139-170`).
fn align_lines(before: &[String], after: &[String]) -> Vec<Option<usize>> {
    let width = after.len() + 1;
    let mut table = vec![0u32; (before.len() + 1) * width];
    for i in (0..before.len()).rev() {
        for j in (0..after.len()).rev() {
            table[i * width + j] = if before[i] == after[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut result = vec![None; after.len()];
    let mut gap_before: Vec<usize> = Vec::new();
    let mut gap_after: Vec<usize> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < before.len() && j < after.len() {
        if before[i] == after[j] {
            flush_gap(&mut result, &mut gap_before, &mut gap_after);
            result[j] = Some(i);
            j += 1;
            i += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            gap_before.push(i);
            i += 1;
        } else {
            gap_after.push(j);
            j += 1;
        }
    }
    while i < before.len() {
        gap_before.push(i);
        i += 1;
    }
    while j < after.len() {
        gap_after.push(j);
        j += 1;
    }
    flush_gap(&mut result, &mut gap_before, &mut gap_after);
    result
}

/// Join the replacement's lines with endings from the matched region
/// (upstream `withRegionEndings`, `plugin/edit.ts:120-133`).
fn with_region_endings(region: &str, replacement: &str, fallback: &str) -> String {
    if !replacement.contains('\n') {
        return replacement.to_string();
    }
    if !region.contains('\n') {
        return if fallback == "\n" {
            replacement.to_string()
        } else {
            replacement.replace('\n', fallback)
        };
    }
    if fallback == "\n" && !region.contains("\r\n") {
        return replacement.to_string();
    }
    if fallback == "\r\n" && !has_bare_lf(region) {
        return replacement.replace('\n', "\r\n");
    }
    let before: Vec<String> = split_flex_lines(region).iter().map(|l| normalize_for_match(l.trim_end())).collect();
    let bytes = region.as_bytes();
    let mut endings: Vec<String> = Vec::new();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            endings.push(if i > 0 && bytes[i - 1] == b'\r' {
                "\r\n".to_string()
            } else {
                "\n".to_string()
            });
        }
    }
    let after: Vec<String> = replacement.split('\n').map(|s| s.to_string()).collect();
    let after_keys: Vec<String> = after.iter().map(|l| normalize_for_match(l.trim_end())).collect();
    let source = align_lines(&before, &after_keys);
    let mut out = String::new();
    for (index, line) in after.iter().enumerate() {
        out.push_str(line);
        if index + 1 == after.len() {
            break;
        }
        match source.get(index).and_then(|o| *o).and_then(|src| endings.get(src)) {
            Some(ending) => out.push_str(ending),
            None => out.push_str(fallback),
        }
    }
    out
}

/// Match `old` in `source` the way upstream `matchView`
/// (`plugin/edit.ts:176-204`) does: exact matches in the LF view, then
/// typography-folded matches, then trailing-whitespace line matches;
/// offsets map back to `source` bytes and each replacement takes the
/// matched region's line endings. Returns `(byte ranges, replacements)`.
fn match_view(source: &str, old: &str, new: &str) -> (Vec<(usize, usize)>, Vec<String>) {
    let source_chars: Vec<char> = source.chars().collect();
    let mut byte_of_char: Vec<usize> = source.char_indices().map(|(i, _)| i).collect();
    byte_of_char.push(source.len());

    // LF view. Each CRLF collapses to one `\n`; `removed` holds the view
    // indices of those collapsed newlines so a view offset maps back to
    // a source offset by adding the collapsed `\r`s strictly before it
    // (upstream `countBefore`, `plugin/edit.ts:192-198,260-269`). This
    // keeps a match ending at a line's content end ahead of its `\r`.
    let mut view_chars: Vec<char> = Vec::with_capacity(source_chars.len());
    let mut removed: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < source_chars.len() {
        if source_chars[i] == '\r' && source_chars.get(i + 1) == Some(&'\n') {
            removed.push(view_chars.len());
            view_chars.push('\n');
            i += 2;
        } else {
            view_chars.push(source_chars[i]);
            i += 1;
        }
    }
    let to_source = |view_idx: usize| view_idx + removed.iter().filter(|&&p| p < view_idx).count();

    let search_str = old.replace("\r\n", "\n");
    let replacement = new.replace("\r\n", "\n");
    let search_chars: Vec<char> = search_str.chars().collect();

    let exact = find_occurrences_chars(&view_chars, &search_chars);
    let found = if !exact.is_empty() {
        exact
    } else {
        let folded_view: Vec<char> = view_chars.iter().map(|c| normalize_char(*c)).collect();
        let folded_search: Vec<char> = search_chars.iter().map(|c| normalize_char(*c)).collect();
        let unicode = find_occurrences_chars(&folded_view, &folded_search);
        if !unicode.is_empty() {
            unicode
        } else {
            find_line_occurrences(&view_chars, &search_str)
        }
    };

    if !source.contains('\r') {
        let matches = found.iter().map(|(s, e)| (byte_of_char[*s], byte_of_char[*e])).collect::<Vec<_>>();
        let replacements = found.iter().map(|_| replacement.clone()).collect();
        return (matches, replacements);
    }

    let file_ending = line_ending(source, "\n");
    let mut matches = Vec::with_capacity(found.len());
    let mut replacements = Vec::with_capacity(found.len());
    for (view_start, view_end) in &found {
        let start = to_source(*view_start);
        let end = to_source(*view_end);
        let region: String = source_chars[start..end].iter().collect();
        let fallback = line_ending(&region, &file_ending);
        replacements.push(with_region_endings(&region, &replacement, &fallback));
        matches.push((byte_of_char[start], byte_of_char[end]));
    }
    (matches, replacements)
}

/// Non-overlapping exact occurrences of `needle` in `source`, byte ranges.
fn find_occurrences(source: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let finder = memchr::memmem::Finder::new(needle);
    finder
        .find_iter(source.as_bytes())
        .map(|start| (start, start + needle.len()))
        .collect()
}

/// Hint for a missed `oldString` (upstream `missHint`,
/// `plugin/edit.ts:215-257`): `newString` already applied, or the
/// closest numbered lines. Lines vote by whitespace-folded content;
/// at least half of the distinct search lines must agree.
fn miss_hint(source: &str, old: &str, new: &str) -> Option<String> {
    let view = source.replace("\r\n", "\n");
    let replacement = new.replace("\r\n", "\n");
    if replacement.trim().chars().count() >= 20 && normalize_for_match(&view).contains(&normalize_for_match(&replacement)) {
        return Some("newString is already in the file, so this edit may already be applied.".to_string());
    }
    let key = |line: &str| -> String { normalize_for_match(line).split_whitespace().collect::<Vec<_>>().join(" ") };
    let distinct = |value: &str| value.chars().any(|c| c.is_alphanumeric());
    let lines: Vec<&str> = view.split('\n').collect();
    let normalized = old.replace("\r\n", "\n");
    let search: Vec<&str> = normalized.split('\n').collect();

    let mut positions: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let value = key(line);
        if !distinct(&value) {
            continue;
        }
        match positions.iter_mut().find(|(v, _)| *v == value) {
            Some((_, found)) => found.push(index),
            None => positions.push((value, vec![index])),
        }
    }
    let mut votes: Vec<(i64, usize)> = Vec::new();
    let mut wanted = 0usize;
    for (offset, line) in search.iter().enumerate() {
        let value = key(line);
        if !distinct(&value) {
            continue;
        }
        wanted += 1;
        if let Some((_, found)) = positions.iter().find(|(v, _)| *v == value) {
            for &index in found {
                let start = index as i64 - offset as i64;
                match votes.iter_mut().find(|(s, _)| *s == start) {
                    Some((_, count)) => *count += 1,
                    None => votes.push((start, 1)),
                }
            }
        }
    }
    let (start, count) = votes
        .iter()
        .fold((0i64, 0usize), |best, vote| if vote.1 > best.1 { *vote } else { best });
    if count == 0 || count * 2 < wanted {
        return None;
    }
    let mut matched: Vec<usize> = Vec::new();
    for (offset, line) in search.iter().enumerate() {
        let value = key(line);
        let index = start + offset as i64;
        if !value.is_empty() && index >= 0 && (index as usize) < lines.len() && key(lines[index as usize]) == value {
            matched.push(index as usize);
        }
    }
    let from = *matched.first()?;
    let to = matched.last().map(|l| (*l + 1).min(from + 12)).unwrap_or(from);
    let mut hint = vec!["The closest lines in the file:".to_string()];
    for (n, line) in lines[from..to].iter().enumerate() {
        if line.chars().count() > 200 {
            let truncated: String = line.chars().take(200).collect();
            hint.push(format!("{}: {}…", from + n + 1, truncated));
        } else {
            hint.push(format!("{}: {}", from + n + 1, line));
        }
    }
    Some(hint.join("\n"))
}

/// Resolve `workdir` against `cwd` and verify it is an existing directory,
/// using the upstream shell-tool error strings verbatim:
/// `Working directory does not exist: {path}` /
/// `Working directory is not a directory: {path}`, where `{path}` is the
/// resolved path (relative input is joined onto `cwd`).
/// An empty `workdir` validates `cwd` itself.
///
/// Machine-prefixed paths (`nope:/tmp`) are NOT special-cased here: they
/// resolve as relative paths under `cwd` and report does-not-exist. HTTP
/// shell handlers (`POST /api/shell`, `POST /api/session/{id}/shell`) must
/// detect a machine prefix before calling this and answer
/// `503 ServiceUnavailableError{service:"shell"}` instead (upstream
/// `shell-machine-cwd.test.ts`).
pub fn validate_workdir(cwd: &Path, workdir: &str) -> Result<PathBuf, String> {
    let effective = resolve(cwd, workdir);
    if !effective.exists() {
        return Err(format!("Working directory does not exist: {}", effective.display()));
    }
    if !effective.is_dir() {
        return Err(format!("Working directory is not a directory: {}", effective.display()));
    }
    Ok(effective)
}

/// Extract the `command` string from shell/tool args. `Some` only for a
/// non-empty string (the same requirement the `bash` tool applies), so
/// session-shell and global-shell handlers can reuse it for their
/// `{command, ...}` payloads before validating the working directory with
/// [`validate_workdir`] / [`shell_workdir_string`].
pub fn shell_command_string(args: &Value) -> Option<String> {
    non_empty_str_arg(args, "command").map(|s| s.to_owned())
}

/// Extract the requested working directory from shell/tool args: the
/// canonical `workdir` wins, `cwd` is honored as an alias when `workdir`
/// is absent or empty (upstream tool-input-repair semantics).
pub fn shell_workdir_string(args: &Value) -> Option<String> {
    non_empty_str_arg(args, "workdir")
        .or_else(|| non_empty_str_arg(args, "cwd"))
        .map(|s| s.to_owned())
}

/// Truncate at `max` bytes on a char boundary (plain `str::truncate` panics mid-char).
/// Sniff an ingestible media MIME type from leading bytes (upstream
/// `Mime.detectMedia` + `MEDIA_MIMES`/`Mime.audioVideo`).
pub(crate) fn detect_read_media_mime(bytes: &[u8]) -> Option<&'static str> {
    fn starts(bytes: &[u8], prefix: &[u8]) -> bool {
        bytes.starts_with(prefix)
    }
    if starts(bytes, &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if starts(bytes, &[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 18 && starts(bytes, &[0x42, 0x4d]) {
        let pixels = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
        let dib = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if matches!(dib, 12 | 16 | 40 | 52 | 56 | 64 | 108 | 124) && pixels >= 14 + dib {
            return Some("image/bmp");
        }
    }
    if starts(bytes, b"%PDF-") {
        return Some("application/pdf");
    }
    if bytes.len() >= 12 && starts(bytes, b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 12 && starts(bytes, b"RIFF") && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if starts(bytes, b"ID3") || (bytes.len() >= 2 && bytes[0] == 0xff && (bytes[1] & 0xe0) == 0xe0) {
        return Some("audio/mpeg");
    }
    if starts(bytes, b"OggS") {
        return Some("audio/ogg");
    }
    if starts(bytes, b"fLaC") {
        return Some("audio/flac");
    }
    if starts(bytes, b"FORM") && bytes.len() >= 12 && &bytes[8..12] == b"AIFF" {
        return Some("audio/aiff");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"M4A " || brand == b"M4B " {
            return Some("audio/mp4");
        }
        if brand == b"avif" || brand == b"avis" {
            return Some("image/avif");
        }
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" {
            return Some("image/heic");
        }
        if brand == b"qt  " {
            return Some("video/quicktime");
        }
        return Some("video/mp4");
    }
    if starts(bytes, &[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    None
}

fn read_media_kind(mime: &str) -> &'static str {
    if mime == "application/pdf" {
        "PDF"
    } else if mime.starts_with("audio/") {
        "Audio"
    } else if mime.starts_with("video/") {
        "Video"
    } else {
        "Image"
    }
}

fn cap_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n(truncated)", &s[..end])
}

/// Truncate at `max` bytes on a char boundary without a marker, matching
/// upstream `webfetch` conversion caps.
fn cap_bytes_plain(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn human_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn cap_lines(text: &str, max: usize) -> String {
    text.lines().take(max).collect::<Vec<_>>().join("\n")
}

/// Directories never descended into by `walk`.
fn is_excluded_dir(name: &str) -> bool {
    matches!(name, "target" | ".git" | "node_modules")
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

/// Sorted recursive walk, skipping excluded dirs and (when `skip_hidden`)
/// hidden entries. Callback returns false to stop. Returns false if the
/// walk was stopped early.
fn walk(dir: &Path, skip_hidden: bool, f: &mut impl FnMut(&Path) -> bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    entries.sort_by(|a, b| a.path().cmp(&b.path()));
    for entry in entries {
        let p = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if skip_hidden && is_hidden_name(&name) {
            continue;
        }
        if p.is_dir() {
            let excluded = is_excluded_dir(&name);
            if excluded {
                continue;
            }
            if !walk(&p, skip_hidden, f) {
                return false;
            }
        } else if !f(&p) {
            return false;
        }
    }
    true
}

fn spawn_reader<R>(reader: Option<R>, buf: Arc<Mutex<Vec<u8>>>) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    const CAP: usize = SHELL_MAX_RESULT_BYTES;
    thread::spawn(move || {
        let Some(mut reader) = reader else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut b) = buf.lock()
                        && b.len() < CAP
                    {
                        let take = n.min(CAP - b.len());
                        b.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
    })
}

fn snapshot(buf: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buf.lock().map(|b| b.clone()).unwrap_or_default()
}

/// Give a pipe-reader thread a short grace period to drain EOF after the
/// direct child exits, then stop waiting (detaching the handle): a
/// backgrounded grandchild can keep the pipe open indefinitely.
pub(crate) fn join_reader_grace<T: Send + 'static>(handle: thread::JoinHandle<T>) {
    let deadline = std::time::Instant::now() + Duration::from_millis(100);
    while !handle.is_finished() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

fn lossy(bytes: &[u8]) -> String {
    match simdutf8::basic::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Combined stdout+stderr: stderr appended after stdout, with a newline
/// inserted when stdout is non-empty and unterminated.
fn combine_stdout_stderr(stdout: &[u8], stderr: &[u8]) -> String {
    let mut out = lossy(stdout);
    let err = lossy(stderr);
    if !err.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&err);
    }
    out
}

fn format_bash_output(stdout: &[u8], stderr: &[u8], code: i32) -> String {
    let out = combine_stdout_stderr(stdout, stderr);
    format!("{out}\n(exit {code})")
}

/// Non-interactive defaults for pipe-backed shell commands so pagers,
/// prompts, ANSI styling, and progress bars do not hang or pollute captured
/// output (upstream `shell.ts` `NON_INTERACTIVE_ENV`). Interactive PTYs keep
/// their own terminal settings.
pub(crate) fn apply_non_interactive_env(command: &mut Command) {
    const DEFAULTS: &[(&str, &str)] = &[
        ("TERM", "dumb"),
        ("NO_COLOR", "1"),
        ("COLORTERM", ""),
        ("PAGER", "cat"),
        ("GIT_PAGER", "cat"),
        ("GH_PAGER", "cat"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_EDITOR", "false"),
        ("GIT_SEQUENCE_EDITOR", "false"),
        ("DEBIAN_FRONTEND", "noninteractive"),
        ("CARGO_TERM_PROGRESS_WHEN", "never"),
        ("PIP_NO_INPUT", "1"),
        ("PIP_PROGRESS_BAR", "off"),
        ("OPENCODE_TERMINAL", "1"),
    ];
    for (key, value) in DEFAULTS {
        command.env(key, value);
    }
}

struct BashOutcome {
    output: String,
    exit: Option<i32>,
    timed_out: bool,
    spawn_error: Option<String>,
}

fn run_bash(cmd: &str, cwd: &Path, timeout_ms: u64) -> String {
    let outcome = run_bash_outcome(cmd, cwd, timeout_ms);
    if let Some(error) = outcome.spawn_error {
        return format!("Error: {error}");
    }
    if outcome.timed_out {
        return format!(
            "{}(timeout after {timeout_ms}ms, killed)\n(exit -1)",
            if outcome.output.is_empty() || outcome.output.ends_with('\n') {
                outcome.output
            } else {
                format!("{}\n", outcome.output)
            }
        );
    }
    format!("{}\n(exit {})", outcome.output, outcome.exit.unwrap_or(-1))
}

/// Resolve the shell used by the `shell` tool/compat selection: configured
/// `shell`, then `$SHELL` when compatible, then bash, then `/bin/sh`.
pub(crate) fn selected_tool_shell(cwd: &Path) -> String {
    let executable = |file: &str| -> bool {
        if file.contains('/') {
            Path::new(file).is_file()
        } else {
            crate::pty_ws::find_on_path(file).is_some()
        }
    };
    let compatible = |file: &str| -> bool {
        let base = Path::new(file)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(file)
            .to_ascii_lowercase();
        base != "fish" && base != "nu"
    };
    let config_shell = crate::config::load(&cwd.display().to_string())
        .raw
        .get("shell")
        .and_then(Value::as_str)
        .filter(|shell| !shell.trim().is_empty())
        .map(str::to_string);
    if let Some(shell) = config_shell
        && compatible(&shell)
        && executable(&shell)
    {
        return shell;
    }
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.is_empty()
        && compatible(&shell)
        && executable(&shell)
    {
        return shell;
    }
    if let Some(bash) = crate::pty_ws::find_on_path("bash") {
        return bash.display().to_string();
    }
    "/bin/sh".to_string()
}

fn shell_args_for(shell: &str, command: &str) -> Vec<String> {
    let name = Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    if name == "cmd" {
        return vec!["/c".to_string(), command.to_string()];
    }
    if name == "powershell" || name == "pwsh" {
        return vec![
            "-NoLogo".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            command.to_string(),
        ];
    }
    if name == "zsh" {
        return vec!["+o".to_string(), "nomatch".to_string(), "-c".to_string(), command.to_string()];
    }
    vec!["-c".to_string(), command.to_string()]
}

fn run_bash_outcome(cmd: &str, cwd: &Path, timeout_ms: u64) -> BashOutcome {
    if cmd.trim().is_empty() {
        return BashOutcome {
            output: String::new(),
            exit: None,
            timed_out: false,
            spawn_error: Some("command is required".to_string()),
        };
    }
    let shell = selected_tool_shell(cwd);
    let shell_name = Path::new(&shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell.as_str())
        .to_ascii_lowercase();
    let merged = if matches!(shell_name.as_str(), "cmd" | "powershell" | "pwsh") {
        cmd.to_string()
    } else {
        format!("exec 2>&1\n{cmd}")
    };
    let mut command = Command::new(&shell);
    command
        .args(shell_args_for(&shell, &merged))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Upstream shell plugin exports these for tool commands
        // (`plugin/shell.ts:568-571`); `AI_AGENT` keeps an existing value.
        .env("AGENT", "1")
        .env("OPENCODE", "1");
    apply_non_interactive_env(&mut command);
    if std::env::var_os("AI_AGENT").is_none() {
        command.env("AI_AGENT", "opencode");
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return BashOutcome {
                output: String::new(),
                exit: None,
                timed_out: false,
                spawn_error: Some(e.to_string()),
            };
        }
    };
    let stdout_reader = child.stdout.take();
    let stderr_reader = child.stderr.take();
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_thread = spawn_reader(stdout_reader, Arc::clone(&stdout_buf));
    let stderr_thread = spawn_reader(stderr_reader, Arc::clone(&stderr_buf));

    let child = Arc::new(Mutex::new(child));
    let (tx, rx) = mpsc::channel::<Result<i32, std::io::Error>>();
    let waiter_child = Arc::clone(&child);
    thread::spawn(move || {
        let result = loop {
            let status = match waiter_child.lock() {
                Ok(mut guard) => guard.try_wait(),
                Err(_) => Err(std::io::Error::new(std::io::ErrorKind::Other, "child lock poisoned")),
            };
            match status {
                Ok(Some(status)) => break Ok(status.code().unwrap_or(-1)),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) => break Err(e),
            }
        };
        let _ = tx.send(result);
    });

    // `timeout_ms == 0` means wait until the command exits at this
    // layer; `execute` maps a direct foreground `0` to the default
    // timeout before calling, matching upstream (`plugin/shell.ts:498`).
    let outcome = if timeout_ms == 0 {
        match rx.recv() {
            Ok(v) => Ok(v),
            Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
        }
    } else {
        rx.recv_timeout(Duration::from_millis(timeout_ms))
    };
    match outcome {
        Ok(Ok(code)) => {
            join_reader_grace(stdout_thread);
            join_reader_grace(stderr_thread);
            BashOutcome {
                output: combine_stdout_stderr(&snapshot(&stdout_buf), &snapshot(&stderr_buf)),
                exit: Some(code),
                timed_out: false,
                spawn_error: None,
            }
        }
        Ok(Err(e)) => BashOutcome {
            output: String::new(),
            exit: None,
            timed_out: false,
            spawn_error: Some(e.to_string()),
        },
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(mut guard) = child.lock() {
                let _ = guard.kill();
                let _ = guard.wait();
            }
            // Do not join the reader threads: grandchildren may keep the
            // pipes open, and joining could block past the killed child.
            let out = combine_stdout_stderr(&snapshot(&stdout_buf), &snapshot(&stderr_buf));
            BashOutcome {
                output: out,
                exit: Some(-1),
                timed_out: true,
                spawn_error: None,
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => BashOutcome {
            output: String::new(),
            exit: None,
            timed_out: false,
            spawn_error: Some("bash waiter disconnected".to_string()),
        },
    }
}

/// Run `command` via `bash -c` in `cwd`, capturing combined stdout+stderr
/// (same stderr-after-stdout merge as the `bash` tool), capped at
/// [`MAX_OUTPUT_BYTES`] on a char boundary. Returns `(output, exit_code)`;
/// a signal-killed command reports `-1`, matching [`run_bash`].
///
/// There is no timeout (callers decide); the process is waited on directly.
///
/// `Err(message)` is spawn/wait failure only (e.g. `bash` missing or `cwd`
/// nonexistent) — never a non-zero exit, which is a successful `Ok` carrying
/// its code. Session-shell handlers map `Err` to upstream's declared
/// `503 ServiceUnavailableError{service:"shell"}` (`session-shell.test.ts`).
#[cfg(test)]
pub fn run_shell_capture(command: &str, cwd: &Path) -> Result<(String, i32), String> {
    run_shell_capture_with_pid(command, cwd, |_| {})
}

/// Like [`run_shell_capture`], reporting the spawned child pid right after
/// spawn so callers can cancel it (session shell jobs).
pub fn run_shell_capture_with_pid<F: FnOnce(u32)>(command: &str, cwd: &Path, on_pid: F) -> Result<(String, i32), String> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_non_interactive_env(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    on_pid(child.id());
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_thread = spawn_reader(child.stdout.take(), Arc::clone(&stdout_buf));
    let stderr_thread = spawn_reader(child.stderr.take(), Arc::clone(&stderr_buf));
    let status = child.wait().map_err(|e| e.to_string())?;
    join_reader_grace(stdout_thread);
    join_reader_grace(stderr_thread);
    let output = cap_bytes(
        &combine_stdout_stderr(&snapshot(&stdout_buf), &snapshot(&stderr_buf)),
        MAX_OUTPUT_BYTES,
    );
    Ok((output, status.code().unwrap_or(-1)))
}

/// Spawn a shell command with the session's selected shell, streaming merged
/// stdout/stderr into memory while reporting the child pid. Returns the raw
/// combined output (capped at `max_bytes` without a truncation marker), the
/// exit code, and whether the full output exceeded the cap.
pub fn run_shell_capture_with_shell<F: FnOnce(u32)>(
    shell: &str,
    command: &str,
    cwd: &Path,
    max_bytes: usize,
    on_pid: F,
) -> Result<(String, i32, bool), String> {
    let shell_name = Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    let merged = if matches!(shell_name.as_str(), "cmd" | "powershell" | "pwsh") {
        command.to_string()
    } else {
        format!("exec 2>&1\n{command}")
    };
    let mut cmd = Command::new(shell);
    cmd.args(shell_args_for(shell, &merged))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_non_interactive_env(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    on_pid(child.id());
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_thread = spawn_reader(child.stdout.take(), Arc::clone(&stdout_buf));
    let stderr_thread = spawn_reader(child.stderr.take(), Arc::clone(&stderr_buf));
    let status = child.wait().map_err(|e| e.to_string())?;
    join_reader_grace(stdout_thread);
    join_reader_grace(stderr_thread);
    let combined = combine_stdout_stderr(&snapshot(&stdout_buf), &snapshot(&stderr_buf));
    let truncated = combined.len() > max_bytes;
    let output = cap_bytes_plain(&combined, max_bytes);
    Ok((output, status.code().unwrap_or(-1), truncated))
}

/// Upstream `ShellResult.userNotification` for a finished session shell:
/// the synthetic inbox text plus its metadata.
pub fn session_shell_notification(shell_id: &str, command: &str, output: &str, truncated: bool, exit: Option<i32>) -> (String, Value) {
    let no_output = if exit == Some(0) {
        "(no output, exit code 0)"
    } else {
        "(no output)"
    };
    let body_output = if output.is_empty() { no_output } else { output };
    let status = match exit {
        Some(0) | None => None,
        Some(code) => Some(format!("Exit code: {code}")),
    };
    let body = match status {
        Some(status) => format!("{body_output}\n\n{status}"),
        None => body_output.to_string(),
    };
    let text = format!(
        "The following shell command was executed by the user:\n\
         <background-result kind=\"shell\" id=\"{shell_id}\" state=\"completed\" command=\"{command}\">\n\
         {body}\n</background-result>"
    );
    let mut metadata = serde_json::json!({
        "source": "shell",
        "shellID": shell_id,
        "state": "completed",
        "truncated": truncated,
    });
    if let Some(code) = exit {
        metadata["exit"] = serde_json::json!(code);
    }
    (text, metadata)
}

/// Synthetic (model-injected) text for a user session-shell command, in the
/// upstream `ShellResult.userNotification` shape
/// (`packages/core/src/shell/result.ts`, stored via `Session.shell` in
/// `packages/core/src/session/session.ts`):
/// `The following shell command was executed by the user:` followed by a
/// `<background-result kind="shell" state="completed" command="...">` block
/// whose body is the output, or `(no output)` / `(no output, exit code 0)`
/// when empty, plus a `\n\nExit code: {code}` notice for any non-zero code.
/// Upstream also carries `id="<shellID>"`, omitted here: this formatter has
/// no shell id. `command` is interpolated raw, as upstream does.
pub fn session_shell_virtual_text(command: &str, output: &str, code: i32) -> String {
    let body_output = if output.is_empty() {
        if code == 0 { "(no output, exit code 0)" } else { "(no output)" }
    } else {
        output
    };
    let body = if code == 0 {
        body_output.to_string()
    } else {
        format!("{body_output}\n\nExit code: {code}")
    };
    format!(
        "The following shell command was executed by the user:\n\
         <background-result kind=\"shell\" state=\"completed\" command=\"{command}\">\n\
         {body}\n</background-result>"
    )
}

/// Wildcard match supporting `*` (any run) and `?` (single char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn path_suffixes(rel: &str) -> Vec<&str> {
    let mut suffixes = Vec::new();
    let mut rest = rel;
    while let Some((_, tail)) = rest.split_once('/') {
        suffixes.push(tail);
        rest = tail;
    }
    suffixes
}

fn glob_matches(pattern: &str, path: &Path, root: &Path) -> bool {
    let pat = pattern.trim_start_matches("./");
    let rel = path.strip_prefix(root).unwrap_or(path);
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if let Some(rest) = pat.strip_prefix("**/") {
        if rest.contains('/') {
            return path_suffixes(&rel_str).iter().any(|&suffix| glob_match(rest, suffix));
        }
        return glob_match(rest, file_name);
    }
    if pat.contains('/') {
        return glob_match(pat, &rel_str) || path_suffixes(&rel_str).iter().any(|&suffix| glob_match(pat, suffix));
    }
    glob_match(pat, file_name)
}

fn grep_fallback(root: &Path, pat: &str, include: Option<&str>, case_sensitive: bool, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let needle = if case_sensitive { pat.to_string() } else { pat.to_lowercase() };
    let mut out = Vec::new();
    let include_root = if root.is_file() { root.parent().unwrap_or(root) } else { root };
    let mut scan = |p: &Path| {
        if let Some(include) = include
            && !glob_matches(include, p, include_root)
        {
            return true;
        }
        // `read_to_string` rejects most binary files; the NUL check covers
        // the rest (NUL is valid UTF-8 but marks binary content).
        if let Ok(contents) = std::fs::read_to_string(p) {
            if memchr::memchr(0, contents.as_bytes()).is_none() {
                for (i, line) in contents.lines().enumerate() {
                    let haystack = if case_sensitive { line.to_string() } else { line.to_lowercase() };
                    if haystack.contains(&needle) {
                        out.push(format!("{}:{}:{}", p.display(), i + 1, line));
                        // Stop at limit + 1 so `format_grep_output` can
                        // detect total > limit and append the truncation
                        // notice (CI fallback path has no `rg` output).
                        if out.len() > limit {
                            return false;
                        }
                    }
                }
            }
        }
        true
    };
    if root.is_file() {
        scan(root);
    } else {
        let _ = walk(root, true, &mut scan);
    }
    out.join("\n")
}

/// Upstream `GrepTool.render` (v2.7): grouped by file, `Found N matches`,
/// `  Line N: text` entries, and a truncation notice.
fn format_grep_output(raw: &str, limit: usize) -> (String, usize, bool) {
    let mut entries: Vec<(&str, &str, &str)> = Vec::new();
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let Some((path, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((number, text)) = rest.split_once(':') else {
            continue;
        };
        entries.push((path, number, text));
    }
    if entries.is_empty() {
        return ("No matches found".to_string(), 0, false);
    }
    let total = entries.len();
    let cut_entries = total > limit;
    entries.truncate(limit);
    let shown = entries.len();
    let mut lines: Vec<String> = vec![format!("Found {shown} matches")];
    let mut current = "";
    for (path, number, text) in &entries {
        if current != *path {
            if !current.is_empty() {
                lines.push(String::new());
            }
            lines.push(format!("{path}:"));
            current = path;
        }
        lines.push(format!("  Line {number}: {text}"));
    }
    let truncated = cut_entries || total > shown;
    if truncated {
        lines.push(String::new());
        lines.push(format!(
            "(Results are truncated: showing first {shown} results. Consider using a more specific path or pattern.)"
        ));
    }
    (lines.join("\n"), shown, truncated)
}

/// Integer-or-float timeout argument (truncated toward zero), tolerating
/// fractional JSON numbers for `bash` milliseconds and `webfetch` seconds.
fn timeout_number_arg(args: &Value, key: &str) -> Option<u64> {
    u64_arg(args, key).or_else(|| {
        args.get(key)
            .and_then(|v| v.as_f64())
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    })
}

/// Remove `<tag>...</tag>` blocks (including their contents) case-insensitively.
/// Crude by design: an unclosed block swallows the rest of the input.
fn remove_tag_block(input: &str, tag: &str) -> String {
    // ASCII lowercasing preserves byte length, so indices align with `input`.
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(input.len());
    let mut rest_start = 0usize;
    let mut search_from = 0usize;
    loop {
        let Some(open_at) = lower[search_from..].find(&open).map(|i| search_from + i) else {
            break;
        };
        let after = open_at + open.len();
        let boundary = lower
            .as_bytes()
            .get(after)
            .map(|b| matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
            .unwrap_or(true);
        if !boundary {
            search_from = after;
            continue;
        }
        out.push_str(&input[rest_start..open_at]);
        let Some(gt_rel) = lower[after..].find('>') else {
            rest_start = input.len();
            break;
        };
        let content_start = after + gt_rel + 1;
        rest_start = match lower[content_start..].find(&close) {
            Some(close_rel) => {
                let close_after = content_start + close_rel + close.len();
                match lower[close_after..].find('>') {
                    Some(close_gt_rel) => close_after + close_gt_rel + 1,
                    None => input.len(),
                }
            }
            None => input.len(),
        };
        search_from = rest_start;
        if rest_start >= input.len() {
            break;
        }
    }
    out.push_str(&input[rest_start..]);
    out
}

fn is_block_tag(tag: &str) -> bool {
    let inner = tag.trim_start_matches('<').trim_end_matches('>');
    let inner = inner.trim_start_matches('/');
    let name: String = inner.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    matches!(
        name.to_ascii_lowercase().as_str(),
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

fn decode_html_entities(input: &str) -> String {
    const ENTITIES: [(&str, &str); 7] = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&#39;", "'"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
    ];
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let rest = &input[i..];
        if let Some((entity, replacement)) = ENTITIES.iter().find(|(e, _)| rest.starts_with(e)) {
            out.push_str(replacement);
            i += entity.len();
        } else {
            let ch = rest.chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Crude HTML-to-text: drop script/style blocks, strip tags (block tags
/// become line breaks), decode common entities, trim lines.
fn strip_html(input: &str) -> String {
    let no_script = remove_tag_block(input, "script");
    let no_style = remove_tag_block(&no_script, "style");
    let mut text = String::with_capacity(no_style.len());
    let mut i = 0usize;
    while i < no_style.len() {
        let ch = no_style[i..].chars().next().unwrap_or('\0');
        if ch == '<' {
            match no_style[i..].find('>') {
                Some(rel) => {
                    if is_block_tag(&no_style[i..=i + rel]) {
                        text.push('\n');
                    }
                    i += rel + 1;
                }
                None => break,
            }
        } else {
            text.push(ch);
            i += ch.len_utf8();
        }
    }
    let decoded = decode_html_entities(&text);
    decoded
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// --- Pure HTTP helpers: Range header + response Content-Type ---
//
// Wiring points (audit, Round10-14):
// * `read` tool: its `offset`/`limit` are signed *line* numbers
//   (`i64_arg(args, "offset")` in `execute`), not bytes, and its tool
//   schema has no Range argument, so `parse_range_header` is NOT wired
//   there. Byte ranges belong to HTTP file serving, which already has
//   a private size-aware parser (`routes_misc::parse_byte_range`,
//   `ByteRange`); those callers can reuse `parse_range_header` /
//   [`resolve_range_header`] here instead of duplicating the grammar.
// * `webfetch` tool: `run_webfetch` below uses `content_type_kind` /
//   [`webfetch_content_type_error`] via `convert_webfetch_body`.
//   `text/html` is deliberately NOT rejected there: `format=text` /
//   `markdown` strip it and `format=html` returns it raw (existing
//   behaviour/tests). Only `Binary` kinds are rejected, with upstream's
//   `Unsupported fetched image/file content type: …` wording. `Html`
//   rejection belongs to callers that cannot render markup (e.g. a media
//   route), which can match on `ContentKind::Html` themselves.

/// Coarse classification of a response media type. Parameters
/// (`; charset=…`) and case are ignored; see [`content_type_kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    Text,
    Json,
    Html,
    Binary,
}

impl ContentKind {
    /// `Text`/`Json`/`Html` carry readable text; `Binary` does not.
    #[allow(dead_code)]
    pub const fn is_textual(self) -> bool {
        matches!(self, ContentKind::Text | ContentKind::Json | ContentKind::Html)
    }
}

fn media_type_of(ct: &str) -> String {
    ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// Classify a `Content-Type` header value into a [`ContentKind`].
/// `text/html` and `application/xhtml+xml` are `Html`;
/// `application/json`, `text/json`, and any `…+json` subtype are
/// `Json`; other `text/*`, `application/xml`, and `…+xml` subtypes
/// are `Text`. Everything else — including empty or malformed values
/// with no `/` — is `Binary` (never assume unknown bytes are text).
pub fn content_type_kind(ct: &str) -> ContentKind {
    let media = media_type_of(ct);
    match media.as_str() {
        "text/html" | "application/xhtml+xml" => ContentKind::Html,
        "application/json" | "text/json" => ContentKind::Json,
        _ if media.contains('/') && media.ends_with("+json") => ContentKind::Json,
        _ if media.starts_with("text/") => ContentKind::Text,
        "application/xml" => ContentKind::Text,
        _ if media.contains('/') && media.ends_with("+xml") => ContentKind::Text,
        "application/javascript" | "application/x-javascript" | "application/ecmascript" => ContentKind::Text,
        _ => ContentKind::Binary,
    }
}

/// Typed error for a media type that cannot be read as text:
/// `Some("UnsupportedContentType: {media-type}")` for [`ContentKind::Binary`]
/// (`<missing>` when no media type is present), else `None`. In
/// particular `text/html` yields `None` here — see the module note
/// above on why `webfetch` must not reject it.
#[allow(dead_code)]
pub fn unsupported_content_type_error(ct: &str) -> Option<String> {
    if content_type_kind(ct) == ContentKind::Binary {
        let media = ct.split(';').next().unwrap_or("").trim();
        let shown = if media.is_empty() { "<missing>" } else { media };
        Some(format!("UnsupportedContentType: {shown}"))
    } else {
        None
    }
}

#[allow(dead_code)]
fn parse_range_digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[allow(dead_code)]
fn strip_bytes_unit(t: &str) -> Option<&str> {
    if t.len() >= 6 && t[..6].eq_ignore_ascii_case("bytes=") {
        Some(&t[6..])
    } else {
        None
    }
}

/// Parse a single RFC 7233 `Range` byte-range header value into
/// `(start, end)` with an inclusive end: `bytes=0-499` gives
/// `Some((0, Some(499)))`, `bytes=500-` gives `Some((500, None))`.
/// The unit is case-insensitive and optional whitespace around
/// `=`/`-` is tolerated. Returns `None` for anything else: other
/// units, multi-ranges (`bytes=0-1,3-4`, single-range only here),
/// `end < start`, overflow, non-digits, and suffix ranges
/// (`bytes=-500`) — a suffix's start depends on the resource length,
/// which this signature lacks; use [`resolve_range_header`] (which
/// takes the length) for those.
#[allow(dead_code)]
pub fn parse_range_header(h: &str) -> Option<(u64, Option<u64>)> {
    if !h.is_ascii() {
        return None;
    }
    let rest = strip_bytes_unit(h.trim())?.trim();
    if rest.contains(',') {
        return None;
    }
    let (a, b) = rest.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        // Suffix range (or `-` alone): unrepresentable without a length.
        return None;
    }
    let start = parse_range_digits(a)?;
    let end = if b.is_empty() {
        None
    } else {
        let end = parse_range_digits(b)?;
        if end < start {
            return None;
        }
        Some(end)
    };
    Some((start, end))
}

/// Resolve a single RFC 7233 byte-range against a resource of
/// `size` bytes, returning inclusive `(start, end)` clamped to the
/// resource. Handles suffix ranges (`bytes=-500` = last 500 bytes).
/// `None` when the header is invalid (see [`parse_range_header`]),
/// unsatisfiable for `size` (start at/past EOF, zero suffix, or an
/// empty resource) — callers needing a 416-vs-ignore distinction
/// should keep a tri-state parser like `routes_misc::ByteRange`.
#[allow(dead_code)]
pub fn resolve_range_header(h: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    if let Some((start, end)) = parse_range_header(h) {
        if start >= size {
            return None;
        }
        return Some((start, end.unwrap_or(size - 1).min(size - 1)));
    }
    // Suffix form: `bytes=-N` (last N bytes).
    if !h.is_ascii() {
        return None;
    }
    let rest = strip_bytes_unit(h.trim())?.trim();
    let n_str = rest.strip_prefix('-')?.trim();
    let n = parse_range_digits(n_str)?;
    if n == 0 {
        return None;
    }
    Some((size.saturating_sub(n), size - 1))
}

/// Marker prefix for the Content-Type trailer `run_webfetch` asks
/// curl to append (`-w`): a sentinel line is used instead of a bare
/// trailing newline so a missing trailer is unambiguous and a body
/// is never mistaken for the header value.
const WEBFETCH_CT_MARKER: &str = "__opencode_rust_content_type__:";

/// Split a `run_webfetch` stdout payload into `(body, content_type)`;
/// the content type is `None` when the trailer marker is absent
/// (older curl / failed write-out), never a guessed body line.
fn split_webfetch_content_type(raw: &str) -> (&str, Option<&str>) {
    let needle = format!("\n{WEBFETCH_CT_MARKER}");
    match raw.rfind(&needle) {
        Some(idx) => {
            let ct_start = idx + needle.len();
            (&raw[..idx], Some(raw[ct_start..].trim()))
        }
        None => (raw, None),
    }
}

/// `webfetch` media-type error, using upstream's model-facing strings
/// (`plugin/webfetch.ts:169-173`): images (except SVG, which is textual)
/// are called out separately from other non-text files.
fn webfetch_content_type_error(ct: &str) -> Option<String> {
    let media = media_type_of(ct);
    let shown = if media.is_empty() { "<missing>" } else { media.as_str() };
    if media.starts_with("image/") && media != "image/svg+xml" && media != "image/vnd.fastbidsheet" {
        return Some(format!("Unsupported fetched image content type: {shown}"));
    }
    if content_type_kind(ct) == ContentKind::Binary {
        return Some(format!("Unsupported fetched file content type: {shown}"));
    }
    None
}

/// Convert a fetched body for `webfetch`, or return the typed error for
/// non-textual media types.
/// With a present `Content-Type`: `Html` is stripped unless
/// `format == "html"` (raw), `Text`/`Json` pass through untouched
/// (no tag/entity stripping of non-HTML), `Binary` is rejected.
/// With no header (empty `content_type`), keep the legacy behaviour
/// for header-less servers: strip unless `format == "html"`.
fn convert_webfetch_body(body: &str, format: &str, content_type: &str) -> Result<String, String> {
    if content_type.trim().is_empty() {
        return Ok(if format == "html" { body.to_string() } else { strip_html(body) });
    }
    if let Some(err) = webfetch_content_type_error(content_type) {
        return Err(err);
    }
    Ok(match content_type_kind(content_type) {
        ContentKind::Html => {
            if format == "html" {
                body.to_string()
            } else {
                strip_html(body)
            }
        }
        ContentKind::Text | ContentKind::Json => body.to_string(),
        ContentKind::Binary => unreachable!("rejected by webfetch_content_type_error above"),
    })
}

fn webfetch_accept(format: &str) -> &'static str {
    match format {
        "markdown" => "text/markdown;q=1.0, text/x-markdown;q=0.9, text/plain;q=0.8, text/html;q=0.7, */*;q=0.1",
        "text" => "text/plain;q=1.0, text/markdown;q=0.9, text/html;q=0.8, */*;q=0.1",
        _ => "text/html;q=1.0, application/xhtml+xml;q=0.9, text/plain;q=0.8, text/markdown;q=0.7, */*;q=0.1",
    }
}

fn run_webfetch(url: &str, format: &str, timeout_secs: u64) -> String {
    // Upstream `webfetch` timeout is seconds (`plugin/webfetch.ts:15-16,22`).
    let effective_secs = if timeout_secs == 0 {
        DEFAULT_WEBFETCH_TIMEOUT_SECS
    } else {
        timeout_secs.min(MAX_WEBFETCH_TIMEOUT_SECS)
    };
    // `-w` appends the final response's Content-Type behind a
    // sentinel marker (see `split_webfetch_content_type`); curl
    // reports the last redirect's type.
    let trailer = format!("\n{WEBFETCH_CT_MARKER}%{{content_type}}");
    let output = Command::new("curl")
        .arg("-fsSL")
        .arg("--max-time")
        .arg(effective_secs.to_string())
        .arg("--max-filesize")
        .arg(MAX_WEBFETCH_BYTES.to_string())
        .arg("-A")
        .arg("Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; OpenCode-User/1.0; +https://opencode.ai")
        .arg("-H")
        .arg(format!("Accept: {}", webfetch_accept(format)))
        .arg("-H")
        .arg("Accept-Language: en-US,en;q=0.9")
        .arg("-w")
        .arg(&trailer)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match output {
        Err(e) => format!("Error: {e}"),
        Ok(o) if o.status.success() => {
            let raw = lossy(&o.stdout);
            let (body, content_type) = split_webfetch_content_type(&raw);
            // Upstream caps the fetched body at MAX_RESPONSE_BYTES
            // (html-markdown.ts:50) and rejects binary media before
            // conversion; `text/html` is accepted for every format.
            if body.len() > MAX_WEBFETCH_BYTES {
                return format!("Error: Response too large (exceeds {MAX_WEBFETCH_BYTES} byte limit)");
            }
            match convert_webfetch_body(body, format, content_type.unwrap_or("")) {
                Ok(converted) => cap_bytes_plain(&converted, MAX_WEBFETCH_BYTES),
                Err(e) => format!("Error: {e}"),
            }
        }
        Ok(o) => {
            let code = o.status.code().unwrap_or(-1);
            if code == 63 {
                return format!("Error: Response too large (exceeds {MAX_WEBFETCH_BYTES} byte limit)");
            }
            if code == 28 {
                return "Error: Request timed out".to_string();
            }
            let err = lossy(&o.stderr);
            let err = err.trim();
            if err.is_empty() {
                format!("Error: curl failed with exit code {code}")
            } else {
                format!("Error: {err}")
            }
        }
    }
}

/// Percent-encode a query component (`application/x-www-form-urlencoded`
/// style: space becomes `+`, unreserved bytes pass through).
pub(crate) fn percent_encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Percent-decode (`%XX` bytes, `+` as space); invalid UTF-8 decodes lossily.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                // Byte-wise hex parse: slicing `input` here could split a
                // multi-byte char after an invalid `%`.
                let byte = (bytes[i + 1] as char)
                    .to_digit(16)
                    .and_then(|hi| (bytes[i + 2] as char).to_digit(16).map(|lo| (hi << 4) | lo));
                match byte {
                    Some(byte) => {
                        out.push(byte as u8);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Strip tags from an HTML fragment and collapse whitespace to single spaces.
fn html_fragment_text(raw: &str) -> String {
    strip_html(raw).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract the `href` attribute value from an opening tag (entity-decoded).
fn extract_href_attr(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let eq = lower.find("href")? + "href".len();
    let rest = &tag[eq..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let value = if let Some(stripped) = rest.strip_prefix('"').or_else(|| rest.strip_prefix('\'')) {
        stripped.split(rest.chars().next().unwrap_or('"')).next()?
    } else {
        rest.split_whitespace().next().unwrap_or("")
    };
    Some(decode_html_entities(value))
}

/// Resolve a DuckDuckGo result href: decode the `uddg` redirect parameter
/// when present, otherwise keep the href (prefixing `https:` when
/// protocol-relative).
fn resolve_ddg_href(href: &str) -> String {
    if let Some(qpos) = href.find('?') {
        for param in href[qpos + 1..].split('&') {
            if let Some(value) = param.strip_prefix("uddg=") {
                return percent_decode(value);
            }
        }
    }
    if let Some(rest) = href.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        href.to_string()
    }
}

/// Inner text of the anchor whose class attribute sits at `class_pos`
/// (in a lowercased copy of `html` with identical byte indices):
/// returns `(opening_tag_slice, inner_html, end_after_close_tag)`.
fn anchor_parts<'a>(html: &'a str, lower: &str, class_pos: usize) -> Option<(&'a str, &'a str, usize)> {
    let tag_start = lower[..class_pos].rfind('<')?;
    let tag_end = class_pos + lower[class_pos..].find('>')?;
    let content_start = tag_end + 1;
    let close_rel = lower[content_start..].find("</a>")?;
    let content_end = content_start + close_rel;
    Some((
        &html[tag_start..=tag_end],
        &html[content_start..content_end],
        content_end + "</a>".len(),
    ))
}

/// Parse DuckDuckGo HTML search results into `(title, url, snippet)`
/// triples, in page order. URLs are decoded from the `uddg` redirect
/// parameter; titles and snippets have tags stripped and entities decoded.
pub fn parse_ddg_html(html: &str) -> Vec<(String, String, String)> {
    // ASCII lowercasing preserves byte length, so indices into `lower`
    // are valid indices into `html`.
    let lower = html.to_ascii_lowercase();
    let mut results = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("result__a") {
        let class_pos = search_from + rel;
        let Some((tag, title_raw, after_title)) = anchor_parts(html, &lower, class_pos) else {
            break;
        };
        let title = html_fragment_text(title_raw);
        let url = extract_href_attr(tag).map(|h| resolve_ddg_href(&h)).unwrap_or_default();

        // The snippet is the `result__snippet` anchor after this title
        // but before the next result (if any).
        let snippet = {
            let next_a = lower[after_title..].find("result__a").map(|r| after_title + r);
            match lower[after_title..].find("result__snippet") {
                Some(srel) if next_a.is_none_or(|na| after_title + srel < na) => {
                    let snippet_pos = after_title + srel;
                    anchor_parts(html, &lower, snippet_pos)
                        .map(|(_, raw, _)| html_fragment_text(raw))
                        .unwrap_or_default()
                }
                _ => String::new(),
            }
        };
        results.push((title, url, snippet));
        search_from = after_title;
    }
    results
}

fn format_websearch_output(query: &str, results: &[(String, String, String)], count: usize) -> String {
    let shown: Vec<String> = results
        .iter()
        .take(count)
        .enumerate()
        .map(|(i, (title, url, snippet))| format!("{}. {title}\n   {url}\n   {snippet}", i + 1))
        .collect();
    if shown.is_empty() {
        format!("No results for query: {query}")
    } else {
        cap_bytes(&shown.join("\n"), MAX_OUTPUT_BYTES)
    }
}

fn run_websearch(query: &str, count: usize) -> String {
    let url = format!("https://html.duckduckgo.com/html/?q={}", percent_encode_query_component(query));
    let output = Command::new("curl")
        .arg("-fsSL")
        .arg("-A")
        .arg("opencode-rust/0.1")
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match output {
        Err(e) => format!("Error: {e}"),
        Ok(o) if o.status.success() => {
            let html = lossy(&o.stdout);
            format_websearch_output(query, &parse_ddg_html(&html), count)
        }
        Ok(o) => {
            let err = lossy(&o.stderr);
            let err = err.trim();
            if err.is_empty() {
                format!("Error: curl failed with exit code {}", o.status.code().unwrap_or(-1))
            } else {
                format!("Error: {err}")
            }
        }
    }
}

/// Managed-policy permission request for one local tool call, mirroring
/// upstream `ManagedPolicy.ToolRequest` (`packages/core/src/managed-policy.ts:45-50`):
/// `action` is the permission action the tool asserts under, `resources` are
/// the strings that action is checked against, and `save` is what an
/// "always" reply would persist for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPermissionRequest {
    pub action: String,
    pub resources: Vec<String>,
    pub save: Vec<String>,
    /// Upstream permission request metadata (`{}` by default; scanner
    /// `reason` for an unanalyzable shell command).
    pub metadata: Value,
}

/// Permission action a Rust tool name asserts under. Upstream renames two
/// tools here: its shell tool is `shell` (Rust calls it `bash`), and its
/// write/edit/patch leaves all assert `edit` (`tool/plugin/write.ts:50`,
/// `edit.ts:297`, `file-write.ts:74`). Rust `list` is a directory read, so
/// it asserts `read` like upstream's read tool on a directory. Every other
/// tool asserts under its own name (`grep.ts:105`, `glob.ts:69`,
/// `webfetch.ts:150`, `websearch.ts:59` all use `action: name`), and
/// unknown tools keep their name so a deny can still match them.
pub fn tool_permission_action(name: &str) -> &str {
    match name {
        "bash" | "shell" => "shell",
        "write" | "edit" | "patch" => "edit",
        "list" => "read",
        // Machine tools: the catalog-filter action is the (flattened)
        // effective name, upstream's default for registrations without
        // an explicit permission option (`tool/AGENTS.md:53`). The leaf
        // asserts themselves use read/edit/machine_forward — see
        // `machine_tool_permission_requests`. Dotted codemode aliases
        // canonicalize to the same action.
        "machine.list" => "machine_list",
        "machine.copy" => "machine_copy",
        "machine.move" => "machine_move",
        "machine.forward" => "machine_forward",
        "machine.unforward" => "machine_unforward",
        other => other,
    }
}

/// Upstream `Permission.site` (`packages/core/src/permission.ts:145-149`):
/// what "Allow always" saves for a web URL — its origin, with and without a
/// path. A URL with credentials or whitespace in its site, or with `*`/`?`
/// wildcards anywhere, gets no fixed origin: it saves only itself (or
/// nothing, when it contains a wildcard).
pub(crate) fn permission_site(url: &str) -> Vec<String> {
    let lower = url.to_ascii_lowercase();
    let scheme_len = if lower.starts_with("https://") {
        Some(8)
    } else if lower.starts_with("http://") {
        Some(7)
    } else {
        None
    };
    if let Some(scheme_len) = scheme_len {
        let rest = &url[scheme_len..];
        let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
        let host = &rest[..end];
        if !host.is_empty() && !host.contains('@') && !host.chars().any(|c: char| c.is_whitespace() || c == '*') {
            let origin = &url[..scheme_len + end];
            return vec![origin.to_string(), format!("{origin}/*")];
        }
    }
    if url.contains('*') || url.contains('?') {
        Vec::new()
    } else {
        vec![url.to_string()]
    }
}

/// Derive the [`ToolPermissionRequest`] for a tool call without executing
/// it. Resources follow each upstream leaf's `permission.assert` input:
/// file tools assert their target resource (save: the same resource,
/// upstream's per-machine `always()` pattern approximated by the resource
/// itself), grep/glob assert the pattern (save `*`), webfetch asserts the
/// URL without its fragment (save `Permission.site(url)`), websearch
/// asserts the query (save `*`), and shell asserts the whole command
/// string (upstream asserts the scanner's per-subcommand resources; Rust
/// has no portable shell scanner, so the full command is the resource and
/// the save candidate). A call whose resource argument is missing or
/// empty derives no resources, so managed policy cannot match it — the
/// tool itself then reports the missing argument, exactly as before.
pub fn tool_permission_request(name: &str, args: &Value, cwd: &Path) -> ToolPermissionRequest {
    if name == "bash" || name == "shell" {
        let Some(command) = shell_command_string(args) else {
            return ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "shell".to_string(),
                resources: Vec::new(),
                save: Vec::new(),
            };
        };
        let cwd_text = cwd.to_string_lossy().to_string();
        let target = crate::shell_parse::resolve_shell_cwd(&cwd_text, shell_workdir_string(args).as_deref());
        return match crate::shell_parse::permission_requests(&command, "bash", &target, &cwd_text, None, false) {
            crate::shell_parse::ShellPermissionOutcome::Opaque { reason } => ToolPermissionRequest {
                metadata: serde_json::json!({"reason": reason}),
                action: "shell".to_string(),
                resources: vec![command],
                save: Vec::new(),
            },
            crate::shell_parse::ShellPermissionOutcome::Requests(requests) => {
                if let Some(shell) = requests.into_iter().find(|request| request.action == "shell") {
                    ToolPermissionRequest {
                        metadata: shell
                            .reason
                            .map(|reason| serde_json::json!({"reason": reason}))
                            .unwrap_or_else(|| serde_json::json!({})),
                        action: shell.action,
                        resources: shell.resources,
                        save: shell.save.unwrap_or_default(),
                    }
                } else {
                    ToolPermissionRequest {
                        metadata: serde_json::json!({}),
                        action: "shell".to_string(),
                        resources: Vec::new(),
                        save: Vec::new(),
                    }
                }
            }
        };
    }
    if name == "handoff" {
        let message = str_arg(args, "message").unwrap_or("").to_string();
        return ToolPermissionRequest {
            metadata: serde_json::json!({"message": message, "required": true}),
            action: "handoff".to_string(),
            resources: vec!["*".to_string()],
            save: Vec::new(),
        };
    }
    // Machine tools (round46 P3): the single-request form returns the
    // primary leaf assert — `read` on the source for copy/move,
    // `machine_forward` for forward, none for list/unforward (upstream
    // asserts nothing there). The full upstream assert sequence is
    // `machine_tool_permission_requests`, which the session prompt loop
    // evaluates in order; when the transfer is invalid before any
    // assert would run (unresolvable path, no machine, same machine),
    // the request carries no resources so managed policy cannot preempt
    // the tool's own validation error.
    if name == "opencode_list_mcp_events" {
        let server = non_empty_str_arg(args, "server").unwrap_or("").to_string();
        return ToolPermissionRequest {
            metadata: serde_json::json!({}),
            action: "opencode_list_mcp_events".to_string(),
            resources: if server.is_empty() { Vec::new() } else { vec![server.clone()] },
            save: if server.is_empty() { Vec::new() } else { vec![server] },
        };
    }
    if let Some(canonical) = canonical_machine_tool_name(name) {
        let empty = |action: &str| ToolPermissionRequest {
            metadata: serde_json::json!({}),
            action: action.to_string(),
            resources: Vec::new(),
            save: Vec::new(),
        };
        return match canonical {
            "machine_copy" | "machine_move" => match machine_transfer_pair(args, cwd) {
                Some((source, _)) => ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action: "read".to_string(),
                    resources: vec![source.resource.clone()],
                    save: vec![machine_always_resource(&source)],
                },
                None => empty("read"),
            },
            "machine_forward" => match parse_machine_forward_input(args) {
                Ok(forward) => {
                    let resource = format!(
                        "{}:{} {}:{}",
                        forward.from_machine, forward.from_port, forward.to_machine, forward.to_port
                    );
                    ToolPermissionRequest {
                        metadata: serde_json::json!({}),
                        action: "machine_forward".to_string(),
                        resources: vec![resource.clone()],
                        save: vec![resource],
                    }
                }
                Err(_) => empty("machine_forward"),
            },
            _ => empty(canonical),
        };
    }
    let action = tool_permission_action(name).to_string();
    let file_resource = |given: &str| permission_file_resource(cwd, given);
    let (resources, save): (Vec<String>, Vec<String>) = match name {
        "read" => match file_path_arg(args) {
            Some(given) => {
                let resource = file_resource(given);
                (vec![resource.clone()], vec!["*".to_string()])
            }
            None => (Vec::new(), Vec::new()),
        },
        "write" | "edit" => match file_path_arg(args) {
            Some(given) => {
                let resource = file_resource(given);
                (vec![resource], vec!["*".to_string()])
            }
            None => (Vec::new(), Vec::new()),
        },
        "list" => {
            let given = non_empty_str_arg(args, "path").unwrap_or(".");
            let resource = file_resource(given);
            (vec![resource], vec!["*".to_string()])
        }
        "grep" | "glob" => match non_empty_str_arg(args, "pattern") {
            Some(pattern) => (vec![pattern.to_string()], vec!["*".to_string()]),
            None => (Vec::new(), Vec::new()),
        },
        "webfetch" => match non_empty_str_arg(args, "url") {
            Some(url_raw) => {
                let url = url_raw.trim().split('#').next().unwrap_or_default().to_string();
                let save = permission_site(&url);
                if url.is_empty() {
                    (Vec::new(), Vec::new())
                } else {
                    (vec![url], save)
                }
            }
            None => (Vec::new(), Vec::new()),
        },
        "websearch" => match non_empty_str_arg(args, "query") {
            Some(query) => (vec![query.trim().to_string()], vec!["*".to_string()]),
            None => (Vec::new(), Vec::new()),
        },
        "execute" => (vec!["*".to_string()], vec!["*".to_string()]),
        "question" | "todowrite" => {
            let save = if name == "todowrite" { vec!["*".to_string()] } else { Vec::new() };
            (vec!["*".to_string()], save)
        }
        "skill" => match non_empty_str_arg(args, "id") {
            Some(id) => crate::mcp_runtime::skill_permission_approval(&cwd.to_string_lossy(), id),
            None => (Vec::new(), Vec::new()),
        },
        "subagent" => match non_empty_str_arg(args, "agent") {
            Some(agent) => (vec![agent.to_string()], vec![agent.to_string()]),
            None => (Vec::new(), Vec::new()),
        },
        "patch" => {
            let Some(patch_text) = non_empty_str_arg(args, "patchText") else {
                return ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action,
                    resources: Vec::new(),
                    save: Vec::new(),
                };
            };
            let Ok(hunks) = crate::patch_tool::parse(patch_text) else {
                return ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action,
                    resources: Vec::new(),
                    save: Vec::new(),
                };
            };
            if hunks.is_empty() {
                return ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action,
                    resources: Vec::new(),
                    save: Vec::new(),
                };
            }
            let mut resources: Vec<String> = Vec::new();
            let mut push = |given: &str| {
                let resource = permission_file_resource(cwd, given);
                if !resources.contains(&resource) {
                    resources.push(resource);
                }
            };
            for hunk in &hunks {
                match hunk {
                    crate::patch_tool::Hunk::Add { path, .. } | crate::patch_tool::Hunk::Delete { path } => push(path),
                    crate::patch_tool::Hunk::Update { path, move_path, .. } => {
                        push(path);
                        if let Some(move_path) = move_path {
                            push(move_path);
                        }
                    }
                }
            }
            let save = if resources.is_empty() { Vec::new() } else { vec!["*".to_string()] };
            return ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action,
                resources,
                save,
            };
        }
        _ => (Vec::new(), Vec::new()),
    };
    let metadata = match name {
        "write" => file_path_arg(args).and_then(|given| {
            let content = str_arg(args, "content")?;
            let path = resolve(cwd, given);
            let resource = resource_name(cwd, &path, given);
            let before = if path.exists() {
                std::fs::read_to_string(&path).unwrap_or_default()
            } else {
                String::new()
            };
            let status = if path.exists() { "modified" } else { "added" };
            Some(serde_json::json!({
                "files": [file_diff_entry(&resource, &before, content, status)]
            }))
        }),
        "edit" => file_path_arg(args).and_then(|given| {
            let old = str_arg(args, "oldString")?;
            let new = str_arg(args, "newString")?;
            if old.is_empty() || old == new {
                return None;
            }
            let path = resolve(cwd, given);
            let resource = resource_name(cwd, &path, given);
            let before = std::fs::read_to_string(&path).ok()?;
            let after = if bool_arg(args, "replaceAll") || bool_arg(args, "replace_all") {
                before.replace(old, new)
            } else {
                before.replacen(old, new, 1)
            };
            if after == before {
                return None;
            }
            Some(serde_json::json!({
                "files": [file_diff_entry(&resource, &before, &after, "modified")]
            }))
        }),
        _ => None,
    }
    .unwrap_or_else(|| serde_json::json!({}));
    ToolPermissionRequest {
        metadata,
        action,
        resources,
        save,
    }
}

/// Outcome of managed-policy evaluation for one tool call, mirroring
/// upstream `ManagedPolicy.toolPolicy` + `saveDenied`
/// (`packages/core/src/managed-policy.ts:53-100`) as consumed by
/// `Permission.evaluateInput` (`packages/core/src/permission.ts:248-294`):
/// a `tool.use` deny decides `deny` first, an
/// `experimental.tool.auto` deny downgrades the call to `ask` (never an
/// automatic allow), and `save_denied` records whether
/// `experimental.permission.save` denies persisting or replaying approvals
/// for this request (resources and save candidates alike) — when set, no
/// approval may be saved for the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPolicyDecision {
    Allow { save_denied: bool },
    Deny { message: String, save_denied: bool },
    Ask { save_denied: bool },
}

impl ToolPolicyDecision {
    /// Whether `experimental.permission.save` denied this request; the
    /// prompt loop matches the variants directly, tests read it here.
    #[allow(dead_code)]
    pub fn save_denied(&self) -> bool {
        match self {
            ToolPolicyDecision::Allow { save_denied }
            | ToolPolicyDecision::Deny { save_denied, .. }
            | ToolPolicyDecision::Ask { save_denied } => *save_denied,
        }
    }
}

/// Evaluate managed policy for `request` through `match_effect`, the
/// `(action, resource) -> effect` lookup (`policy_match_effect` in
/// practice). Resources are checked as `"{action}:{resource}"`, upstream's
/// `toolPolicy`/`saveDenied` resource shape. The opaque-shell arm of
/// upstream `toolPolicy` (a shell command the portable scanner could not
/// analyze, needing approval when a broad `tool.use`/
/// `experimental.tool.auto` deny exists) is not evaluated here: Rust has
/// no shell scanner, so no request carries a scanner `reason`. Broad
/// managed denies still match the whole-command shell resource directly.
pub fn decide_tool_policy_with<F: Fn(&str, &str) -> Option<String>>(
    request: &ToolPermissionRequest,
    match_effect: F,
) -> ToolPolicyDecision {
    let managed = |policy: &str, resource: &str| match_effect(policy, &format!("{}:{}", request.action, resource));
    let save_denied = request
        .resources
        .iter()
        .chain(request.save.iter())
        .any(|resource| managed("experimental.permission.save", resource).as_deref() == Some("deny"));
    for resource in &request.resources {
        if managed("tool.use", resource).as_deref() == Some("deny") {
            return ToolPolicyDecision::Deny {
                message: format!("Blocked by configuration policy: tool.use denies {}:{}", request.action, resource),
                save_denied,
            };
        }
    }
    if request
        .resources
        .iter()
        .any(|resource| managed("experimental.tool.auto", resource).as_deref() == Some("deny"))
    {
        return ToolPolicyDecision::Ask { save_denied };
    }
    ToolPolicyDecision::Allow { save_denied }
}

/// [`decide_tool_policy_with`] over the configuration documents for
/// `directory` (earliest-loaded document wins, last matching rule inside
/// it), via `crate::routes_misc::policy_match_effect`.
pub fn decide_tool_policy(directory: &str, request: &ToolPermissionRequest) -> ToolPolicyDecision {
    let decision = decide_tool_policy_with(request, |action, resource| {
        crate::routes_misc::policy_match_effect(directory, action, resource)
    });
    // Upstream `toolPolicy` opaque-shell arm: an unanalyzable shell command
    // requires approval when a broad shell `tool.use` or
    // `experimental.tool.auto` deny exists (a later broad allow can lift it).
    if matches!(decision, ToolPolicyDecision::Allow { .. })
        && request.action == "shell"
        && request.metadata.get("reason").is_some_and(Value::is_string)
        && (crate::routes_misc::opaque_shell_denied(directory, "tool.use")
            || crate::routes_misc::opaque_shell_denied(directory, "experimental.tool.auto"))
    {
        return ToolPolicyDecision::Ask {
            save_denied: decision.save_denied(),
        };
    }
    decision
}

/// Derive the full permission request sequence for a tool call in the
/// prompt loop. Shell calls mirror upstream `ShellPermissions.requests`
/// (directory resolution, external-directory boundary, scanner resources
/// and saves, opaque scanning with base-policy deny check); all other tools
/// keep the single-request shape. An `Err` carries the opaque
/// `UnverifiableError` message when a shell deny rule could be bypassed.
pub fn shell_tool_permission_requests(
    name: &str,
    args: &Value,
    cwd: &Path,
    base_policy: &crate::permission_policy::Policy,
) -> Result<Vec<ToolPermissionRequest>, String> {
    if name != "bash" && name != "shell" {
        return Ok(vec![tool_permission_request(name, args, cwd)]);
    }
    let Some(command) = shell_command_string(args) else {
        return Ok(vec![ToolPermissionRequest {
            metadata: serde_json::json!({}),
            action: "shell".to_string(),
            resources: Vec::new(),
            save: Vec::new(),
        }]);
    };
    let cwd_text = cwd.to_string_lossy().to_string();
    let target = crate::shell_parse::resolve_shell_cwd(&cwd_text, shell_workdir_string(args).as_deref());
    let project_root = crate::routes_misc::git_toplevel(&cwd_text);
    match crate::shell_parse::permission_requests(&command, "bash", &target, &cwd_text, project_root.as_deref(), false) {
        crate::shell_parse::ShellPermissionOutcome::Opaque { reason } => {
            if crate::permission_policy::has_deny(base_policy, "shell") {
                Err(crate::shell_parse::unverifiable_message(&reason))
            } else {
                Ok(vec![
                    ToolPermissionRequest {
                        metadata: serde_json::json!({}),
                        action: "external_directory".to_string(),
                        resources: vec!["*".to_string()],
                        save: Vec::new(),
                    },
                    ToolPermissionRequest {
                        metadata: serde_json::json!({"reason": reason}),
                        action: "shell".to_string(),
                        resources: vec![command],
                        save: Vec::new(),
                    },
                ])
            }
        }
        crate::shell_parse::ShellPermissionOutcome::Requests(requests) => Ok(requests
            .into_iter()
            .map(|request| ToolPermissionRequest {
                metadata: request
                    .reason
                    .map(|reason| serde_json::json!({"reason": reason}))
                    .unwrap_or_else(|| serde_json::json!({})),
                action: request.action,
                resources: request.resources,
                save: request.save.unwrap_or_default(),
            })
            .collect()),
    }
}

/// Drop tools whose permission action is whole-action denied by
/// `tool.use` policy from the model-visible catalog (upstream
/// `isActionDenied`): each tool is probed with the wildcard resource
/// `"*"`, so the managed-policy lookup is `"{action}:*"` with the action
/// derived exactly as for a real call (`tool_permission_action`: `bash`
/// -> `shell`, `write`/`edit` -> `edit`, `list` -> `read`). Only a
/// `Deny` decision hides the tool; an `experimental.tool.auto` deny
/// decides `Ask` and keeps it (the execution-time ask flow handles
/// that), as does an allow that overrides a wildcard deny (last matching
/// rule wins inside `match_effect`). Resource-specific denies such as
/// `edit:denied.txt` or `shell:echo *` do not match the `"{action}:*"`
/// probe, so the tool stays in the catalog and the execution-time check
/// still blocks the matching calls.
pub fn filter_denied_tool_defs_with<F: Fn(&str, &str) -> Option<String>>(defs: Vec<ToolDef>, match_effect: F) -> Vec<ToolDef> {
    defs.into_iter()
        .filter(|def| {
            let request = ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: tool_permission_action(&def.name).to_string(),
                resources: vec!["*".to_string()],
                save: Vec::new(),
            };
            !matches!(decide_tool_policy_with(&request, &match_effect), ToolPolicyDecision::Deny { .. })
        })
        .collect()
}

/// [`filter_denied_tool_defs_with`] over [`tool_defs`] for `directory`'s
/// configuration documents, via
/// `crate::routes_misc::policy_match_effect`.
pub fn visible_tool_defs(directory: &str) -> Vec<ToolDef> {
    visible_tool_defs_shared(directory).as_ref().clone()
}

/// Upstream v2.7 direct tools exposed to the model for a step. Tools marked
/// `codemode: false` stay direct; every other tool is reachable only through
/// Code Mode (`execute`) and is not sent as a separate tool schema.
pub(crate) fn provider_tool_defs_shared(directory: &str) -> Arc<Vec<ToolDef>> {
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, (u64, Arc<Vec<ToolDef>>)>>> = std::sync::Mutex::new(None);
    let signature = crate::config::tools_config_signature(directory);
    let key = directory.to_string();
    {
        let guard = CACHE.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(map) = guard.as_ref()
            && let Some((cached_sig, defs)) = map.get(&key)
            && *cached_sig == signature
        {
            return Arc::clone(defs);
        }
    }
    let flags = crate::config::resolved_feature_flags(directory);
    let flag = |key: &str| flags.get(key).and_then(Value::as_bool).unwrap_or(false);
    let full_codemode = flag("full_codemode");
    let todo_on = flag("todo");
    // Upstream `Tool.snapshot`: `defaultCodeMode(tool)` is true unless the
    // tool sets `codemode: false`. With Code Mode reachable those tools are
    // hidden from the direct list; read/write/edit/shell/websearch/patch
    // switch to Code Mode schemas only when `full_codemode` is on.
    let mut direct: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    direct.insert(crate::codemode::TOOL_NAME);
    direct.insert("question");
    direct.insert("skill");
    direct.insert("subagent");
    if !full_codemode {
        for name in ["read", "write", "edit", "shell", "websearch", "patch", "glob", "grep"] {
            direct.insert(name);
        }
    } else {
        direct.insert("cancel");
    }
    if todo_on {
        direct.insert("todowrite");
    }
    let visible = visible_tool_defs_shared(directory);
    let official: std::collections::HashMap<&str, ToolDef> =
        official_tool_defs().iter().map(|def| (def.name.as_str(), def.clone())).collect();
    let mut defs: Vec<ToolDef> = visible
        .iter()
        .filter(|def| direct.contains(def.name.as_str()))
        .filter_map(|def| {
            official
                .get(def.name.as_str())
                .map(|official| {
                    let mut official = official.clone();
                    if official.freeform.is_none() {
                        official.freeform = def.freeform.clone();
                    }
                    official
                })
                .or_else(|| Some(def.clone()))
        })
        .collect();
    if let Some(shell_def) = defs.iter_mut().find(|def| def.name == "shell") {
        let shell = selected_tool_shell(Path::new(directory));
        let shell_name = Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("sh")
            .to_ascii_lowercase();
        let marker = "Commands run on Linux using ";
        if let Some(start) = shell_def.description.find(marker) {
            let after = start + marker.len();
            if let Some(rel_end) = shell_def.description[after..].find('.') {
                shell_def.description.replace_range(after..after + rel_end, &shell_name);
            }
        }
    }
    // Upstream `Tool.snapshot`: direct tools are sorted by name, then the
    // Code Mode `execute` tool is appended last.
    let execute = defs
        .iter()
        .position(|def| def.name == crate::codemode::TOOL_NAME)
        .map(|index| defs.remove(index));
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(execute) = execute {
        defs.push(execute);
    }
    // Machine/automation/MCP/codemode-only tools remain available to Code Mode
    // through `tool_defs_shared`, not as direct schemas.
    let defs = Arc::new(defs);
    let mut guard = CACHE.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(key, (signature, Arc::clone(&defs)));
    defs
}

/// Upstream `tool/model-policy.ts`: GPT-5+ edits with `patch` and hides
/// `edit`/`write`; every other model edits with `edit`/`write` and hides
/// `patch`.
pub(crate) fn apply_model_tool_policy(defs: &mut Vec<ToolDef>, model_id: &str, model_model_id: &str, full_codemode: bool) {
    let id = model_id.to_ascii_lowercase();
    let model_id_lower = model_model_id.to_ascii_lowercase();
    let uses_patch = (id.contains("gpt-") || model_id_lower.contains("gpt-"))
        && !id.contains("oss")
        && !model_id_lower.contains("oss")
        && !id.contains("gpt-4")
        && !model_id_lower.contains("gpt-4");
    if uses_patch {
        defs.retain(|def| def.name != "edit" && def.name != "write");
    } else {
        defs.retain(|def| def.name != "patch");
    }
    if full_codemode {
        defs.retain(|def| def.name != "glob" && def.name != "grep");
    }
}

pub(crate) fn visible_tool_defs_shared(directory: &str) -> Arc<Vec<ToolDef>> {
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, (u64, Arc<Vec<ToolDef>>)>>> = std::sync::Mutex::new(None);
    let signature = crate::config::tools_config_signature(directory);
    let key = directory.to_string();
    {
        let guard = CACHE.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(map) = guard.as_ref()
            && let Some((cached_sig, defs)) = map.get(&key)
            && *cached_sig == signature
        {
            return Arc::clone(defs);
        }
    }
    // Machines gate (upstream plugin early return, `machine.ts:51`):
    // with the flag off the machine tools are not registered at all.
    // (`config::feature_flag_data` exposes only the UI flag keys, so
    // the resolved `machines` key comes from the same helper the
    // machine routes gate on.) The Rust server always runs the local
    // environment, so upstream's second conjunct
    // (`environment.id === Environment.localID`) always holds here.
    let flags = crate::config::resolved_feature_flags(directory);
    let flag = |key: &str| flags.get(key).and_then(Value::as_bool).unwrap_or(false);
    let machines_on = crate::routes_misc::machines_enabled(directory);
    let automations_on = crate::routes_misc::automations_enabled(directory);
    let todo_on = flag("todo");
    let full_codemode = flag("full_codemode");
    let codemode_repl = flag("codemode_repl");
    let defs: Vec<ToolDef> = tool_defs_shared()
        .iter()
        .cloned()
        .filter(|def| machines_on || !is_machine_tool(&def.name))
        .filter(|def| automations_on || !is_automation_tool(&def.name))
        .filter(|def| todo_on || def.name != "todowrite")
        .filter(|def| full_codemode || def.name != "cancel")
        .map(|def| {
            if def.name == crate::codemode::TOOL_NAME {
                crate::codemode::execute_tool_def(full_codemode, codemode_repl)
            } else {
                def
            }
        })
        .collect();
    let docs = crate::config::policy_documents_shared(directory);
    let defs = filter_denied_tool_defs_with(defs, |action, resource| {
        crate::routes_misc::policy_match_effect_in_documents(&docs, action, resource)
    });
    let defs = Arc::new(defs);
    let mut guard = CACHE.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(key, (signature, Arc::clone(&defs)));
    defs
}

// --- Machine tools (round46 P3, upstream `tool/plugin/machine.ts`) ---
//
// Naming: upstream registers `list/copy/move/forward/unforward` in the
// `machine` editor namespace; the direct model name is the flattened
// effective name `machine_<tool>` (`tool/runtime.ts:379-382`,
// `tool/AGENTS.md:34`), matching Rust's attached-MCP mapped names.
// The dotted codemode paths (`machine.list`, ...) are accepted as
// aliases in dispatch.
//
// Permission mapping (upstream asserts, in order, inside `transfer`
// and `forward`): `external_directory` on each external target's
// directory contents, `read` on the source (save `always(source)`),
// `edit` on the target via `FileWrite.authorize` (save
// `always(target)`), `edit` on the source for a move, and
// `machine_forward` on `"{from} {to}"` for forward (save = the same
// resource). Rust's prompt loop evaluates ONE managed-policy request
// per call, so `machine_tool_permission_requests` returns that exact
// sequence and the session loop evaluates each in order (deny blocks,
// auto-deny asks per request). Deviations: the external-directory
// save candidate is the directory contents resource itself (upstream
// saves the project root's contents when one is found); a path the
// transfer validation rejects up front yields no requests, preserving
// upstream's validation-before-approval ordering against the Rust
// loop's policy-first shape.

/// Canonical direct name for a machine tool call, accepting the
/// dotted codemode alias (`machine.list` etc.) as well.
#[must_use]
pub fn canonical_machine_tool_name(name: &str) -> Option<&'static str> {
    match name {
        "machine_list" | "machine.list" => Some("machine_list"),
        "machine_copy" | "machine.copy" => Some("machine_copy"),
        "machine_move" | "machine.move" => Some("machine_move"),
        "machine_forward" | "machine.forward" => Some("machine_forward"),
        "machine_unforward" | "machine.unforward" => Some("machine_unforward"),
        _ => None,
    }
}

/// Whether `name` calls a machine tool (direct or dotted alias).
#[must_use]
pub fn is_machine_tool(name: &str) -> bool {
    canonical_machine_tool_name(name).is_some()
}

/// Whether `name` calls one of the automation CRUD tools.
#[must_use]
pub fn is_automation_tool(name: &str) -> bool {
    matches!(
        name,
        "automation_create" | "automation_update" | "automation_list" | "automation_pause" | "automation_resume" | "automation_delete"
    )
}

/// Whether `name` is the MCP events listing helper tool.
#[must_use]
pub fn is_mcp_events_tool(name: &str) -> bool {
    name == "opencode_list_mcp_events"
}

/// Where a machine-tool path lives: this server (local) or a paired
/// machine. Workspace sandbox environments (`wrk_...:`) are not
/// resolved by the Rust tool layer (deviation: upstream relays those
/// through the server; the Rust session is always the local env and
/// has no workspace environment to read through).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MachinePathEnv {
    Local,
    Machine(String),
}

/// A resolved machine-transfer path (`FileAccess.Target` equivalent):
/// the absolute path on its environment plus the upstream `resource`
/// string — `<machine>:<abs>` for machines, the cwd-relative (or
/// absolute, when external) path for local targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedMachinePath {
    pub env: MachinePathEnv,
    pub absolute: String,
    pub resource: String,
    /// Local targets inside the session cwd (upstream "internal"):
    /// no external-directory approval applies.
    pub internal: bool,
}

impl ResolvedMachinePath {
    #[must_use]
    pub fn machine_name(&self) -> Option<&str> {
        match &self.env {
            MachinePathEnv::Local => None,
            MachinePathEnv::Machine(name) => Some(name),
        }
    }
}

/// Upstream `Machine.Name` (`schema/machine.ts:16-19`): `^[a-z][a-z0-9-]{1,62}$`, never `local`.
fn valid_machine_transfer_name(name: &str) -> bool {
    if name == "local" || !(2..=63).contains(&name.len()) {
        return false;
    }
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Upstream machine-like prefix (`environment/path.ts:57`): 2+ chars,
/// no separators, letter first (uppercase/underscore typos included).
fn machine_like_prefix(prefix: &str) -> bool {
    prefix.len() >= 2
        && prefix.len() <= 63
        && prefix.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && prefix.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Whether `rest` is rooted for an environment prefix
/// (`environment/path.ts:70-77` `rooted`, POSIX shapes).
fn env_rooted_rest(rest: &str) -> bool {
    !rest.starts_with("//") && (rest.starts_with('/') || rest.starts_with('~'))
}

/// Lexically normalize an absolute POSIX path (`.`/`..` folded, never
/// escaping the root).
fn normalize_posix_absolute(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Lexically normalize an absolute Windows drive path (forward-slash
/// resource form, `environment/path.ts:93-97`).
fn normalize_windows_drive_absolute(path: &str) -> String {
    let slashed = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in slashed.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                // Never pop the drive component.
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() { "/".to_string() } else { parts.join("/") }
}

fn posix_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(index) => path[..index].to_string(),
    }
}

fn posix_join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

fn no_machine_named(name: &str) -> String {
    format!("No machine named {name:?}.")
}

fn machine_not_absolute(machine: &str) -> String {
    let windows = crate::tunnel_ws::live_machine_hello(machine).is_some_and(|hello| hello.os == "windows");
    if windows {
        format!(
            "Machine paths are absolute or start with ~/: write {machine}:C:\\\u{2026} or {machine}:~/\u{2026} (for a local folder with that name, start with ./)"
        )
    } else {
        format!(
            "Machine paths are absolute or start with ~/: write {machine}:/\u{2026} or {machine}:~/\u{2026} (for a local folder with that name, start with ./)"
        )
    }
}

fn server_home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|home| !home.is_empty())
}

/// Lexically absolutize + normalize a local path (no fs touch).
fn normalize_local_absolute(cwd: &Path, written: &Path) -> PathBuf {
    let joined = if written.is_absolute() {
        written.to_path_buf()
    } else {
        cwd.join(written)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn local_path_resource(cwd_abs: &Path, absolute: &Path) -> (String, bool) {
    if let Ok(rel) = absolute.strip_prefix(cwd_abs) {
        let rel = rel.to_string_lossy().replace('\\', "/");
        let rel = if rel.is_empty() { ".".to_string() } else { rel };
        // Reserved prefixes stay escaped even when internal
        // (`EnvironmentPath.local`): a folder named like an
        // environment path must not read back as one.
        let escaped = match rel.split_once(':') {
            Some((prefix, rest))
                if (valid_machine_transfer_name(prefix) || prefix == "local" || prefix.starts_with("wrk_")) && env_rooted_rest(rest) =>
            {
                format!("./{rel}")
            }
            _ => rel,
        };
        (escaped, true)
    } else {
        (absolute.to_string_lossy().replace('\\', "/"), false)
    }
}

fn resolve_local_machine_path(written: &str, cwd: &Path) -> Result<ResolvedMachinePath, String> {
    let expanded = if written == "~" || written.starts_with("~/") {
        let home = server_home_dir().ok_or_else(|| "Cannot expand `~`: this server has no home directory".to_string())?;
        if written == "~" {
            home
        } else {
            format!("{}/{}", home.trim_end_matches('/'), &written[2..])
        }
    } else {
        written.to_string()
    };
    let cwd_abs = normalize_local_absolute(cwd, Path::new(""));
    let absolute = normalize_local_absolute(cwd, Path::new(&expanded));
    let (resource, internal) = local_path_resource(&cwd_abs, &absolute);
    Ok(ResolvedMachinePath {
        env: MachinePathEnv::Local,
        absolute: absolute.to_string_lossy().replace('\\', "/"),
        resource,
        internal,
    })
}

fn resolve_prefixed_machine_path(machine: &str, rest: &str) -> Result<ResolvedMachinePath, String> {
    let absolute = if rest == "~" || rest.starts_with("~/") || rest.starts_with("~\\") {
        let home = crate::tunnel_ws::live_machine_hello(machine)
            .map(|hello| hello.home)
            .ok_or_else(|| format!("Machine {machine:?} is not connected; its home directory is unknown"))?;
        if rest == "~" {
            normalize_posix_absolute(&home)
        } else {
            let joined = rest[2..].replace('\\', "/");
            normalize_posix_absolute(&format!("{}/{}", home.trim_end_matches(['/', '\\']), joined))
        }
    } else if rest.starts_with('/') {
        normalize_posix_absolute(rest)
    } else if rest.len() >= 3
        && rest.as_bytes()[1] == b':'
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && matches!(rest.as_bytes()[2], b'/' | b'\\')
    {
        normalize_windows_drive_absolute(rest)
    } else if rest.starts_with('\\') {
        rest.to_string()
    } else {
        return Err(machine_not_absolute(machine));
    };
    Ok(ResolvedMachinePath {
        resource: format!("{machine}:{absolute}"),
        absolute,
        env: MachinePathEnv::Machine(machine.to_string()),
        internal: false,
    })
}

/// Resolve one transfer path the way upstream `FileAccess.resolve`
/// does for the server's own Location (`file-access.ts` `place` +
/// `environment/path.ts` `typed`/`parse`): `<machine>:/abs`,
/// `<machine>:~/x` (home from the worker's live hello), `local:/abs`
/// / `local:~/x` (this server), a plain absolute/relative path (this
/// server, `~` = server home), with unknown-machine and
/// not-absolute refusals for machine-like text. Machine records are
/// consulted for known/unknown; rooted text on an unknown machine is
/// refused by name, non-rooted text on an unknown prefix falls back
/// to a plain local path, exactly as upstream `typed`.
pub(crate) fn resolve_machine_transfer_path(text: &str, cwd: &Path) -> Result<ResolvedMachinePath, String> {
    if text.is_empty() {
        return Err("path is required".to_string());
    }
    if text.contains('\0') {
        return Err(format!("Invalid path: {text:?}"));
    }
    let prefixed = text
        .split_once(':')
        .filter(|(prefix, rest)| prefix.len() >= 2 && !rest.starts_with("//"));
    if let Some((prefix, rest)) = prefixed {
        if prefix == "local" {
            if env_rooted_rest(rest) {
                return resolve_local_machine_path(rest, cwd);
            }
            return Err(machine_not_absolute("local"));
        }
        if valid_machine_transfer_name(prefix) {
            let rooted = env_rooted_rest(rest)
                || (rest.len() >= 3
                    && rest.as_bytes()[1] == b':'
                    && rest.as_bytes()[0].is_ascii_alphabetic()
                    && matches!(rest.as_bytes()[2], b'/' | b'\\'))
                || rest.starts_with('\\');
            if rooted {
                if crate::routes_misc::machine_worker_key(prefix).is_none() {
                    return Err(no_machine_named(prefix));
                }
                return resolve_prefixed_machine_path(prefix, rest);
            }
            if crate::routes_misc::machine_worker_key(prefix).is_some() {
                return Err(machine_not_absolute(prefix));
            }
            // Unknown prefix + relative rest: a plain local path.
            return resolve_local_machine_path(text, cwd);
        }
        if machine_like_prefix(prefix) && env_rooted_rest(rest) {
            return Err(no_machine_named(prefix));
        }
    }
    resolve_local_machine_path(text, cwd)
}

/// `FileAccess.always(target)`: the save rule for a file assert —
/// every file on the target's machine, `"*"` locally.
fn machine_always_resource(target: &ResolvedMachinePath) -> String {
    target
        .machine_name()
        .map_or_else(|| "*".to_string(), |machine| format!("{machine}:*"))
}

/// The `external_directory` resource for a target (`kind: "file"`
/// boundary: its directory's contents), or `None` when the target is
/// internal to the session cwd on this server.
fn external_directory_resource(target: &ResolvedMachinePath) -> Option<String> {
    if target.internal {
        return None;
    }
    let contents = format!("{}/*", posix_dirname(&target.absolute));
    Some(match target.machine_name() {
        Some(machine) => format!("{machine}:{contents}"),
        None => contents,
    })
}

/// Both transfer paths resolved, when the upstream validation
/// sequence would reach the permission asserts (at least one machine
/// path, different environments). `None` otherwise — execution then
/// produces the validation failure itself.
fn machine_transfer_pair(args: &Value, cwd: &Path) -> Option<(ResolvedMachinePath, ResolvedMachinePath)> {
    let from = non_empty_str_arg(args, "from")?;
    let to = non_empty_str_arg(args, "to")?;
    let source = resolve_machine_transfer_path(from, cwd).ok()?;
    let target = resolve_machine_transfer_path(to, cwd).ok()?;
    if source.machine_name().is_none() && target.machine_name().is_none() {
        return None;
    }
    if source.env == target.env {
        return None;
    }
    Some((source, target))
}

/// The upstream permission assert sequence for one machine-tool call
/// (see the mapping table at the section head).
#[must_use]
pub fn machine_tool_permission_requests(name: &str, args: &Value, cwd: &Path) -> Vec<ToolPermissionRequest> {
    let Some(canonical) = canonical_machine_tool_name(name) else {
        return Vec::new();
    };
    match canonical {
        "machine_copy" | "machine_move" => {
            let Some((source, target)) = machine_transfer_pair(args, cwd) else {
                return Vec::new();
            };
            let mut requests = Vec::new();
            // `authorizeExternal` batches both targets into one assert
            // (deduped, first-seen order; skipped when neither is
            // external).
            let externals: Vec<String> = [&source, &target].iter().filter_map(|t| external_directory_resource(t)).collect();
            if !externals.is_empty() {
                let externals: Vec<String> = {
                    let mut seen: Vec<String> = Vec::new();
                    for external in externals {
                        if !seen.contains(&external) {
                            seen.push(external);
                        }
                    }
                    seen
                };
                requests.push(ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action: "external_directory".to_string(),
                    resources: externals.clone(),
                    save: externals,
                });
            }
            requests.push(ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "read".to_string(),
                resources: vec![source.resource.clone()],
                save: vec![machine_always_resource(&source)],
            });
            requests.push(ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "edit".to_string(),
                resources: vec![target.resource.clone()],
                save: vec![machine_always_resource(&target)],
            });
            if canonical == "machine_move" {
                requests.push(ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action: "edit".to_string(),
                    resources: vec![source.resource.clone()],
                    save: vec![machine_always_resource(&source)],
                });
            }
            requests
        }
        "machine_forward" => match parse_machine_forward_input(args) {
            Ok(forward) => {
                let resource = format!(
                    "{}:{} {}:{}",
                    forward.from_machine, forward.from_port, forward.to_machine, forward.to_port
                );
                vec![ToolPermissionRequest {
                    metadata: serde_json::json!({}),
                    action: "machine_forward".to_string(),
                    resources: vec![resource.clone()],
                    save: vec![resource],
                }]
            }
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Parsed `machine_forward` input (`ForwardInput` schema).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MachineForwardInput {
    pub from_machine: String,
    pub from_port: u64,
    pub to_machine: String,
    pub to_port: u64,
}

fn parse_machine_port(value: Option<&Value>, field: &str) -> Result<u64, String> {
    let port = value
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok())))
        .filter(|port| (1..=65_535).contains(port))
        .ok_or_else(|| format!("{field}.port: port must be an integer between 1 and 65535"))?;
    Ok(port)
}

/// Validate forward input against the upstream schemas (`Port`:
/// `Machines.Name` + port 1..=65535 — wildcard/reserved names are
/// refused before any permission assert, `tool-machine.test.ts`).
fn parse_machine_forward_input(args: &Value) -> Result<MachineForwardInput, String> {
    let endpoint = |field: &str| -> Result<(String, u64), String> {
        let obj = args
            .get(field)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("{field}: must be an object with machine and port"))?;
        let machine = obj
            .get("machine")
            .and_then(Value::as_str)
            .filter(|name| valid_machine_transfer_name(name))
            .ok_or_else(|| format!("{field}.machine: invalid machine name"))?;
        let port = parse_machine_port(obj.get("port"), field)?;
        Ok((machine.to_string(), port))
    };
    let (from_machine, from_port) = endpoint("from")?;
    let (to_machine, to_port) = endpoint("to")?;
    Ok(MachineForwardInput {
        from_machine,
        from_port,
        to_machine,
        to_port,
    })
}

fn machine_list_text() -> String {
    serde_json::json!({"machines": crate::routes_misc::machine_list_data()}).to_string()
}

/// Execute one machine tool (async: the peer and fs legs are driver
/// RPCs; the session prompt loop awaits this directly, never blocking
/// a worker). `Err` is the `ToolFailure` message upstream would
/// surface: validation failures verbatim, other failures wrapped as
/// `Unable to copy|move {from} to {to}` / `Unable to forward the port`
/// per upstream `mapError`. The `Ok` text is upstream's model
/// content: the `Copied/Moved ...` / `Forwarding ...` sentence, or
/// the stringified output JSON for list/unforward.
pub async fn execute_machine_tool(name: &str, args: &Value, cwd: &Path) -> Result<String, String> {
    match canonical_machine_tool_name(name) {
        Some("machine_list") => Ok(machine_list_text()),
        Some("machine_unforward") => {
            let id = non_empty_str_arg(args, "id").ok_or_else(|| "id: a forward id is required".to_string())?;
            let removed = crate::machine_driver::peer_unforward(id).await.map_err(|error| error.to_string())?;
            Ok(serde_json::json!({"removed": removed}).to_string())
        }
        Some("machine_forward") => {
            let forward = parse_machine_forward_input(args)?;
            let from = format!("{}:{}", forward.from_machine, forward.from_port);
            let to = format!("{}:{}", forward.to_machine, forward.to_port);
            let id = crate::machine_driver::peer_forward(
                &forward.from_machine,
                u16::try_from(forward.from_port).map_err(|_| "Unable to forward the port".to_string())?,
                &forward.to_machine,
                u16::try_from(forward.to_port).map_err(|_| "Unable to forward the port".to_string())?,
            )
            .await
            .map_err(|_| "Unable to forward the port".to_string())?;
            Ok(format!("Forwarding {from} to {to} ({id})."))
        }
        Some("machine_copy") => machine_transfer(args, cwd, false).await,
        Some("machine_move") => machine_transfer(args, cwd, true).await,
        _ => Err(format!("unknown tool {name}")),
    }
}

async fn machine_transfer(args: &Value, cwd: &Path, r#move: bool) -> Result<String, String> {
    let from_raw = non_empty_str_arg(args, "from").ok_or_else(|| "from: a source path is required".to_string())?;
    let to_raw = non_empty_str_arg(args, "to").ok_or_else(|| "to: a destination path is required".to_string())?;
    let wrap = || format!("Unable to {} {from_raw} to {to_raw}", if r#move { "move" } else { "copy" });
    let source = resolve_machine_transfer_path(from_raw, cwd).map_err(|_| wrap())?;
    let target = resolve_machine_transfer_path(to_raw, cwd).map_err(|_| wrap())?;
    // Upstream `transfer()` validation, in order. The availability
    // check ("this server has no local filesystem") is unreachable in
    // Rust: the server always runs the local environment, which is
    // always available.
    if source.machine_name().is_none() && target.machine_name().is_none() {
        return Err("At least one path must be on a machine, such as `gpu:~/file`.".to_string());
    }
    if source.env == target.env {
        return Err(
            "Source and destination must be on different machines (or one on this server); use the shell tool to copy or move files within one machine."
                .to_string(),
        );
    }
    let verb = if r#move { "Moved" } else { "Copied" };
    let result = format!("{verb} {} to {}.", source.resource, target.resource);
    if let (Some(from_machine), Some(to_machine)) = (source.machine_name(), target.machine_name()) {
        // Direct path: two paired workers transfer over their peer
        // link; the home sees only the acks (`Machines.copy`).
        let (from_machine, to_machine) = (from_machine.to_string(), to_machine.to_string());
        crate::machine_driver::peer_copy(&from_machine, &source.absolute, &to_machine, &target.absolute)
            .await
            .map_err(|_| wrap())?;
        if r#move {
            let driver = crate::machine_driver::driver_for(&from_machine);
            driver
                .fs_call(crate::machine_wire::FileCall::Remove {
                    path: source.absolute.clone(),
                })
                .await
                .map_err(|_| wrap())?;
        }
        return Ok(result);
    }
    // Relay path: one side is this server, so bytes stream through it.
    relay_machine_copy(&source, &target, r#move).await.map_err(|error| match error {
        RelayMachineError::Tool(message) => message,
        RelayMachineError::Other(_) => wrap(),
    })?;
    Ok(result)
}

/// Relay chunk size. Upstream sizes chunks by `transferPolicy`
/// (`machines.ts:105-109,539-556`: 64 KiB public-relayed, 256 KiB
/// custom-relayed, 4 MiB direct, each re-evaluated per chunk with
/// home-global bulk permits); the Rust driver exposes no
/// transfer-policy accessor, so the custom-relay value is the
/// constant here (deviation: no relayed/direct re-evaluation, no
/// permits).
const MACHINE_RELAY_CHUNK_BYTES: usize = 256 * 1024;

#[allow(dead_code)] // the Other payload is diagnostic only; upstream wraps it away
enum RelayMachineError {
    /// Upstream `ToolFailure` from the relay guards, surfaced verbatim.
    Tool(String),
    /// Any other failure: wrapped `Unable to copy|move ...` upstream.
    Other(String),
}

fn relay_other(error: impl std::fmt::Display) -> RelayMachineError {
    RelayMachineError::Other(error.to_string())
}

async fn relay_type_following(target: &ResolvedMachinePath) -> Result<Option<crate::machine_wire::FileType>, RelayMachineError> {
    use crate::machine_wire::FileType;
    match &target.env {
        MachinePathEnv::Local => match tokio::fs::metadata(&target.absolute).await {
            Ok(meta) => Ok(Some(if meta.is_dir() {
                FileType::Directory
            } else if meta.is_file() {
                FileType::File
            } else {
                FileType::Other
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(relay_other(error)),
        },
        MachinePathEnv::Machine(name) => {
            let Some(driver) = crate::machine_driver::live_driver(name) else {
                return Err(RelayMachineError::Other(format!("machine {name} is offline")));
            };
            match driver
                .fs_call(crate::machine_wire::FileCall::Stat {
                    path: target.absolute.clone(),
                })
                .await
            {
                Ok(crate::machine_driver::FsOutcome::Stat(info)) => Ok(Some(info.file_type)),
                Ok(_) => Err(RelayMachineError::Other("unexpected stat result".to_string())),
                Err(crate::machine_driver::FileError::NotFound { .. }) => Ok(None),
                Err(error) => Err(RelayMachineError::Other(format!("{error:?}"))),
            }
        }
    }
}

async fn relay_read_chunk(target: &ResolvedMachinePath, offset: u64, length: usize) -> Result<Vec<u8>, RelayMachineError> {
    match &target.env {
        MachinePathEnv::Local => {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            let mut file = tokio::fs::File::open(&target.absolute).await.map_err(relay_other)?;
            file.seek(std::io::SeekFrom::Start(offset)).await.map_err(relay_other)?;
            let mut buf = vec![0u8; length];
            let mut read = 0usize;
            while read < length {
                match file.read(&mut buf[read..]).await.map_err(relay_other)? {
                    0 => break,
                    n => read += n,
                }
            }
            buf.truncate(read);
            Ok(buf)
        }
        MachinePathEnv::Machine(name) => {
            let Some(driver) = crate::machine_driver::live_driver(name) else {
                return Err(RelayMachineError::Other(format!("machine {name} is offline")));
            };
            match driver
                .fs_call(crate::machine_wire::FileCall::Read {
                    path: target.absolute.clone(),
                    range: Some(crate::machine_wire::ReadRange {
                        offset,
                        length: length as u64,
                    }),
                })
                .await
            {
                Ok(crate::machine_driver::FsOutcome::Read { bytes, .. }) => Ok(bytes),
                Ok(_) => Err(RelayMachineError::Other("unexpected read result".to_string())),
                Err(error) => Err(RelayMachineError::Other(format!("{error:?}"))),
            }
        }
    }
}

async fn relay_write_chunk(target: &ResolvedMachinePath, path: &str, bytes: &[u8], first: bool) -> Result<(), RelayMachineError> {
    match &target.env {
        MachinePathEnv::Local => {
            use tokio::io::AsyncWriteExt;
            if first {
                tokio::fs::write(path, bytes).await.map_err(relay_other)
            } else {
                let mut file = tokio::fs::OpenOptions::new().append(true).open(path).await.map_err(relay_other)?;
                file.write_all(bytes).await.map_err(relay_other)
            }
        }
        MachinePathEnv::Machine(name) => {
            let Some(driver) = crate::machine_driver::live_driver(name) else {
                return Err(RelayMachineError::Other(format!("machine {name} is offline")));
            };
            let call = if first {
                crate::machine_wire::FileCall::Write {
                    path: path.to_string(),
                    bytes: bytes.to_vec(),
                }
            } else {
                crate::machine_wire::FileCall::Append {
                    path: path.to_string(),
                    bytes: bytes.to_vec(),
                }
            };
            match driver.fs_call(call).await {
                Ok(crate::machine_driver::FsOutcome::Unit) => Ok(()),
                Ok(_) => Err(RelayMachineError::Other("unexpected write result".to_string())),
                Err(error) => Err(RelayMachineError::Other(format!("{error:?}"))),
            }
        }
    }
}

async fn relay_move(target: &ResolvedMachinePath, from: &str, to: &str) -> Result<(), RelayMachineError> {
    match &target.env {
        MachinePathEnv::Local => tokio::fs::rename(from, to).await.map_err(relay_other),
        MachinePathEnv::Machine(name) => {
            let Some(driver) = crate::machine_driver::live_driver(name) else {
                return Err(RelayMachineError::Other(format!("machine {name} is offline")));
            };
            match driver
                .fs_call(crate::machine_wire::FileCall::Move {
                    from: from.to_string(),
                    to: to.to_string(),
                })
                .await
            {
                Ok(crate::machine_driver::FsOutcome::Unit) => Ok(()),
                Ok(_) => Err(RelayMachineError::Other("unexpected move result".to_string())),
                Err(error) => Err(RelayMachineError::Other(format!("{error:?}"))),
            }
        }
    }
}

async fn relay_remove(target: &ResolvedMachinePath, path: &str) -> Result<(), RelayMachineError> {
    match &target.env {
        MachinePathEnv::Local => tokio::fs::remove_file(path).await.map_err(relay_other),
        MachinePathEnv::Machine(name) => {
            let Some(driver) = crate::machine_driver::live_driver(name) else {
                return Err(RelayMachineError::Other(format!("machine {name} is offline")));
            };
            match driver
                .fs_call(crate::machine_wire::FileCall::Remove { path: path.to_string() })
                .await
            {
                Ok(crate::machine_driver::FsOutcome::Unit) => Ok(()),
                Ok(_) => Err(RelayMachineError::Other("unexpected remove result".to_string())),
                Err(error) => Err(RelayMachineError::Other(format!("{error:?}"))),
            }
        }
    }
}

/// Through-server relay (`relayCopy`, `machine.ts:114-184`): guards,
/// then chunked read -> sibling temp (`.opencode-copy-<uuid>.tmp` in
/// the target directory) -> move into place, temp removed on failure
/// (errors ignored), source removed after a move. Deviations:
/// upstream's `writeStream` fast path (direct write where the target
/// environment supports it) is not used — the Rust driver exposes no
/// write-stream capability, so the temp path always runs; and a
/// dropped future mid-chunk may leave the temp behind (upstream's
/// uninterruptible writes + `onExit` cleanup have no Rust analogue).
async fn relay_machine_copy(source: &ResolvedMachinePath, target: &ResolvedMachinePath, r#move: bool) -> Result<(), RelayMachineError> {
    use crate::machine_wire::FileType;
    match relay_type_following(source).await? {
        Some(FileType::File) => {}
        None => return Err(RelayMachineError::Other("source not found".to_string())),
        Some(kind) => {
            return Err(RelayMachineError::Tool(format!(
                "Source {} is a {}, not a file.",
                source.resource,
                kind.as_str()
            )));
        }
    }
    let directory = posix_dirname(&target.absolute);
    let directory_target = ResolvedMachinePath {
        env: target.env.clone(),
        absolute: directory.clone(),
        resource: target.resource.clone(),
        internal: false,
    };
    if relay_type_following(&directory_target).await? != Some(FileType::Directory) {
        return Err(RelayMachineError::Tool(format!(
            "Destination directory for {} does not exist.",
            target.resource
        )));
    }
    if relay_type_following(target).await? == Some(FileType::Directory) {
        return Err(RelayMachineError::Tool(format!(
            "Destination {} is a directory, not a file.",
            target.resource
        )));
    }
    let temporary = posix_join(&directory, &format!(".opencode-copy-{}.tmp", crate::events::stream_id()));
    let mut created = false;
    let mut moved = false;
    let streamed: Result<(), RelayMachineError> = async {
        let mut offset: u64 = 0;
        loop {
            let bytes = relay_read_chunk(source, offset, MACHINE_RELAY_CHUNK_BYTES).await?;
            if bytes.is_empty() {
                break;
            }
            let short = bytes.len() < MACHINE_RELAY_CHUNK_BYTES;
            relay_write_chunk(target, &temporary, &bytes, !created).await?;
            created = true;
            offset += bytes.len() as u64;
            if short {
                break;
            }
        }
        if !created {
            relay_write_chunk(target, &temporary, &[], true).await?;
            created = true;
        }
        relay_move(target, &temporary, &target.absolute).await?;
        moved = true;
        Ok(())
    }
    .await;
    if let Err(error) = streamed {
        if created && !moved {
            let _ = relay_remove(target, &temporary).await;
        }
        return Err(error);
    }
    if r#move {
        relay_remove(source, &source.absolute).await?;
    }
    Ok(())
}

pub fn execute(name: &str, args: &Value, cwd: &Path) -> String {
    execute_with_metadata(name, args, cwd).0
}

/// Execute a toolkit tool and return its model-facing text plus any
/// structured metadata (truncation info, patch/skill metadata, ...).
pub fn execute_with_metadata(name: &str, args: &Value, cwd: &Path) -> (String, Option<Value>) {
    let (text, metadata, _) = execute_with_content(name, args, cwd);
    (text, metadata)
}

/// Execute a toolkit tool and return model-facing text, structured metadata,
/// and (when the tool produced rich parts, e.g. `read` media) the exact
/// `Tool.Content[]` parts for persistence and event publication.
pub fn execute_with_content(name: &str, args: &Value, cwd: &Path) -> (String, Option<Value>, Option<Vec<Value>>) {
    if name == "bash" || name == "shell" {
        return execute_shell_with_content(args, cwd, false);
    }
    execute_non_shell_with_content(name, args, cwd)
}

/// Nested Code Mode tool execution: shell output is re-read with a 1 MiB floor
/// (or larger configured `tool_output.max_bytes`, capped at 64 MiB), no line
/// cap, and the direct model-facing result stays default-limited elsewhere.
pub fn execute_with_content_codemode(name: &str, args: &Value, cwd: &Path) -> (String, Option<Value>, Option<Vec<Value>>) {
    if name == "bash" || name == "shell" {
        return execute_shell_with_content(args, cwd, true);
    }
    execute_non_shell_with_content(name, args, cwd)
}

/// Metadata inferred from a tool's rendered text when the executor did not
/// build structured metadata itself (read truncation, glob/grep counts).
fn inferred_tool_metadata(name: &str, text: &str) -> Option<Value> {
    match name {
        "read" => {
            let truncated = text.contains("[Output truncated.") || text.contains("only its first 2,000 characters are shown below");
            Some(serde_json::json!({"truncated": truncated}))
        }
        "glob" => {
            if text == "No files found" {
                return Some(serde_json::json!({"count": 0, "truncated": false}));
            }
            let truncated = text.contains("(Results are truncated:");
            let count = text
                .lines()
                .take_while(|line| !line.starts_with("(Results are truncated:") && !line.is_empty())
                .count();
            Some(serde_json::json!({"count": count, "truncated": truncated}))
        }
        "grep" => {
            if text == "No matches found" {
                return Some(serde_json::json!({"matches": 0, "truncated": false}));
            }
            let truncated = text.contains("(Results are truncated:");
            let matches = text.lines().filter(|line| line.starts_with("  Line ")).count();
            Some(serde_json::json!({"matches": matches, "truncated": truncated}))
        }
        _ => None,
    }
}

/// Upstream `FileDiff.Info` for one file mutation (`tool/plugin/file-diff.ts`).
fn file_diff_entry(file: &str, before: &str, after: &str, status: &str) -> Value {
    let header = format!("Index: {file}\n{}\n--- {file}\n+++ {file}\n", "=".repeat(67));
    if before == "" || after == "" {
        let added = before == "";
        let text = if added { after } else { before };
        if text.is_empty() {
            return serde_json::json!({
                "file": file,
                "patch": header,
                "status": status,
                "additions": 0,
                "deletions": 0,
            });
        }
        let sign = if added { '+' } else { '-' };
        let ended = text.ends_with('\n');
        let body = if ended { &text[..text.len() - 1] } else { text };
        let count = 1 + body.matches('\n').count();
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
        return serde_json::json!({
            "file": file,
            "patch": patch,
            "status": status,
            "additions": if added { count } else { 0 },
            "deletions": if added { 0 } else { count },
        });
    }
    fn split_lines(text: &str) -> Vec<&str> {
        let mut lines: Vec<&str> = text.split('\n').collect();
        if text.ends_with('\n') && lines.last() == Some(&"") {
            lines.pop();
        }
        lines
    }
    let old_lines = split_lines(before);
    let new_lines = split_lines(after);
    let shared = old_lines.len().min(new_lines.len());
    let mut prefix = 0usize;
    while prefix < shared && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < shared - prefix && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix] {
        suffix += 1;
    }
    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    // jsdiff's structuredPatch default context is 4 lines.
    const CONTEXT: usize = 4;
    let ctx_before = prefix.min(CONTEXT);
    let ctx_after = suffix.min(CONTEXT);
    let old_count = ctx_before + old_mid.len() + ctx_after;
    let new_count = ctx_before + new_mid.len() + ctx_after;
    let old_start = if old_count == 0 { prefix } else { prefix - ctx_before + 1 };
    let new_start = if new_count == 0 { prefix } else { prefix - ctx_before + 1 };
    let mut body: Vec<String> = Vec::new();
    for line in &old_lines[prefix - ctx_before..prefix] {
        body.push(format!(" {line}"));
    }
    for line in old_mid {
        body.push(format!("-{line}"));
    }
    for line in new_mid {
        body.push(format!("+{line}"));
    }
    for line in &old_lines[old_lines.len() - suffix..old_lines.len() - suffix + ctx_after] {
        body.push(format!(" {line}"));
    }
    let patch = format!(
        "{header}@@ -{old_start},{old_count} +{new_start},{new_count} @@\n{}\n",
        body.join("\n")
    );
    serde_json::json!({
        "file": file,
        "patch": patch,
        "status": status,
        "additions": new_mid.len(),
        "deletions": old_mid.len(),
    })
}

fn execute_non_shell_with_content(name: &str, args: &Value, cwd: &Path) -> (String, Option<Value>, Option<Vec<Value>>) {
    let mut content: Option<Vec<Value>> = None;
    let mut metadata: Option<Value> = None;
    let text = execute_text(name, args, cwd, &mut content, &mut metadata);
    if metadata.is_none() {
        metadata = inferred_tool_metadata(name, &text);
    }
    let (text, metadata) = crate::tool_output::apply_to_metadata(text, &cwd.display().to_string(), metadata);
    if let Some(parts) = content.as_mut() {
        if let Some(first_text) = parts
            .iter_mut()
            .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        {
            first_text["text"] = Value::String(text.clone());
        }
    }
    (text, metadata, content)
}

fn execute_shell_with_content(args: &Value, cwd: &Path, codemode: bool) -> (String, Option<Value>, Option<Vec<Value>>) {
    let Some(cmd) = shell_command_string(args) else {
        return ("Error: command is required".to_string(), None, None);
    };
    let workdir = shell_workdir_string(args);
    let effective_cwd = match validate_workdir(cwd, workdir.as_deref().unwrap_or("")) {
        Ok(p) => p,
        Err(e) => return (e, None, None),
    };
    let timeout_ms = timeout_number_arg(args, "timeout")
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_BASH_TIMEOUT_MS);
    let outcome = run_bash_outcome(&cmd, &effective_cwd, timeout_ms);
    if let Some(error) = outcome.spawn_error {
        return (format!("Error: {error}"), None, None);
    }
    let body = outcome.output.as_str();
    let truncated = if codemode {
        let configured = crate::tool_output::limits_for(&cwd.display().to_string()).max_bytes;
        let max_bytes = configured.max(CODEMODE_MAX_BYTES).min(SHELL_MAX_RESULT_BYTES);
        crate::tool_output::truncate_to_options(body, None, max_bytes, &crate::session::global_data_root())
    } else {
        crate::tool_output::truncate(body, &cwd.display().to_string())
    };
    let mut metadata = truncated.metadata();
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("status".to_string(), serde_json::json!("completed"));
        obj.insert("exit".to_string(), serde_json::json!(outcome.exit.unwrap_or(-1)));
    }
    let text = if outcome.timed_out {
        format!(
            "{}{}(timeout after {timeout_ms}ms, killed)",
            truncated.text,
            if truncated.text.is_empty() || truncated.text.ends_with('\n') {
                ""
            } else {
                "\n"
            }
        )
    } else {
        truncated.text
    };
    (text, Some(metadata), None)
}

fn execute_text(name: &str, args: &Value, cwd: &Path, content: &mut Option<Vec<Value>>, metadata: &mut Option<Value>) -> String {
    match name {
        "read" => {
            let Some(file_path) = file_path_arg(args) else {
                return "Error: filePath is required".to_string();
            };
            // Upstream rejects a zero limit before touching the filesystem
            // (`plugin/read.ts:70`, `tool-read.test.ts` "rejects a zero
            // limit before reading") and caps any page at 2000 lines
            // (`read-filesystem.ts:185`, `MAX_READ_LINES`).
            if usize_arg(args, "limit") == Some(0) {
                return "Limit must be a positive integer".to_string();
            }
            let provided_limit = usize_arg(args, "limit").map(|l| l.min(DEFAULT_READ_LIMIT));
            let limit = provided_limit.unwrap_or(DEFAULT_READ_LIMIT);
            // Offset is a signed Int upstream (`read-filesystem.ts:184-185`):
            // 0 behaves as 1, negative counts back from the end of a file,
            // and past-the-end falls back to the file's tail.
            let offset_given = i64_arg(args, "offset").is_some();
            let requested = i64_arg(args, "offset").unwrap_or(1);
            let path = resolve(cwd, file_path);
            let resource = resource_name(cwd, &path, file_path);
            // Reading a directory lists it (upstream `read-filesystem.ts:
            // 357-373`): directories first, then names; signed-negative
            // offsets are an error there (`read.ts` directory tests).
            if path.is_dir() {
                if requested < 0 {
                    return format!("A negative offset only works for files, and {resource} is a directory");
                }
                let start = if requested == 0 { 1 } else { requested as usize };
                let mut entries: Vec<(String, bool)> = Vec::new();
                // A directory deleted between the `is_dir` check above
                // and here (or otherwise unreadable) is an error, not
                // an empty listing: NotFound -> "File not found: …".
                let rd = match std::fs::read_dir(&path) {
                    Ok(rd) => rd,
                    Err(e) => return read_path_error_message(&e, &resource, file_path),
                };
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    entries.push((name, entry.path().is_dir()));
                }
                entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let total = entries.len();
                let selected: Vec<String> = entries
                    .iter()
                    .skip(start - 1)
                    .take(limit)
                    .map(|(name, is_dir)| if *is_dir { format!("{name}/") } else { name.clone() })
                    .collect();
                // Upstream `toModelContent` (read.ts:399-409): a header
                // naming the entry range, then one entry per line.
                let mut out = if selected.is_empty() {
                    format!("Read directory {file_path}, 0 entries")
                } else {
                    format!("Read directory {file_path}, entries {start}-{}", start + selected.len() - 1)
                };
                for entry in &selected {
                    out.push('\n');
                    out.push_str(entry);
                }
                if start - 1 + selected.len() < total {
                    let next = start + selected.len();
                    out.push_str(&format!("\n[Output truncated. Continue reading with offset: {next}]"));
                }
                return out;
            }
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(e) => return read_path_error_message(&e, &resource, file_path),
            };
            if !metadata.is_file() {
                return format!("Error: {file_path} is not a regular file");
            }
            let read_result = (|| -> std::io::Result<Vec<u8>> {
                let file = std::fs::File::open(&path)?;
                let mut bytes = Vec::new();
                file.take((READ_MAX_INPUT_BYTES + 1) as u64).read_to_end(&mut bytes)?;
                Ok(bytes)
            })();
            match read_result {
                Ok(bytes) => {
                    if bytes.len() > READ_MAX_INPUT_BYTES {
                        return format!("Error: {file_path} exceeds the {} byte read limit", READ_MAX_INPUT_BYTES);
                    }
                    if let Some(mime) = detect_read_media_mime(&bytes) {
                        if bytes.len() > 20 * 1024 * 1024 {
                            return format!("Media exceeds {} byte ingestion limit: {resource}", 20 * 1024 * 1024);
                        }
                        let text = format!("{} read successfully: {} [{}]", read_media_kind(mime), file_path, mime);
                        *content = Some(vec![
                            serde_json::json!({"type": "text", "text": text.clone()}),
                            serde_json::json!({
                                "type": "file",
                                "uri": crate::simd::data_uri(mime, &bytes),
                                "mime": mime,
                                "name": file_path,
                            }),
                        ]);
                        return text;
                    }
                    // Byte offset just past each physical line's newline
                    // (the upstream `consumed` watermark for the NUL scan).
                    let mut line_ends: Vec<usize> = memchr::memchr_iter(b'\n', &bytes).map(|i| i + 1).collect();
                    if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
                        line_ends.push(bytes.len());
                    }
                    // Malformed UTF-8 decodes lossily upstream
                    // (`tool-read-filesystem.test.ts`: "hi\uFFFD");
                    // binary is decided by NUL bytes, not UTF-8 validity
                    // or extension.
                    let decoded: std::borrow::Cow<'_, str> = match simdutf8::basic::from_utf8(&bytes) {
                        Ok(s) => std::borrow::Cow::Borrowed(s),
                        Err(_) => String::from_utf8_lossy(&bytes),
                    };
                    let text = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
                    let lines: Vec<&str> = text.lines().collect();
                    let total = lines.len();

                    let mut start_idx = 0usize;
                    let mut end_idx = 0usize;
                    let mut consumed = 0usize;
                    let mut past_end = false;
                    if total > 0 {
                        if requested > 0 && (requested as usize) <= total {
                            start_idx = requested as usize - 1;
                            end_idx = (start_idx + limit).min(total);
                        } else if requested > 0 {
                            // Past the end: the last lines, at most
                            // min(limit, 100) of them (`read-filesystem.ts:
                            // 326`, TAIL_LINES), scanning the whole file.
                            past_end = true;
                            let tail_count = provided_limit.unwrap_or(TAIL_LINES).min(TAIL_LINES);
                            start_idx = total.saturating_sub(tail_count);
                            end_idx = total;
                            consumed = bytes.len();
                        } else if requested < 0 {
                            let start = (total as i64).saturating_add(1).saturating_add(requested).max(1) as usize;
                            start_idx = start - 1;
                            end_idx = (start_idx + limit).min(total);
                        } else {
                            // requested == 0 behaves as 1.
                            start_idx = 0;
                            end_idx = limit.min(total);
                        }
                    } else if requested > 0 && offset_given {
                        // An empty file reports an explicitly past-end offset.
                        past_end = true;
                    }

                    let mut selected: Vec<&str> = lines[start_idx..end_idx].to_vec();
                    // Upstream caps a page at `MAX_READ_BYTES` of content:
                    // forward pages drop trailing lines, past-end tails
                    // drop earliest lines so the last lines stay visible.
                    let joined_len = |sel: &[&str]| sel.iter().map(|l| l.len()).sum::<usize>() + sel.len().saturating_sub(1);
                    if past_end {
                        while selected.len() > 1 && joined_len(&selected) > MAX_READ_BYTES {
                            selected.remove(0);
                            start_idx += 1;
                        }
                    } else {
                        while selected.len() > 1 && joined_len(&selected) > MAX_READ_BYTES {
                            selected.pop();
                        }
                    }
                    let end_idx = start_idx + selected.len();
                    // Recompute the NUL watermark from the final page:
                    // lines dropped by the byte cap are not scanned.
                    if !past_end && end_idx > 0 {
                        consumed = line_ends[end_idx - 1];
                    }

                    // NUL within the scanned region rejects the page
                    // (`read-filesystem.ts:345`).
                    if memchr::memchr(0, &bytes[..consumed.min(bytes.len())]).is_some() {
                        return format!("Cannot read binary file: {resource}");
                    }

                    let past_suffix = if past_end {
                        format!(
                            " (offset {requested} is past the end; the file has {total} {})",
                            if total == 1 { "line" } else { "lines" }
                        )
                    } else {
                        String::new()
                    };
                    // Upstream `toModelContent` (read.ts:411-437): a header
                    // with the line range, then `N: content` per line.
                    // A single line larger than a page is shown as a
                    // 2,000-character excerpt instead of being truncated
                    // mid-content.
                    if selected.len() == 1 && selected[0].len() > MAX_READ_BYTES {
                        let number = start_idx + 1;
                        let excerpt: String = selected[0].chars().take(EXCERPT_CHARS).collect();
                        let mut out = format!(
                            "Read file {file_path}, line {number}{past_suffix}\n\
                             {number}: [line {number} is {}; only its first 2,000 characters are shown below]\n\
                             {excerpt}",
                            human_bytes(selected[0].len())
                        );
                        if number < total {
                            out.push_str(&format!("\n[Output truncated. Continue reading with offset: {}]", number + 1));
                        }
                        return out;
                    }
                    if selected.is_empty() {
                        return format!("Read file {file_path}, 0 lines{past_suffix}");
                    }
                    let start_line = start_idx + 1;
                    let end_line = start_idx + selected.len();
                    let mut out = format!("Read file {file_path}, lines {start_line}-{end_line}{past_suffix}");
                    for (index, line) in selected.iter().enumerate() {
                        out.push('\n');
                        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{}: {line}", start_line + index));
                    }
                    if end_idx < total {
                        out.push_str(&format!("\n[Output truncated. Continue reading with offset: {}]", end_idx + 1));
                    }
                    out
                }
                Err(e) => read_path_error_message(&e, &resource, file_path),
            }
        }
        "write" => {
            let Some(file_path) = file_path_arg(args) else {
                return "Error: filePath is required".to_string();
            };
            let Some(content) = str_arg(args, "content") else {
                return "Error: content is required".to_string();
            };
            let path = resolve(cwd, file_path);
            let resource = resource_name(cwd, &path, file_path);
            // Missing parent directories are created automatically
            // (`plugin/write.ts:48,54`; `tool-write.test.ts` creates
            // `src/new.txt` in a fresh temp dir).
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if std::fs::create_dir_all(parent).is_err() {
                    return format!("Unable to write {file_path}");
                }
            }
            let existed = path.exists();
            let before_text = if existed {
                std::fs::read_to_string(&path).unwrap_or_default()
            } else {
                String::new()
            };
            // Keep exactly one UTF-8 BOM when overwriting a BOM file or
            // when the content itself carries one
            // (`file-mutation.ts:160-175` `writeTextPreservingBom`;
            // `tool-write.test.ts` "preserves exactly one BOM").
            let existing_bom = {
                let mut head = [0u8; 3];
                std::fs::File::open(&path)
                    .and_then(|mut f| f.read_exact(&mut head))
                    .is_ok_and(|()| head == [0xEF, 0xBB, 0xBF])
            };
            let content_bom = content.starts_with('\u{FEFF}');
            let text = content.strip_prefix('\u{FEFF}').unwrap_or(content);
            let final_content = if existing_bom || content_bom {
                format!("\u{FEFF}{text}")
            } else {
                text.to_string()
            };
            // Best-effort snapshot of the existing file before overwrite.
            if existed {
                let _ = snapshot_before_write_in(cwd, &path);
            }
            match std::fs::write(&path, &final_content) {
                Ok(_) => {
                    let status = if existed { "modified" } else { "added" };
                    *metadata = Some(serde_json::json!({
                        "files": [file_diff_entry(&resource, &before_text, &final_content, status)]
                    }));
                    if existed {
                        format!("Wrote file successfully: {resource}")
                    } else {
                        format!("Created file successfully: {resource}")
                    }
                }
                Err(_) => format!("Unable to write {file_path}"),
            }
        }
        "edit" => {
            let Some(file_path) = file_path_arg(args) else {
                return "Error: filePath is required".to_string();
            };
            let Some(old) = str_arg(args, "oldString") else {
                return "Error: oldString is required".to_string();
            };
            let Some(new) = str_arg(args, "newString") else {
                return "Error: newString is required".to_string();
            };
            // Upstream checks identity before emptiness
            // (`plugin/edit.ts:304-313`).
            if old == new {
                return "No changes to apply: oldString and newString are identical.".to_string();
            }
            if old.is_empty() {
                return "oldString must not be empty. Use write to create or overwrite a file.".to_string();
            }
            let replace_all = bool_arg(args, "replaceAll") || bool_arg(args, "replace_all");
            let path = resolve(cwd, file_path);
            let resource = resource_name(cwd, &path, file_path);
            if path.is_dir() {
                return format!("Path is a directory, not a file: {file_path}");
            }
            match std::fs::read(&path) {
                Ok(bytes) => {
                    // Refuse to rewrite non-UTF-8 files rather than
                    // lossily mangling every invalid byte
                    // (`file-mutation.ts:56-73`; `tool-edit.test.ts`
                    // "refuses to rewrite a file that is not valid UTF-8").
                    let source_full = match simdutf8::basic::from_utf8(&bytes) {
                        Ok(s) => s,
                        Err(_) => {
                            return format!(
                                "Unable to edit {file_path}: file is not valid UTF-8. \
                                 It was left unchanged because rewriting it as text would replace \
                                 every byte that is not UTF-8 with U+FFFD; change it with a tool \
                                 that preserves its bytes, or convert it to UTF-8 first"
                            );
                        }
                    };
                    // A leading BOM is carried outside the editable text
                    // and restored on write (`file-mutation.ts:69-72`).
                    let bom = source_full.starts_with('\u{FEFF}');
                    let source = source_full.strip_prefix('\u{FEFF}').unwrap_or(source_full);

                    // Strings differing only in `\r` ask to change line
                    // endings themselves and apply to the exact bytes;
                    // every other edit matches the LF view and keeps the
                    // file's endings (`plugin/edit.ts:331-336`).
                    let endings_only = old.replace('\r', "") == new.replace('\r', "");
                    let (matches, replacements) = if endings_only {
                        let found = find_occurrences(source, old);
                        let reps = vec![new.to_string(); found.len()];
                        (found, reps)
                    } else {
                        match_view(source, old, new)
                    };
                    let replacements_count = matches.len();
                    if replacements_count == 0 {
                        let hint = miss_hint(source, old, new);
                        return format!(
                            "Could not find oldString in {file_path}. It must match exactly, \
                             including whitespace and indentation.{}",
                            hint.map(|h| format!("\n\n{h}")).unwrap_or_default()
                        );
                    }
                    if replacements_count > 1 && !replace_all {
                        return format!(
                            "Found {replacements_count} matches for oldString, but expected exactly one. \
                             Add more surrounding context to make oldString unique, or set replaceAll \
                             to true to replace every occurrence."
                        );
                    }
                    let selected: Vec<usize> = if replace_all { (0..matches.len()).collect() } else { vec![0] };
                    let mut replaced = String::new();
                    let mut prev = 0usize;
                    for &index in &selected {
                        let (start, end) = matches[index];
                        replaced.push_str(&source[prev..start]);
                        replaced.push_str(&replacements[index]);
                        prev = end;
                    }
                    replaced.push_str(&source[prev..]);
                    if replaced == source {
                        return if endings_only {
                            format!("No changes to apply: {file_path} already has those line endings.")
                        } else {
                            format!(
                                "No changes to apply: the edit leaves {file_path} unchanged. \
                                 Line endings follow the file; to change them, write \\r explicitly \
                                 in oldString or newString."
                            )
                        };
                    }
                    let final_content = if bom { format!("\u{FEFF}{replaced}") } else { replaced };
                    // Best-effort snapshot before modifying the existing file.
                    let _ = snapshot_before_write_in(cwd, &path);
                    match std::fs::write(&path, &final_content) {
                        Ok(_) => {
                            *metadata = Some(serde_json::json!({
                                "files": [file_diff_entry(&resource, source_full, &final_content, "modified")]
                            }));
                            format!(
                                "Edited {resource} ({replacements_count} replacement{})",
                                if replacements_count == 1 { "" } else { "s" }
                            )
                        }
                        Err(_) => format!("Unable to edit {file_path}"),
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    format!("File not found: {file_path}")
                }
                Err(_) => format!("Unable to edit {file_path}"),
            }
        }
        // Upstream names this tool "shell"; accept it as an alias for "bash".
        "bash" | "shell" => {
            let Some(cmd) = shell_command_string(args) else {
                return "Error: command is required".to_string();
            };
            // Upstream canonical arg is `workdir`; models pass `cwd` instead
            // (upstream tool-input-repair renames it only when `workdir` is
            // absent), so honor `cwd` as an alias and let `workdir` win.
            // With neither key, validate_workdir(cwd, "") checks `cwd` itself.
            let workdir = shell_workdir_string(args);
            let effective_cwd = match validate_workdir(cwd, workdir.as_deref().unwrap_or("")) {
                Ok(p) => p,
                Err(e) => return e,
            };
            // Timeout is milliseconds upstream; tolerate a fractional JSON
            // number by truncating toward zero. A direct foreground `0`
            // falls back to the default (`plugin/shell.ts:498`).
            let timeout_ms = timeout_number_arg(args, "timeout")
                .filter(|ms| *ms > 0)
                .unwrap_or(DEFAULT_BASH_TIMEOUT_MS);
            run_bash(&cmd, &effective_cwd, timeout_ms)
        }
        "list" => {
            let path = resolve(cwd, non_empty_str_arg(args, "path").unwrap_or("."));
            match std::fs::read_dir(&path) {
                Ok(rd) => {
                    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
                    entries.sort_by(|a, b| a.path().cmp(&b.path()));
                    entries
                        .iter()
                        .map(|e| {
                            let p = e.path();
                            let kind = if p.is_dir() { "dir" } else { "file" };
                            format!("{} {}", kind, p.display())
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "glob" => {
            let Some(pat) = non_empty_str_arg(args, "pattern") else {
                return "Error: pattern is required".to_string();
            };
            let given_root = non_empty_str_arg(args, "path").unwrap_or(".");
            let root = resolve(cwd, given_root);
            if !root.exists() {
                return format!("Search path does not exist: {given_root}");
            }
            if !root.is_dir() {
                return format!("Search path is not a directory: {given_root}");
            }
            let hidden = bool_arg(args, "hidden");
            let limit = usize_arg(args, "limit").unwrap_or(MAX_GLOB_RESULTS);
            if limit == 0 {
                return "No files found".to_string();
            }
            let mut out = Vec::new();
            let mut truncated = false;
            let _ = walk(&root, !hidden, &mut |p| {
                if glob_matches(pat, p, &root) {
                    if out.len() < limit {
                        out.push(p.display().to_string());
                    } else {
                        truncated = true;
                        return false;
                    }
                }
                true
            });
            out.sort();
            out.dedup();
            if out.is_empty() {
                return "No files found".to_string();
            }
            let mut text = out.join("\n");
            if truncated {
                text.push_str(&format!(
                    "\n\n(Results are truncated: showing first {} results. Consider using a more specific path or pattern.)",
                    out.len()
                ));
            }
            text
        }
        "grep" => {
            let Some(pat) = non_empty_str_arg(args, "pattern") else {
                return "Error: pattern is required".to_string();
            };
            let root = resolve(cwd, non_empty_str_arg(args, "path").unwrap_or("."));
            if !root.exists() {
                return format!("Search path does not exist: {}", non_empty_str_arg(args, "path").unwrap_or("."));
            }
            let include = non_empty_str_arg(args, "include");
            let literal = bool_arg(args, "literal");
            let case_sensitive = args.get("caseSensitive").and_then(|v| v.as_bool()).unwrap_or(true);
            let limit = usize_arg(args, "limit").unwrap_or(100);
            if limit == 0 {
                return "No matches found".to_string();
            }
            // Delegate to rg when available (fast, low mem, regex, skips
            // binary files by default); std walk fallback is literal-match.
            let mut rg = Command::new("rg");
            rg.args([
                "--line-number",
                "--with-filename",
                "--max-count",
                &limit.to_string(),
                "--glob",
                "!**/target/**",
                "--glob",
                "!**/.git/**",
                "--glob",
                "!**/node_modules/**",
            ]);
            if let Some(include) = include {
                rg.arg("--glob").arg(include);
            }
            if literal {
                rg.arg("--fixed-strings");
            }
            if !case_sensitive {
                rg.arg("--ignore-case");
            }
            rg.arg("--").arg(pat).arg(&root);
            let rg = rg.output();
            match rg {
                Ok(o) => {
                    let raw = lossy(&o.stdout);
                    if raw.trim().is_empty() {
                        let err = lossy(&o.stderr);
                        if !err.trim().is_empty() && !o.status.success() {
                            return format!("Error: {}", err.trim());
                        }
                        *metadata = Some(serde_json::json!({"matches": 0, "truncated": false}));
                        return "No matches found".to_string();
                    }
                    let (text, shown, truncated) = format_grep_output(&raw, limit.min(MAX_GREP_LINES));
                    *metadata = Some(serde_json::json!({"matches": shown, "truncated": truncated}));
                    text
                }
                Err(_) => {
                    let raw = grep_fallback(&root, pat, include, case_sensitive, limit.min(MAX_GREP_LINES));
                    let (text, shown, truncated) = format_grep_output(&raw, limit.min(MAX_GREP_LINES));
                    *metadata = Some(serde_json::json!({"matches": shown, "truncated": truncated}));
                    text
                }
            }
        }
        "webfetch" => {
            let Some(url_raw) = non_empty_str_arg(args, "url") else {
                return "Error: url is required".to_string();
            };
            let url = url_raw.trim();
            if url.is_empty() {
                return "Error: url is required".to_string();
            }
            let lower_url = url.to_ascii_lowercase();
            if !lower_url.starts_with("http://") && !lower_url.starts_with("https://") {
                return "Error: url must start with http:// or https://".to_string();
            }
            let format_owned = str_arg(args, "format")
                .filter(|f| !f.is_empty())
                .unwrap_or("markdown")
                .to_ascii_lowercase();
            if !matches!(format_owned.as_str(), "markdown" | "text" | "html") {
                return format!("Error: invalid format '{format_owned}' (expected markdown, text, or html)");
            }
            let timeout_secs = timeout_number_arg(args, "timeout").unwrap_or(DEFAULT_WEBFETCH_TIMEOUT_SECS);
            if timeout_secs == 0 || timeout_secs > MAX_WEBFETCH_TIMEOUT_SECS {
                return format!("Error: timeout must be between 1 and {MAX_WEBFETCH_TIMEOUT_SECS} seconds");
            }
            run_webfetch(url, &format_owned, timeout_secs)
        }
        "websearch" => {
            let Some(query_raw) = non_empty_str_arg(args, "query") else {
                return "Error: query is required".to_string();
            };
            let query = query_raw.trim();
            if query.is_empty() {
                return "Error: query is required".to_string();
            }
            let count = usize_arg(args, "count").unwrap_or(5);
            run_websearch(query, count)
        }
        "patch" => {
            let patch_text = str_arg(args, "patchText").unwrap_or("");
            match crate::patch_tool::apply(cwd, patch_text) {
                Ok(outcome) => outcome.text,
                Err(error) => error,
            }
        }
        // `machine_list` has no driver RPC behind it (a store read),
        // so the sync dispatcher can serve it directly for non-session
        // callers; the session prompt loop routes every machine tool
        // through the async executor when the flag is on. The other
        // machine tools need driver RPCs and fall through to the
        // unknown-tool error here.
        "machine_list" | "machine.list" if crate::routes_misc::machines_enabled(&cwd.to_string_lossy()) => machine_list_text(),
        other => format!("Error: unknown tool {other}"),
    }
}

/// Maximum lines returned by [`file_diff_lines`].
#[allow(dead_code)]
const MAX_FILE_DIFF_LINES: usize = 200;

// --- File snapshots (content-addressed store under `.opencode/snapshots`) ---
//
// `execute`'s write/edit branches call `snapshot_before_write_in(cwd,
// path)` best-effort before overwriting an existing file (the store is
// exactly `snapshot_store_dir(cwd)`); the helpers are also exposed for
// the session/main layer, which can undo via `restore_snapshot_in`.
// The bare `snapshot_before_write` / `restore_snapshot` forms
// (no `cwd`) infer the store root from the target path's ancestors:
// nearest ancestor containing `.opencode` or `.git`, else the process
// working directory when the path is under it, else the file's own
// directory. Snapshot names are the FNV-1a hash (below) of the file's
// bytes, so identical content deduplicates to one store entry. FNV is
// NOT cryptographic: it is a dedup key, and a collision would restore
// the wrong bytes, so treat the store as a scratch undo log, not an
// integrity guarantee.

static SNAPSHOT_TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn snapshot_tmp_name(tag: &str) -> String {
    let n = SNAPSHOT_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(".{tag}-tmp-{}-{n}", std::process::id())
}

/// FNV-1a 64-bit over `bytes`, as 16 lowercase hex digits.
fn fnv1a64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// A snapshot name is exactly 16 hex digits: rejects path separators,
/// `..`, and any other traversal attempt in restore hashes.
#[allow(dead_code)]
fn is_snapshot_hash(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[allow(dead_code)]
fn is_snapshot_file_name(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Directory holding content-addressed tool write/edit snapshots for work
/// rooted at `cwd`. Kept outside the worktree under the global data root so
/// tool writes never pollute the user's repository or diff.
pub fn snapshot_store_dir(cwd: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let key = crate::storage::sha256_hex(canonical.to_string_lossy().as_bytes());
    crate::session::global_data_root().join("tool-snapshots").join(&key[..24])
}

/// Lexically absolutize `path` (against the process working directory)
/// and fold `.`/`..` components without touching the filesystem.
#[allow(dead_code)]
fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Infer the snapshot root for `path` (see module note above).
#[allow(dead_code)]
fn snapshot_root_for(path: &Path) -> PathBuf {
    let abs = absolute_path(path);
    if let Some(parent) = abs.parent() {
        for ancestor in parent.ancestors() {
            if ancestor.join(".opencode").exists() || ancestor.join(".git").exists() {
                return ancestor.to_path_buf();
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if abs.starts_with(&cwd) {
            return cwd;
        }
    }
    abs.parent().map(Path::to_path_buf).unwrap_or(abs)
}

/// Copy `path`'s current bytes into `store` under their hash and return
/// the hash. Best-effort: `None` when the file is missing, not a regular
/// file, unreadable, or the store cannot be written (callers proceed
/// with the write regardless). Identical content already in the store
/// is reused as-is. The copy is written via a temp file + rename in the
/// store, with the source's permissions, so a concurrent snapshot of
/// the same content converges on one entry.
fn snapshot_before_write_to(store: &Path, path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let permissions = std::fs::metadata(path).ok().map(|m| m.permissions());
    let bytes = std::fs::read(path).ok()?;
    let hash = fnv1a64_hex(&bytes);
    std::fs::create_dir_all(store).ok()?;
    let dest = store.join(&hash);
    if dest.is_file() {
        return Some(hash);
    }
    if dest.exists() {
        return None;
    }
    let tmp = store.join(snapshot_tmp_name("snapshot"));
    if std::fs::write(&tmp, &bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    if let Some(permissions) = permissions {
        let _ = std::fs::set_permissions(&tmp, permissions);
    }
    match std::fs::rename(&tmp, &dest) {
        Ok(()) => Some(hash),
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            // A racing snapshot of the same content may have landed.
            if dest.is_file() { Some(hash) } else { None }
        }
    }
}

/// Snapshot `path`'s current content into `snapshot_store_dir(cwd)`
/// before a write/edit overwrites it; returns the content hash for
/// [`restore_snapshot_in`]. `None` when there is nothing to snapshot
/// (missing/non-regular file) or the store is unwritable. Reads the
/// whole file, so this suits the text files the tools mutate.
pub fn snapshot_before_write_in(cwd: &Path, path: &Path) -> Option<String> {
    snapshot_before_write_to(&snapshot_store_dir(cwd), path)
}

/// Like [`snapshot_before_write_in`] but infers the store root from
/// `path`'s ancestors (see the note at the top of this section);
/// prefer the `_in` form when the working directory is known.
#[allow(dead_code)]
pub fn snapshot_before_write(path: &Path) -> Option<String> {
    snapshot_before_write_to(&snapshot_store_dir(&snapshot_root_for(path)), path)
}

/// Copy the snapshot bytes for `src` onto `dest`, creating parent
/// directories. Written via a temp file in `dest`'s directory + rename,
/// so a failed restore leaves `dest` untouched (renaming onto an
/// existing directory fails cleanly).
#[allow(dead_code)]
fn restore_from_store(src: &Path, hash: &str, dest: &Path) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!("Snapshot not found: {hash}"));
    }
    let failure = |e: &std::io::Error| format!("Unable to restore snapshot {hash} to {}: {e}", dest.display());
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|e| failure(&e))?;
    }
    let tmp = parent.unwrap_or(Path::new(".")).join(snapshot_tmp_name("restore"));
    if let Err(e) = std::fs::copy(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(failure(&e));
    }
    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(failure(&e))
        }
    }
}

/// Restore snapshot `hash` from `snapshot_store_dir(cwd)` onto `dest`
/// (creating parent directories). `Err` for a malformed hash, a
/// missing snapshot, or a failed write; `dest` is untouched on failure.
#[allow(dead_code)]
pub fn restore_snapshot_in(cwd: &Path, hash: &str, dest: &Path) -> Result<(), String> {
    if !is_snapshot_hash(hash) {
        return Err(format!("Invalid snapshot hash: {hash}"));
    }
    restore_from_store(&snapshot_store_dir(cwd).join(hash), hash, dest)
}

/// Like [`restore_snapshot_in`] but infers the store root from `dest`'s
/// ancestors (see the note at the top of this section); prefer the
/// `_in` form when the working directory is known.
#[allow(dead_code)]
pub fn restore_snapshot(hash: &str, dest: &Path) -> Result<(), String> {
    if !is_snapshot_hash(hash) {
        return Err(format!("Invalid snapshot hash: {hash}"));
    }
    let store = snapshot_store_dir(&snapshot_root_for(dest));
    restore_from_store(&store.join(hash), hash, dest)
}

/// All snapshots in `snapshot_store_dir(cwd)` as `(hash, path)` pairs,
/// sorted by hash. Empty when the store does not exist yet. Only files
/// named by a 16-hex-digit hash count; temp files and anything else in
/// the directory are ignored.
#[allow(dead_code)]
pub fn list_snapshots(cwd: &Path) -> Vec<(String, PathBuf)> {
    let store = snapshot_store_dir(cwd);
    let Ok(rd) = std::fs::read_dir(&store) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_snapshot_file_name(&name) {
            out.push((name, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Result of loading a skill for the model-facing `skill` tool
/// (upstream `SkillTool`: `Skill.prepare` + `Skill.toModelOutput`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillToolOutput {
    pub id: String,
    pub name: String,
    pub directory: String,
    pub output: String,
}

const SKILL_SCAN_IGNORED_DIRS: &[&str] = &["node_modules", ".git", "target", ".venv", "venv", "__pycache__"];

/// Sample up to 10 absolute file paths under a local skill directory,
/// excluding the manifest (`SKILL.md`) itself, sorted and dot-files included
/// (upstream `Skill.prepare` `fs.scan("**/*", {dot: true, include: "file"})`).
fn skill_resource_files(directory: &Path) -> Vec<String> {
    fn scan(dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for path in children {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if path.is_dir() {
                if !SKILL_SCAN_IGNORED_DIRS.contains(&name) {
                    scan(&path, out);
                }
            } else if name != "SKILL.md" && path.is_file() {
                out.push(path.display().to_string());
            }
        }
    }
    let mut files = Vec::new();
    scan(directory, &mut files);
    files.sort();
    files.dedup();
    files.truncate(10);
    files
}

/// Load a local filesystem skill or MCP prompt skill for the `skill` tool.
/// Blocking: resolves via [`crate::mcp_runtime::resolve_skill_blocking`] and
/// scans local skill files for the sampled `<skill_files>` block.
pub fn load_skill_tool_output_blocking(directory: &str, id: &str) -> Result<Option<SkillToolOutput>, String> {
    let Some(skill) = crate::mcp_runtime::resolve_skill_blocking(directory, id, None)? else {
        return Ok(None);
    };
    let is_mcp = skill.server.is_some();
    let body = if let Some(server) = &skill.server {
        format!(
            "This skill comes from MCP server \"{server}\", not from this machine.\n\n{}",
            skill.text
        )
    } else {
        skill.text.clone()
    };
    let (skill_directory, files) = if is_mcp {
        (format!("skill://{}", skill.id), Vec::new())
    } else {
        let skill_path = Path::new(&skill.path);
        let dir = skill_path.parent().unwrap_or_else(|| Path::new(""));
        let files = if skill_path.file_name().and_then(|name| name.to_str()) == Some("SKILL.md") {
            skill_resource_files(dir)
        } else {
            Vec::new()
        };
        (dir.display().to_string(), files)
    };
    let mut lines = vec![
        format!("<skill_content name=\"{}\">", skill.name),
        format!("# Skill: {}", skill.name),
        String::new(),
        body.trim().to_string(),
        String::new(),
        format!("Base directory for this skill: {skill_directory}"),
        "Relative paths in this skill (e.g., scripts/, reference/) are relative to this base directory.".to_string(),
        "Note: file list is sampled.".to_string(),
        String::new(),
        "<skill_files>".to_string(),
    ];
    lines.extend(files.into_iter().map(|file| format!("<file>{file}</file>")));
    lines.push("</skill_files>".to_string());
    lines.push("</skill_content>".to_string());
    Ok(Some(SkillToolOutput {
        id: skill.id,
        name: skill.name,
        directory: skill_directory,
        output: lines.join("\n"),
    }))
}

/// Simple line diff for `session.rs` `diff_turns` reuse: the removed
/// block (each line prefixed `-`) followed by the added block (`+`),
/// capped at [`MAX_FILE_DIFF_LINES`] lines (plain truncation, no
/// marker). LCS-free: unchanged common prefix/suffix lines are trimmed
/// and only the changed middle is emitted, so a one-line change reads
/// as one `-`/`+` pair with no context. Identical inputs (including
/// inputs differing only in a trailing newline) yield no lines.
#[allow(dead_code)]
pub fn file_diff_lines(before: &str, after: &str) -> Vec<String> {
    let before_lines: Vec<&str> = before.lines().collect();
    let after_lines: Vec<&str> = after.lines().collect();
    let shared = before_lines.len().min(after_lines.len());
    let mut prefix = 0usize;
    while prefix < shared && before_lines[prefix] == after_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < shared - prefix && before_lines[before_lines.len() - 1 - suffix] == after_lines[after_lines.len() - 1 - suffix] {
        suffix += 1;
    }
    let mut out: Vec<String> = Vec::new();
    for line in &before_lines[prefix..before_lines.len() - suffix] {
        out.push(format!("-{line}"));
    }
    for line in &after_lines[prefix..after_lines.len() - suffix] {
        out.push(format!("+{line}"));
    }
    out.truncate(MAX_FILE_DIFF_LINES);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-tools-test-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_fixture(dir: &Path, rel: &str, content: &str) -> PathBuf {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(&p, content).expect("write fixture");
        p
    }

    #[test]
    fn tool_permission_request_maps_actions_and_resources_per_tool() {
        let dir = temp_root("perm-request");
        let req = |name: &str, args: Value| tool_permission_request(name, &args, &dir);
        assert_eq!(
            req("read", json!({"filePath": "a.txt"})),
            ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "read".into(),
                resources: vec!["a.txt".into()],
                save: vec!["*".into()]
            }
        );
        let write_req = req("write", json!({"path": "src/b.txt", "content": "x"}));
        assert_eq!(write_req.action, "edit");
        assert_eq!(write_req.resources, vec!["src/b.txt".to_string()]);
        assert_eq!(write_req.save, vec!["*".to_string()]);
        assert_eq!(write_req.metadata["files"][0]["file"], json!("src/b.txt"));
        assert_eq!(write_req.metadata["files"][0]["status"], json!("added"));
        assert_eq!(req("edit", json!({"filePath": "c.txt"})).action, "edit");
        assert_eq!(
            req(
                "patch",
                json!({"patchText": "*** Begin Patch\n*** Add File: nested/new.txt\n+created\n*** Update File: update.txt\n@@\n-before\n+after\n*** Delete File: remove.txt\n*** End Patch"})
            ),
            ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "edit".into(),
                resources: vec!["nested/new.txt".into(), "update.txt".into(), "remove.txt".into()],
                save: vec!["*".into()]
            }
        );
        assert_eq!(
            req("bash", json!({"command": "rm -rf build"})),
            ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "shell".into(),
                resources: vec!["rm -rf build".into()],
                save: vec!["rm *".into()]
            }
        );
        assert_eq!(req("shell", json!({"command": "ls"})).action, "shell");
        assert_eq!(
            req("list", json!({"path": "src"})),
            ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "read".into(),
                resources: vec!["src".into()],
                save: vec!["*".into()]
            }
        );
        assert_eq!(req("list", json!({})).resources, vec![".".to_string()]);
        assert_eq!(
            req("grep", json!({"pattern": "foo.*"})),
            ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "grep".into(),
                resources: vec!["foo.*".into()],
                save: vec!["*".into()]
            }
        );
        assert_eq!(req("glob", json!({"pattern": "**/*.rs"})).resources, vec!["**/*.rs".to_string()]);
        assert_eq!(
            req("skill", json!({"id": "local-skill"})),
            ToolPermissionRequest {
                metadata: serde_json::json!({}),
                action: "skill".into(),
                resources: vec!["local-skill".into()],
                save: vec!["local-skill".into()]
            }
        );
        assert!(req("skill", json!({})).resources.is_empty());
        assert_eq!(req("websearch", json!({"query": "rust fs"})).resources, vec!["rust fs".to_string()]);
        assert!(req("read", json!({})).resources.is_empty());
        assert!(req("bash", json!({})).resources.is_empty());
        assert!(req("unknown-tool", json!({"x": 1})).resources.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn tool_permission_request_webfetch_site_and_fragment() {
        let dir = temp_root("perm-webfetch");
        let req = tool_permission_request("webfetch", &json!({"url": "https://example.com/a/b?x=1#frag"}), &dir);
        assert_eq!(req.action, "webfetch");
        assert_eq!(req.resources, vec!["https://example.com/a/b?x=1".to_string()], "fragment stripped");
        assert_eq!(
            req.save,
            vec!["https://example.com".to_string(), "https://example.com/*".to_string()]
        );
        let req = tool_permission_request("webfetch", &json!({"url": "https://user@example.com/a"}), &dir);
        assert_eq!(req.save, vec!["https://user@example.com/a".to_string()]);
        let req = tool_permission_request("webfetch", &json!({"url": "https://*.example.com/a"}), &dir);
        assert!(req.save.is_empty(), "{req:?}");
        cleanup(&dir);
    }

    #[test]
    fn tool_policy_decision_tool_use_deny_outranks_auto_deny_and_allow() {
        let request = ToolPermissionRequest {
            metadata: serde_json::json!({}),
            action: "shell".into(),
            resources: vec!["rm -rf build".into()],
            save: vec!["rm -rf build".into()],
        };
        let deny = |action: &str, resource: &str| match (action, resource) {
            ("tool.use", "shell:rm -rf build") => Some("deny".to_string()),
            ("experimental.tool.auto", "shell:rm -rf build") => Some("deny".to_string()),
            _ => None,
        };
        match decide_tool_policy_with(&request, deny) {
            ToolPolicyDecision::Deny { message, save_denied } => {
                assert!(message.contains("Blocked by configuration policy"), "{message}");
                assert!(message.contains("tool.use denies shell:rm -rf build"), "{message}");
                assert!(!save_denied);
            }
            other => panic!("tool.use deny must win over auto deny: {other:?}"),
        }
        let auto_only = |action: &str, resource: &str| match (action, resource) {
            ("experimental.tool.auto", "shell:rm -rf build") => Some("deny".to_string()),
            _ => None,
        };
        assert_eq!(
            decide_tool_policy_with(&request, auto_only),
            ToolPolicyDecision::Ask { save_denied: false }
        );
        let allow = |_: &str, _: &str| Some("allow".to_string());
        assert_eq!(
            decide_tool_policy_with(&request, allow),
            ToolPolicyDecision::Allow { save_denied: false }
        );
        assert_eq!(
            decide_tool_policy_with(&request, |_: &str, _: &str| None),
            ToolPolicyDecision::Allow { save_denied: false }
        );
    }

    #[test]
    fn tool_policy_decision_save_denied_via_resource_or_save_candidate() {
        let request = ToolPermissionRequest {
            metadata: serde_json::json!({}),
            action: "read".into(),
            resources: vec!["a.txt".into()],
            save: vec!["*".into()],
        };
        let by_save = |action: &str, resource: &str| match (action, resource) {
            ("experimental.permission.save", "read:*") => Some("deny".to_string()),
            _ => None,
        };
        assert_eq!(
            decide_tool_policy_with(&request, by_save),
            ToolPolicyDecision::Allow { save_denied: true }
        );
        let by_resource = |action: &str, resource: &str| match (action, resource) {
            ("experimental.permission.save", "read:a.txt") => Some("deny".to_string()),
            _ => None,
        };
        assert!(decide_tool_policy_with(&request, by_resource).save_denied());
        let both = |action: &str, resource: &str| match (action, resource) {
            ("experimental.permission.save", "read:*") | ("experimental.tool.auto", "read:a.txt") => Some("deny".to_string()),
            _ => None,
        };
        assert_eq!(
            decide_tool_policy_with(&request, both),
            ToolPolicyDecision::Ask { save_denied: true }
        );
    }

    #[test]
    fn tool_policy_decision_from_directory_documents() {
        let dir = temp_root("perm-dir");
        write_fixture(
            &dir,
            "opencode.json",
            r#"{"policies":[
                {"action":"tool.use","resource":"edit:denied-xyz.txt","effect":"deny"},
                {"action":"experimental.tool.auto","resource":"shell:needs-ask-xyz *","effect":"deny"},
                {"action":"experimental.permission.save","resource":"read:*","effect":"deny"}
            ]}"#,
        );
        let edit = tool_permission_request("write", &json!({"filePath": "denied-xyz.txt", "content": "x"}), &dir);
        assert!(matches!(
            decide_tool_policy(&dir.display().to_string(), &edit),
            ToolPolicyDecision::Deny { .. }
        ));
        let shell = tool_permission_request("bash", &json!({"command": "needs-ask-xyz now"}), &dir);
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &shell),
            ToolPolicyDecision::Ask { save_denied: false }
        );
        let read = tool_permission_request("read", &json!({"filePath": "anything.txt"}), &dir);
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &read),
            ToolPolicyDecision::Allow { save_denied: true }
        );
        cleanup(&dir);
    }

    #[test]
    fn shell_permission_requests_use_scanner_resources_saves_and_external_dirs() {
        let dir = temp_root("shell-perm-requests");
        let outside = temp_root("shell-perm-outside");
        let base = crate::permission_policy::from_rules(vec![crate::permission_policy::Rule::new("*", "*", "allow")]);

        let requests = shell_tool_permission_requests("bash", &json!({"command": "printf ok && git status > output"}), &dir, &base)
            .expect("parsed shell request");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, "shell");
        assert_eq!(requests[0].resources, vec!["printf ok", "git status > output"]);
        assert_eq!(requests[0].save, vec!["printf *", "git status *"]);
        assert_eq!(requests[0].metadata, json!({}));

        let command = format!("cd '{}' && pwd", outside.display());
        let requests =
            shell_tool_permission_requests("bash", &json!({"command": command}), &dir, &base).expect("external directory request");
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0].action, "external_directory");
        assert_eq!(requests[0].resources, vec![format!("{}/*", outside.display())]);
        assert_eq!(requests[1].action, "shell");
        assert_eq!(requests[1].resources, vec!["pwd"]);
        assert_eq!(requests[1].save, vec!["pwd *"]);

        // An external workdir carries its own external_directory target.
        let workdir_requests = shell_tool_permission_requests(
            "bash",
            &json!({"command": "pwd", "workdir": outside.display().to_string()}),
            &dir,
            &base,
        )
        .expect("external workdir");
        assert_eq!(workdir_requests[0].action, "external_directory");
        assert_eq!(workdir_requests[0].resources, vec![format!("{}/*", outside.display())]);
        assert_eq!(workdir_requests[1].resources, vec!["pwd"]);

        // Opaque command: external_directory "*" then exact shell command
        // with metadata.reason and no save candidate.
        let opaque_command = "alias p=true; printf hello > marker";
        let opaque = shell_tool_permission_requests("bash", &json!({"command": opaque_command}), &dir, &base).expect("opaque requests");
        assert_eq!(opaque.len(), 2);
        assert_eq!(opaque[0].action, "external_directory");
        assert_eq!(opaque[0].resources, vec!["*"]);
        assert!(opaque[0].save.is_empty());
        assert_eq!(opaque[1].action, "shell");
        assert_eq!(opaque[1].resources, vec![opaque_command]);
        assert!(opaque[1].save.is_empty());
        assert_eq!(opaque[1].metadata, json!({"reason": "dynamic-execution"}));

        // A shell deny in the base policy makes an opaque command
        // unverifiable instead of asking.
        let deny = crate::permission_policy::from_rules(vec![
            crate::permission_policy::Rule::new("*", "*", "allow"),
            crate::permission_policy::Rule::new("shell", "rm *", "deny"),
        ]);
        let error = shell_tool_permission_requests("bash", &json!({"command": opaque_command}), &dir, &deny).expect_err("unverifiable");
        assert!(
            error.contains("Portable shell scanner cannot analyze command: dynamic-execution"),
            "{error}"
        );
        assert!(error.contains("A shell deny rule is configured"), "{error}");
        cleanup(&dir);
        cleanup(&outside);
    }

    #[test]
    fn opaque_shell_policy_broad_denies_require_fresh_approval() {
        let dir = temp_root("shell-opaque-policy");
        let request = ToolPermissionRequest {
            metadata: json!({"reason": "dynamic-execution"}),
            action: "shell".into(),
            resources: vec!["eval $CMD".into()],
            save: Vec::new(),
        };
        let write_config = |policies: &str| {
            write_fixture(&dir, "opencode.json", &format!(r#"{{"policies":[{policies}]}}"#));
        };

        write_config(r#"{"action":"tool.use","resource":"shell:rm -rf *","effect":"deny"}"#);
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &request),
            ToolPolicyDecision::Ask { save_denied: false }
        );

        // A later broad allow lifts an earlier shell deny for opaque commands.
        write_config(
            r#"{"action":"tool.use","resource":"shell:rm -rf *","effect":"deny"},
               {"action":"tool.use","resource":"shell:*","effect":"allow"}"#,
        );
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &request),
            ToolPolicyDecision::Allow { save_denied: false }
        );

        // A broad experimental.tool.auto deny also forces an ask.
        write_config(r#"{"action":"experimental.tool.auto","resource":"shell:rm *","effect":"deny"}"#);
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &request),
            ToolPolicyDecision::Ask { save_denied: false }
        );

        // Specific allows do not lift a broad deny for opaque analysis.
        write_config(
            r#"{"action":"tool.use","resource":"shell:rm -rf *","effect":"deny"},
               {"action":"tool.use","resource":"shell:eval $CMD","effect":"allow"}"#,
        );
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &request),
            ToolPolicyDecision::Ask { save_denied: false }
        );

        // Non-opaque shell requests are unaffected by the opaque arm.
        let normal = ToolPermissionRequest {
            metadata: json!({}),
            action: "shell".into(),
            resources: vec!["echo hi".into()],
            save: vec!["echo *".into()],
        };
        write_config(r#"{"action":"tool.use","resource":"shell:rm -rf *","effect":"deny"}"#);
        assert_eq!(
            decide_tool_policy(&dir.display().to_string(), &normal),
            ToolPolicyDecision::Allow { save_denied: false }
        );
        cleanup(&dir);
    }

    #[test]
    fn catalog_filtering_hides_only_tool_use_denied_tools() {
        let names = |defs: Vec<ToolDef>| defs.into_iter().map(|d| d.name).collect::<Vec<_>>();
        let all = names(tool_defs());

        // Deny bash (`shell:*`): bash hidden, every other tool present.
        let deny_shell = |action: &str, resource: &str| match (action, resource) {
            ("tool.use", "shell:*") => Some("deny".to_string()),
            _ => None,
        };
        let visible = names(filter_denied_tool_defs_with(tool_defs(), deny_shell));
        assert!(!visible.contains(&"shell".to_string()), "{visible:?}");
        assert_eq!(visible.len(), all.len() - 1, "{visible:?}");
        for name in &visible {
            assert!(all.contains(name), "{name}");
        }

        // `experimental.tool.auto` deny alone decides Ask, never hides.
        let auto_shell = |action: &str, resource: &str| match (action, resource) {
            ("experimental.tool.auto", "shell:*") => Some("deny".to_string()),
            _ => None,
        };
        assert_eq!(names(filter_denied_tool_defs_with(tool_defs(), auto_shell)), all);

        // Deny `*`: every tool's `tool.use` probe (`{action}:*`) is denied.
        let deny_all = |action: &str, resource: &str| match (action, resource) {
            ("tool.use", _) if resource.ends_with(":*") => Some("deny".to_string()),
            _ => None,
        };
        assert!(filter_denied_tool_defs_with(tool_defs(), deny_all).is_empty());

        // Allow-specific overrides wildcard deny: the matcher resolves
        // `shell:*` to allow (last matching rule) while every other
        // action's probe stays denied, so only bash remains visible.
        let allow_shell = |action: &str, resource: &str| match (action, resource) {
            ("tool.use", "shell:*") => Some("allow".to_string()),
            ("tool.use", _) if resource.ends_with(":*") => Some("deny".to_string()),
            _ => None,
        };
        assert_eq!(
            names(filter_denied_tool_defs_with(tool_defs(), allow_shell)),
            vec!["shell".to_string()]
        );
    }

    #[test]
    fn visible_tool_defs_from_directory_documents() {
        let dir = temp_root("perm-catalog");
        let names = |defs: Vec<ToolDef>| defs.into_iter().map(|d| d.name).collect::<Vec<_>>();
        let all = names(tool_defs());
        let write_config = |policies: &str| {
            write_fixture(
                &dir,
                "opencode.json",
                &format!(r#"{{"experimental":{{"todo":true}},"policies":[{policies}]}}"#),
            );
        };

        // Whole-action deny hides bash only; glob matching is upstream's.
        write_config(r#"{"action":"tool.use","resource":"shell:*","effect":"deny"}"#);
        let visible = names(visible_tool_defs(&dir.display().to_string()));
        assert!(!visible.contains(&"shell".to_string()), "{visible:?}");
        assert_eq!(visible.len(), all.len() - 1, "{visible:?}");

        // Resource-specific deny does not hide the tool (execution blocks it).
        write_config(r#"{"action":"tool.use","resource":"edit:denied-xyz.txt","effect":"deny"}"#);
        let visible = names(visible_tool_defs(&dir.display().to_string()));
        assert!(
            visible.contains(&"write".to_string()) && visible.contains(&"edit".to_string()),
            "{visible:?}"
        );

        // Deny `*` empties the catalog.
        write_config(r#"{"action":"tool.use","resource":"*","effect":"deny"}"#);
        assert!(visible_tool_defs(&dir.display().to_string()).is_empty());

        // A later allow-specific rule overrides the wildcard deny for bash.
        write_config(r#"{"action":"tool.use","resource":"*","effect":"deny"},{"action":"tool.use","resource":"shell:*","effect":"allow"}"#);
        assert_eq!(names(visible_tool_defs(&dir.display().to_string())), vec!["shell".to_string()]);
        cleanup(&dir);
    }

    #[test]
    fn write_then_read_honors_offset_and_limit() {
        let dir = temp_root("read");
        let out = execute("write", &json!({"filePath": "a.txt", "content": "line1\nline2\nline3\n"}), &dir);
        assert_eq!(out, "Created file successfully: a.txt");

        assert_eq!(
            execute("read", &json!({"filePath": "a.txt"}), &dir),
            "Read file a.txt, lines 1-3\n1: line1\n2: line2\n3: line3"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "a.txt", "offset": 2, "limit": 1}), &dir),
            "Read file a.txt, lines 2-2\n2: line2\n[Output truncated. Continue reading with offset: 3]"
        );
        assert!(
            execute("read", &json!({}), &dir).contains("filePath is required"),
            "missing filePath must be reported"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "missing.txt"}), &dir),
            "File not found: missing.txt"
        );
        cleanup(&dir);
    }

    #[test]
    fn read_zero_limit_negative_and_past_end_offsets_and_continuation() {
        let dir = temp_root("read-edges");
        write_fixture(&dir, "lines.txt", "one\ntwo\nthree\nfour\nfive\n");

        // Zero limit is rejected before reading (upstream).
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "limit": 0}), &dir),
            "Limit must be a positive integer"
        );
        // Offset 0 behaves as 1.
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "offset": 0, "limit": 1}), &dir),
            "Read file lines.txt, lines 1-1\n1: one\n[Output truncated. Continue reading with offset: 2]"
        );
        // Negative offset counts back from the end.
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "offset": -2}), &dir),
            "Read file lines.txt, lines 4-5\n4: four\n5: five"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "offset": -50}), &dir),
            "Read file lines.txt, lines 1-5\n1: one\n2: two\n3: three\n4: four\n5: five"
        );
        // Extreme negative offsets saturate instead of overflowing.
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "offset": i64::MIN, "limit": 1}), &dir),
            "Read file lines.txt, lines 1-1\n1: one\n[Output truncated. Continue reading with offset: 2]"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "offset": -4, "limit": 2}), &dir),
            "Read file lines.txt, lines 2-3\n2: two\n3: three\n[Output truncated. Continue reading with offset: 4]"
        );
        // Past-the-end offset returns the last `limit` lines.
        assert_eq!(
            execute("read", &json!({"filePath": "lines.txt", "offset": 9, "limit": 2}), &dir),
            "Read file lines.txt, lines 4-5 (offset 9 is past the end; the file has 5 lines)\n4: four\n5: five"
        );
        // `path` is accepted as an alias for `filePath`.
        assert_eq!(
            execute("read", &json!({"path": "lines.txt", "offset": 2, "limit": 1}), &dir),
            "Read file lines.txt, lines 2-2\n2: two\n[Output truncated. Continue reading with offset: 3]"
        );
        // A selected trailing blank line is preserved before continuation.
        write_fixture(&dir, "blank.txt", "alpha\n\nomega\n");
        assert_eq!(
            execute("read", &json!({"filePath": "blank.txt", "limit": 2}), &dir),
            "Read file blank.txt, lines 1-2\n1: alpha\n2: \n[Output truncated. Continue reading with offset: 3]"
        );
        // Default page is capped at 2000 lines with a continuation marker.
        let big: Vec<String> = (1..=2001).map(|n| n.to_string()).collect();
        write_fixture(&dir, "big.txt", &big.join("\n"));
        let page = execute("read", &json!({"filePath": "big.txt"}), &dir);
        assert!(
            page.ends_with("[Output truncated. Continue reading with offset: 2001]"),
            "{page:.80}…"
        );
        assert!(page.starts_with("Read file big.txt, lines 1-2000\n"), "{page:.80}…");
        assert!(page.contains("\n2000: 2000"), "line 2000 must be in the first page");
        cleanup(&dir);
    }

    #[test]
    fn read_binary_nul_lossy_utf8_and_directory_listing() {
        let dir = temp_root("read-binary");

        // NUL inside the selected page: upstream binary error string.
        std::fs::write(dir.join("bin.dat"), b"one\narch\x00ive\n").expect("write binary");
        assert_eq!(
            execute("read", &json!({"filePath": "bin.dat", "offset": 2, "limit": 1}), &dir),
            "Cannot read binary file: bin.dat"
        );
        // NUL after the requested page does not reject the read.
        std::fs::write(dir.join("nul-after.txt"), b"one\n\x00\n").expect("write nul-after");
        assert_eq!(
            execute("read", &json!({"filePath": "nul-after.txt", "limit": 1}), &dir),
            "Read file nul-after.txt, lines 1-1\n1: one\n[Output truncated. Continue reading with offset: 2]"
        );
        // Malformed UTF-8 decodes lossily; a binary-sounding extension
        // does not matter when the content is plain text.
        std::fs::write(dir.join("malformed.txt"), [0x68u8, 0x69, 0x80]).expect("write malformed");
        assert_eq!(
            execute("read", &json!({"filePath": "malformed.txt"}), &dir),
            "Read file malformed.txt, lines 1-1\n1: hi\u{FFFD}"
        );
        write_fixture(&dir, "notes.docx", "plain text");
        assert_eq!(
            execute("read", &json!({"filePath": "notes.docx"}), &dir),
            "Read file notes.docx, lines 1-1\n1: plain text"
        );

        // Directory reads list entries (directories first), paged, and
        // reject negative offsets with the upstream message.
        write_fixture(&dir, "src/b.txt", "x");
        write_fixture(&dir, "src/a.txt", "x");
        std::fs::create_dir_all(dir.join("src/subdir")).expect("create subdir");
        assert_eq!(
            execute("read", &json!({"filePath": "src"}), &dir),
            "Read directory src, entries 1-3\nsubdir/\na.txt\nb.txt"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "src", "offset": 2, "limit": 1}), &dir),
            "Read directory src, entries 2-2\na.txt\n[Output truncated. Continue reading with offset: 3]"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "src", "offset": -1}), &dir),
            "A negative offset only works for files, and src is a directory"
        );
        cleanup(&dir);
    }

    #[test]
    fn read_serialization_matches_upstream_cases() {
        let dir = temp_root("read-upstream-cases");
        let cases: &[(&str, &str, serde_json::Value, &str)] = &[
            (
                "gif.txt",
                "GIF8 is text",
                json!({}),
                "Read file gif.txt, lines 1-1\n1: GIF8 is text",
            ),
            (
                "blank.txt",
                "alpha\n\nomega\n",
                json!({"limit": 2}),
                "Read file blank.txt, lines 1-2\n1: alpha\n2: \n[Output truncated. Continue reading with offset: 3]",
            ),
            (
                "trailing.txt",
                "alpha\n\n",
                json!({"limit": 2}),
                "Read file trailing.txt, lines 1-2\n1: alpha\n2: ",
            ),
            ("empty.txt", "", json!({}), "Read file empty.txt, 0 lines"),
            ("newline.txt", "\n", json!({"limit": 1}), "Read file newline.txt, lines 1-1\n1: "),
            (
                "offsets.txt",
                "one\ntwo\nthree\nfour\nfive\n",
                json!({"offset": -3}),
                "Read file offsets.txt, lines 3-5\n3: three\n4: four\n5: five",
            ),
        ];
        for (name, content, page, expected) in cases {
            write_fixture(&dir, name, content);
            let mut args = page.clone();
            args["filePath"] = json!(name);
            assert_eq!(&execute("read", &args, &dir), expected, "case {name}");
        }
        cleanup(&dir);
    }

    #[test]
    fn read_empty_past_end_oversized_and_byte_cap() {
        let dir = temp_root("read-pages");

        write_fixture(&dir, "empty.txt", "");
        assert_eq!(
            execute("read", &json!({"filePath": "empty.txt"}), &dir),
            "Read file empty.txt, 0 lines"
        );
        assert_eq!(
            execute("read", &json!({"filePath": "empty.txt", "offset": 5}), &dir),
            "Read file empty.txt, 0 lines (offset 5 is past the end; the file has 0 lines)"
        );

        // A line larger than one page is excerpted, not silently cut.
        let huge = "z".repeat(60 * 1024);
        write_fixture(&dir, "huge.txt", &huge);
        let out = execute("read", &json!({"filePath": "huge.txt"}), &dir);
        assert!(
            out.starts_with("Read file huge.txt, line 1\n1: [line 1 is 60 KB; only its first 2,000 characters are shown below]\n"),
            "{out:.120}…"
        );
        assert_eq!(out.matches('z').count(), 2_000, "excerpt must be 2,000 chars");

        // The 50 KB content cap stops at a line boundary and points at
        // the next unread line (each line is 101 bytes with its newline).
        let many: Vec<String> = (1..=600).map(|n| format!("{n:0>100}")).collect();
        write_fixture(&dir, "many.txt", &(many.join("\n") + "\n"));
        let page = execute("read", &json!({"filePath": "many.txt"}), &dir);
        assert!(page.starts_with("Read file many.txt, lines 1-"), "{page:.80}…");
        assert!(
            page.ends_with("[Output truncated. Continue reading with offset: 507]"),
            "{page:.80}…"
        );

        // CRLF content is numbered without the carriage return.
        std::fs::write(dir.join("crlf.txt"), b"one\r\ntwo\r\n").expect("write crlf");
        assert_eq!(
            execute("read", &json!({"filePath": "crlf.txt"}), &dir),
            "Read file crlf.txt, lines 1-2\n1: one\n2: two"
        );
        cleanup(&dir);
    }

    #[test]
    fn edit_single_ambiguous_and_replace_all() {
        let dir = temp_root("edit");
        write_fixture(&dir, "a.txt", "foo bar foo\nunique\n");

        let ambiguous = execute(
            "edit",
            &json!({"filePath": "a.txt", "oldString": "foo", "newString": "baz", "replaceAll": false}),
            &dir,
        );
        assert_eq!(
            ambiguous,
            "Found 2 matches for oldString, but expected exactly one. \
             Add more surrounding context to make oldString unique, or set replaceAll \
             to true to replace every occurrence."
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "foo bar foo\nunique\n",
            "ambiguous edit must not modify the file"
        );

        let replaced = execute(
            "edit",
            &json!({"filePath": "a.txt", "oldString": "foo", "newString": "baz", "replaceAll": true}),
            &dir,
        );
        assert_eq!(replaced, "Edited a.txt (2 replacements)");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "baz bar baz\nunique\n"
        );

        let single = execute(
            "edit",
            &json!({"filePath": "a.txt", "oldString": "unique", "newString": "only"}),
            &dir,
        );
        assert_eq!(single, "Edited a.txt (1 replacement)");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read back"),
            "baz bar baz\nonly\n"
        );

        assert!(execute("edit", &json!({"filePath": "a.txt", "oldString": "", "newString": "x"}), &dir,).contains("must not be empty"));
        assert_eq!(
            execute("edit", &json!({"filePath": "a.txt", "oldString": "absent", "newString": "x"}), &dir),
            "Could not find oldString in a.txt. It must match exactly, including whitespace and indentation."
        );
        cleanup(&dir);
    }

    #[test]
    fn edit_upstream_messages_and_fallback_tiers() {
        let dir = temp_root("edit-fallbacks");

        // Identical old/new is a no-op error, checked before emptiness.
        write_fixture(&dir, "ident.txt", "same same");
        assert_eq!(
            execute(
                "edit",
                &json!({"filePath": "ident.txt", "oldString": "same", "newString": "same"}),
                &dir
            ),
            "No changes to apply: oldString and newString are identical."
        );
        assert_eq!(
            execute("edit", &json!({"filePath": "ident.txt", "oldString": "", "newString": ""}), &dir),
            "No changes to apply: oldString and newString are identical."
        );
        assert_eq!(std::fs::read_to_string(dir.join("ident.txt")).expect("read back"), "same same");

        // Trailing-whitespace tier: untouched lines keep their bytes,
        // matched lines take the replacement verbatim. Also covers the
        // upstream `path` argument alias.
        write_fixture(&dir, "whitespace.txt", "before  \nmatch  \nnext\t\nafter  \n");
        assert_eq!(
            execute(
                "edit",
                &json!({"path": "whitespace.txt", "oldString": "match\nnext", "newString": "changed"}),
                &dir
            ),
            "Edited whitespace.txt (1 replacement)"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("whitespace.txt")).expect("read back"),
            "before  \nchanged\nafter  \n"
        );

        // Typography tier runs only after exact matching fails, and an
        // exact match wins over folded matches elsewhere in the file.
        write_fixture(
            &dir,
            "unicode.txt",
            "exact - match\ncurly \u{201C}quotes\u{201D}\nminus \u{2212} one\nspace\u{00A0}here\nexact \u{2212} match\n",
        );
        let folded = execute(
            "edit",
            &json!({"filePath": "unicode.txt", "oldString": "curly \"quotes\"\nminus - one\nspace here", "newString": "normalized"}),
            &dir,
        );
        assert_eq!(folded, "Edited unicode.txt (1 replacement)", "{folded}");
        let exact = execute(
            "edit",
            &json!({"filePath": "unicode.txt", "oldString": "exact - match", "newString": "selected"}),
            &dir,
        );
        assert_eq!(exact, "Edited unicode.txt (1 replacement)", "{exact}");
        assert_eq!(
            std::fs::read_to_string(dir.join("unicode.txt")).expect("read back"),
            "selected\nnormalized\nexact \u{2212} match\n"
        );

        // CRLF is preserved through the trailing-whitespace tier.
        std::fs::write(dir.join("windows.txt"), b"a  \r\nb\t\r\n").expect("write crlf");
        let crlf = execute(
            "edit",
            &json!({"filePath": "windows.txt", "oldString": "a\nb", "newString": "x"}),
            &dir,
        );
        assert_eq!(crlf, "Edited windows.txt (1 replacement)", "{crlf}");
        assert_eq!(std::fs::read(dir.join("windows.txt")).expect("read back"), b"x\r\n");

        // Mixed endings: each region keeps its own endings.
        std::fs::write(dir.join("mostly-crlf.txt"), b"one\r\ntwo\r\nthree\nfour\r\n").expect("write mixed");
        for (old, new) in [("o\nthree\nfo", "O\nTHREE\nFO"), ("one", "ONE\nUNO")] {
            let out = execute(
                "edit",
                &json!({"filePath": "mostly-crlf.txt", "oldString": old, "newString": new}),
                &dir,
            );
            assert!(out.starts_with("Edited mostly-crlf.txt"), "{out}");
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("mostly-crlf.txt")).expect("read back"),
            "ONE\r\nUNO\r\ntwO\r\nTHREE\nFOur\r\n"
        );

        // Edits differing only in `\r` apply to the exact bytes.
        std::fs::write(dir.join("strip.txt"), b"a\r\nb\r\n").expect("write strip");
        assert_eq!(
            execute(
                "edit",
                &json!({"filePath": "strip.txt", "oldString": "\r", "newString": "", "replaceAll": true}),
                &dir,
            ),
            "Edited strip.txt (2 replacements)"
        );
        assert_eq!(std::fs::read_to_string(dir.join("strip.txt")).expect("read back"), "a\nb\n");

        // A folded match that writes back identical bytes is a no-op error.
        write_fixture(&dir, "quote.txt", "it\u{2019}s here\n");
        let noop = execute(
            "edit",
            &json!({"filePath": "quote.txt", "oldString": "it's here", "newString": "it\u{2019}s here"}),
            &dir,
        );
        assert!(noop.contains("No changes to apply: the edit leaves quote.txt unchanged."), "{noop}");
        assert_eq!(
            std::fs::read_to_string(dir.join("quote.txt")).expect("read back"),
            "it\u{2019}s here\n"
        );

        // Non-UTF-8 files are refused and left byte-identical.
        let latin1: &[u8] = b"// Jos\xe9\nint MAX = 10;\n";
        std::fs::write(dir.join("Invoice.java"), latin1).expect("write latin1");
        let refused = execute(
            "edit",
            &json!({"filePath": "Invoice.java", "oldString": "MAX = 10", "newString": "MAX = 25"}),
            &dir,
        );
        assert!(
            refused.contains("Unable to edit Invoice.java: file is not valid UTF-8."),
            "{refused}"
        );
        assert_eq!(std::fs::read(dir.join("Invoice.java")).expect("read back"), latin1);

        // Specific missing-file and directory errors.
        assert_eq!(
            execute(
                "edit",
                &json!({"filePath": "missing.ts", "oldString": "before", "newString": "after"}),
                &dir
            ),
            "File not found: missing.ts"
        );
        std::fs::create_dir_all(dir.join("edit_src")).expect("create edit_src");
        assert_eq!(
            execute(
                "edit",
                &json!({"filePath": "edit_src", "oldString": "before", "newString": "after"}),
                &dir
            ),
            "Path is a directory, not a file: edit_src"
        );

        // Miss hints: closest lines, and newString-already-applied.
        write_fixture(
            &dir,
            "miss.ts",
            "import { a } from './a'\n\nexport function run() {\n  const value = a()\n  return value + 1\n}\n",
        );
        let missed = execute(
            "edit",
            &json!({"filePath": "miss.ts", "oldString": "export function run() {\n\tconst value = a()\n\treturn value + 2\n}", "newString": "x"}),
            &dir,
        );
        assert!(
            missed.contains(
                "The closest lines in the file:\n3: export function run() {\n4:   const value = a()\n5:   return value + 1\n6: }"
            ),
            "{missed}"
        );
        let applied = execute(
            "edit",
            &json!({"filePath": "miss.ts", "oldString": "const value = b()", "newString": "  const value = a()\n  return value + 1"}),
            &dir,
        );
        assert!(
            applied.contains("newString is already in the file, so this edit may already be applied."),
            "{applied}"
        );
        cleanup(&dir);
    }

    #[test]
    fn write_creates_parents_reports_created_vs_wrote_and_preserves_bom() {
        let dir = temp_root("write-messages");

        // Parent directories are created; the `path` alias works.
        assert_eq!(
            execute("write", &json!({"path": "src/new.txt", "content": "created"}), &dir),
            "Created file successfully: src/new.txt"
        );
        assert_eq!(std::fs::read_to_string(dir.join("src/new.txt")).expect("read back"), "created");
        assert_eq!(
            execute("write", &json!({"filePath": "src/new.txt", "content": "after"}), &dir),
            "Wrote file successfully: src/new.txt"
        );

        // An absolute path inside the working directory is reported
        // relative to it.
        let absolute = dir.join("abs.txt").display().to_string();
        assert_eq!(
            execute("write", &json!({"filePath": absolute, "content": "inside"}), &dir),
            "Created file successfully: abs.txt"
        );

        // Overwriting a BOM file keeps exactly one BOM, with or without
        // a BOM in the new content.
        std::fs::write(dir.join("bom.txt"), "\u{FEFF}before").expect("write bom");
        execute("write", &json!({"filePath": "bom.txt", "content": "after"}), &dir);
        assert_eq!(std::fs::read_to_string(dir.join("bom.txt")).expect("read back"), "\u{FEFF}after");
        std::fs::write(dir.join("bom2.txt"), "before").expect("seed bom2");
        execute("write", &json!({"filePath": "bom2.txt", "content": "\u{FEFF}after"}), &dir);
        assert_eq!(std::fs::read(dir.join("bom2.txt")).expect("read back"), "\u{FEFF}after".as_bytes());

        // Write failures use the upstream plugin's generic message.
        std::fs::create_dir_all(dir.join("adir")).expect("create adir");
        assert_eq!(
            execute("write", &json!({"filePath": "adir", "content": "x"}), &dir),
            "Unable to write adir"
        );
        write_fixture(&dir, "blocker.txt", "x");
        assert_eq!(
            execute("write", &json!({"filePath": "blocker.txt/inner.txt", "content": "x"}), &dir),
            "Unable to write blocker.txt/inner.txt"
        );
        cleanup(&dir);
    }

    #[test]
    fn glob_finds_files_by_pattern_and_exact_name() {
        let dir = temp_root("glob");
        write_fixture(&dir, "a.rs", "fn a() {}\n");
        write_fixture(&dir, "b.txt", "hello\n");
        write_fixture(&dir, "sub/c.rs", "fn c() {}\n");

        let recursive = execute("glob", &json!({"pattern": "**/*.rs"}), &dir);
        let a_path = dir.join("a.rs").display().to_string();
        let c_path = dir.join("sub/c.rs").display().to_string();
        assert!(recursive.contains(&a_path), "{recursive}");
        assert!(recursive.contains(&c_path), "{recursive}");
        assert!(!recursive.contains("b.txt"), "{recursive}");
        assert!(
            recursive.find(&a_path) < recursive.find(&c_path),
            "glob results must be sorted: {recursive}"
        );

        let by_ext = execute("glob", &json!({"pattern": "*.txt"}), &dir);
        assert!(by_ext.contains("b.txt"), "{by_ext}");
        assert!(!by_ext.contains("a.rs"), "{by_ext}");

        let exact = execute("glob", &json!({"pattern": "b.txt"}), &dir);
        assert_eq!(exact, dir.join("b.txt").display().to_string());

        // Hidden entries are skipped unless `hidden` is true, and `limit`
        // bounds the result count.
        write_fixture(&dir, ".hidden.rs", "fn h() {}\n");
        write_fixture(&dir, ".hidden/c.rs", "fn c() {}\n");
        let visible = execute("glob", &json!({"pattern": "**/*.rs"}), &dir);
        assert!(!visible.contains(".hidden"), "{visible}");
        let hidden = execute("glob", &json!({"pattern": "**/*.rs", "hidden": true}), &dir);
        assert!(hidden.contains(".hidden.rs"), "{hidden}");
        assert!(hidden.contains(".hidden/c.rs"), "{hidden}");
        let limited = execute("glob", &json!({"pattern": "**/*.rs", "limit": 1}), &dir);
        assert!(limited.starts_with(&dir.join("a.rs").display().to_string()), "{limited}");
        assert!(
            limited.contains("(Results are truncated: showing first 1 results. Consider using a more specific path or pattern.)"),
            "{limited}"
        );
        assert_eq!(execute("glob", &json!({"pattern": "*.nope"}), &dir), "No files found");
        assert_eq!(
            execute("glob", &json!({"pattern": "*", "path": "missing"}), &dir),
            "Search path does not exist: missing"
        );

        // A non-directory search root is rejected with the upstream text.
        assert_eq!(
            execute("glob", &json!({"pattern": "*", "path": "a.rs"}), &dir),
            "Search path is not a directory: a.rs"
        );
        cleanup(&dir);
    }

    #[test]
    fn grep_finds_text_and_skips_target() {
        let dir = temp_root("grep");
        write_fixture(&dir, "a.txt", "needle here\nother\n");
        write_fixture(&dir, "b.rs", "needle in rust\n");
        write_fixture(&dir, "target/b.txt", "needle in target\n");

        let out = execute("grep", &json!({"pattern": "needle"}), &dir);
        assert!(out.contains("needle here"), "{out}");
        assert!(!out.contains("target"), "{out}");

        // `include` narrows files like ripgrep's --glob.
        let only_rs = execute("grep", &json!({"pattern": "needle", "include": "*.rs"}), &dir);
        assert!(only_rs.contains("b.rs"), "{only_rs}");
        assert!(!only_rs.contains("a.txt"), "{only_rs}");

        // Literal matching treats regex metacharacters as text, and
        // caseSensitive=false folds case.
        write_fixture(&dir, "literal.txt", "a.b needle\nA.B NEEDLE\n");
        let literal = execute(
            "grep",
            &json!({"pattern": "a.b", "path": "literal.txt", "literal": true, "caseSensitive": false}),
            &dir,
        );
        assert!(literal.contains("a.b needle"), "{literal}");
        assert!(literal.contains("A.B NEEDLE"), "{literal}");

        assert_eq!(execute("grep", &json!({"pattern": "absent"}), &dir), "No matches found");
        assert_eq!(
            execute("grep", &json!({"pattern": "needle", "path": "missing"}), &dir),
            "Search path does not exist: missing"
        );
        let truncated = execute("grep", &json!({"pattern": "needle", "limit": 1}), &dir);
        assert!(truncated.contains("Results are truncated: showing first 1 results"), "{truncated}");
        cleanup(&dir);
    }

    #[test]
    fn bash_echo_reports_exit_code() {
        let dir = temp_root("bash-echo");
        let out = execute("bash", &json!({"command": "echo hello"}), &dir);
        assert!(out.contains("hello"), "{out}");
        assert!(!out.contains("(exit 0)"), "{out}");
        // Upstream shell plugin exports AGENT/OPENCODE and defaults AI_AGENT.
        let env = execute(
            "bash",
            &json!({"command": "printf '%s|%s|%s' \"$AGENT\" \"$OPENCODE\" \"$AI_AGENT\""}),
            &dir,
        );
        assert!(env.contains("1|1|"), "{env}");
        let ai_agent = env.split('|').nth(2).unwrap_or("").trim_end();
        assert!(!ai_agent.is_empty(), "{env}");
        cleanup(&dir);
    }

    #[test]
    fn bash_timeout_kills_sleep_and_reports_partial_output() {
        let dir = temp_root("bash-timeout");
        let start = std::time::Instant::now();
        let out = execute("bash", &json!({"command": "echo early; sleep 5", "timeout": 1000}), &dir);
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}: {out}");
        assert!(out.contains("early"), "partial output lost: {out}");
        assert!(out.contains("timeout"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn bash_honors_workdir_and_cwd_alias() {
        let dir = temp_root("bash-workdir");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");
        std::fs::create_dir_all(dir.join("other")).expect("create other dir");

        // `pwd -L` prints the directory the shell started in; compare
        // against the canonical path so a symlinked temp dir cannot flake.
        let sub = std::fs::canonicalize(dir.join("sub")).expect("canonical sub");
        let other = std::fs::canonicalize(dir.join("other")).expect("canonical other");
        let via_workdir = execute("bash", &json!({"command": "pwd -L", "workdir": "sub"}), &dir);
        assert!(via_workdir.contains(&sub.display().to_string()), "{via_workdir}");

        // `cwd` is accepted as an alias when `workdir` is absent (upstream
        // tool-input-repair renames cwd -> workdir only in that case).
        let via_cwd = execute("bash", &json!({"command": "pwd -L", "cwd": "sub"}), &dir);
        assert!(via_cwd.contains(&sub.display().to_string()), "{via_cwd}");

        // When both are passed, `workdir` wins and `cwd` is ignored.
        let both = execute("bash", &json!({"command": "pwd -L", "workdir": "sub", "cwd": "other"}), &dir);
        assert!(both.contains(&sub.display().to_string()), "{both}");
        assert!(!both.contains(&other.display().to_string()), "{both}");

        // Absolute workdir is honored as-is.
        let via_abs = execute(
            "bash",
            &json!({"command": "pwd -L", "workdir": dir.join("other").display().to_string()}),
            &dir,
        );
        assert!(via_abs.contains(&other.display().to_string()), "{via_abs}");

        // Upstream tool name "shell" is accepted as an alias for "bash".
        let aliased = execute("shell", &json!({"command": "echo aliased"}), &dir);
        assert!(aliased.contains("aliased"), "{aliased}");
        cleanup(&dir);
    }

    #[test]
    fn bash_missing_or_file_workdir_reports_upstream_message() {
        let dir = temp_root("bash-workdir-errors");
        write_fixture(&dir, "afile.txt", "x");

        let missing = execute("bash", &json!({"command": "echo hi", "workdir": "missing"}), &dir);
        assert_eq!(
            missing,
            format!("Working directory does not exist: {}", dir.join("missing").display())
        );

        let via_cwd = execute("bash", &json!({"command": "echo hi", "cwd": "missing"}), &dir);
        assert_eq!(via_cwd, missing);

        let not_dir = execute("bash", &json!({"command": "echo hi", "workdir": "afile.txt"}), &dir);
        assert_eq!(
            not_dir,
            format!("Working directory is not a directory: {}", dir.join("afile.txt").display())
        );
        cleanup(&dir);
    }

    #[test]
    fn bash_timeout_zero_falls_back_to_default_and_uses_ms_units() {
        let dir = temp_root("bash-timeout-zero");
        // A direct foreground timeout 0 falls back to the default upstream:
        // a quick command still just completes.
        let out = execute("bash", &json!({"command": "echo done", "timeout": 0}), &dir);
        assert!(out.contains("done"), "{out}");

        // Milliseconds: 250ms kills a 5s sleep well before it would finish.
        let start = std::time::Instant::now();
        let out = execute("bash", &json!({"command": "sleep 5", "timeout": 250}), &dir);
        assert!(start.elapsed() < Duration::from_secs(4), "took {:?}: {out}", start.elapsed());
        assert!(out.contains("timeout after 250ms"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn validate_workdir_resolves_and_reports_upstream_messages() {
        let dir = temp_root("validate-workdir");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");
        write_fixture(&dir, "afile.txt", "x");

        // Relative, absolute, "."-normalized, and empty (= cwd itself) all pass.
        assert_eq!(validate_workdir(&dir, "sub").expect("relative subdir"), dir.join("sub"));
        assert_eq!(
            validate_workdir(&dir, &dir.join("sub").display().to_string()).expect("absolute subdir"),
            dir.join("sub")
        );
        assert_eq!(validate_workdir(&dir, "./sub").expect("dot subdir"), dir.join("sub"));
        assert_eq!(validate_workdir(&dir, "").expect("empty means cwd"), dir);

        // Exact upstream strings, with the resolved path (not the raw input).
        assert_eq!(
            validate_workdir(&dir, "missing").expect_err("missing must fail"),
            format!("Working directory does not exist: {}", dir.join("missing").display())
        );
        assert_eq!(
            validate_workdir(&dir, "afile.txt").expect_err("file must fail"),
            format!("Working directory is not a directory: {}", dir.join("afile.txt").display())
        );
        // A missing cwd itself is reported the same way (bash with no workdir set).
        let gone = dir.join("gone");
        assert_eq!(
            validate_workdir(&gone, "").expect_err("missing cwd must fail"),
            format!("Working directory does not exist: {}", gone.display())
        );
        // Machine-prefixed cwd is NOT interpreted here (handlers map it to 503
        // before calling); it resolves under cwd and reports does-not-exist.
        assert_eq!(
            validate_workdir(&dir, "nope:/tmp").expect_err("machine prefix must fail locally"),
            format!("Working directory does not exist: {}", dir.join("nope:/tmp").display())
        );
        cleanup(&dir);
    }

    #[test]
    fn shell_command_and_workdir_strings_extract_for_handlers() {
        // Command: present non-empty string only.
        assert_eq!(shell_command_string(&json!({"command": "echo hi"})).as_deref(), Some("echo hi"));
        assert_eq!(shell_command_string(&json!({})), None);
        assert_eq!(shell_command_string(&json!({"command": ""})), None);
        assert_eq!(shell_command_string(&json!({"command": 42})), None);
        assert_eq!(shell_command_string(&json!("not-an-object")), None);

        // Workdir: canonical `workdir` wins, `cwd` is the alias, empty loses.
        assert_eq!(shell_workdir_string(&json!({"workdir": "a", "cwd": "b"})).as_deref(), Some("a"));
        assert_eq!(shell_workdir_string(&json!({"cwd": "b"})).as_deref(), Some("b"));
        assert_eq!(shell_workdir_string(&json!({"workdir": "", "cwd": "b"})).as_deref(), Some("b"));
        assert_eq!(shell_workdir_string(&json!({"workdir": 42, "cwd": "b"})).as_deref(), Some("b"));
        assert_eq!(shell_workdir_string(&json!({})), None);
        assert_eq!(shell_workdir_string(&json!({"command": "echo hi"})), None);

        // Handler-shaped reuse (session/global shell): extract, then validate.
        let dir = temp_root("shell-extract");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");
        let body = json!({"command": "pwd -L", "cwd": "sub"});
        let command = shell_command_string(&body).expect("command present");
        let workdir = shell_workdir_string(&body).expect("cwd alias present");
        assert_eq!(validate_workdir(&dir, &workdir).expect("valid workdir"), dir.join("sub"));
        assert_eq!(command, "pwd -L");

        let bad = json!({"command": "echo hi", "workdir": "missing"});
        let workdir = shell_workdir_string(&bad).expect("workdir present");
        assert_eq!(
            validate_workdir(&dir, &workdir).expect_err("missing workdir must fail"),
            format!("Working directory does not exist: {}", dir.join("missing").display())
        );
        cleanup(&dir);
    }

    #[test]
    fn run_shell_capture_echo_exit_code_stderr_and_cwd() {
        let dir = temp_root("shell-capture");
        std::fs::create_dir_all(dir.join("sub")).expect("create subdir");

        let (out, code) = run_shell_capture("echo hi", &dir).expect("echo hi spawns");
        assert_eq!(code, 0);
        assert_eq!(out, "hi\n");

        // Non-zero exit is Ok carrying its code, with output preserved.
        let (out, code) = run_shell_capture("echo oops; exit 3", &dir).expect("exit 3 spawns");
        assert_eq!(code, 3);
        assert!(out.contains("oops"), "{out}");

        // Stdout and stderr are combined.
        let (out, code) = run_shell_capture("echo out; echo err >&2", &dir).expect("both streams spawn");
        assert_eq!(code, 0);
        assert!(out.contains("out"), "{out}");
        assert!(out.contains("err"), "{out}");

        // cwd honored.
        let sub = std::fs::canonicalize(dir.join("sub")).expect("canonical sub");
        let (out, code) = run_shell_capture("pwd -L", &dir.join("sub")).expect("pwd spawns");
        assert_eq!(code, 0);
        assert!(out.contains(&sub.display().to_string()), "{out}");

        // Spawn failure (nonexistent cwd) is Err, distinct from exit codes.
        assert!(run_shell_capture("echo hi", &dir.join("missing")).is_err());

        cleanup(&dir);
    }

    #[test]
    fn session_shell_virtual_text_matches_upstream_synthetic_shape() {
        // Exit 0 with output: upstream userNotification body, no exit notice.
        assert_eq!(
            session_shell_virtual_text("echo hi", "hi\n", 0),
            "The following shell command was executed by the user:\n\
             <background-result kind=\"shell\" state=\"completed\" command=\"echo hi\">\n\
             hi\n\n</background-result>"
        );
        // Non-zero with output: output + "\n\nExit code: N" notice.
        assert_eq!(
            session_shell_virtual_text("exit 3", "oops\n", 3),
            "The following shell command was executed by the user:\n\
             <background-result kind=\"shell\" state=\"completed\" command=\"exit 3\">\n\
             oops\n\n\nExit code: 3\n</background-result>"
        );
        // Empty output placeholders (upstream `noOutput`).
        let silent_ok = session_shell_virtual_text("true", "", 0);
        assert!(silent_ok.contains("(no output, exit code 0)"), "{silent_ok}");
        assert!(!silent_ok.contains("Exit code:"), "{silent_ok}");
        let silent_fail = session_shell_virtual_text("exit 3", "", 3);
        assert!(silent_fail.contains("(no output)\n\nExit code: 3"), "{silent_fail}");
    }

    const WEBFETCH_FIXTURE_HTML: &str = "<html><head><title>Fixture</title>\
        <style>.x{color:red}STYLESECRET</style>\
        <script>var SCRIPTSECRET=1;</script></head>\
        <body><h1>Hello &amp; welcome</h1>\
        <p>World &#39;quoted&#39; &lt;tag&gt; &quot;dq&quot;</p></body></html>";

    /// Serve `body` once on an ephemeral port (std only) and return its URL.
    fn serve_webfetch_once(status: u16, body: &str) -> String {
        serve_webfetch_once_with_type(status, body, "text/html")
    }

    fn serve_webfetch_once_with_type(status: u16, body: &str, content_type: &str) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind webfetch test server");
        let addr = listener.local_addr().expect("webfetch test server addr");
        let body = body.to_owned();
        let content_type = content_type.to_owned();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            // Consume the request headers before responding.
            let mut request: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        request.extend_from_slice(&chunk[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") || request.len() > 16_384 {
                            break;
                        }
                    }
                }
            }
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                _ => "Status",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        format!("http://{addr}/")
    }

    #[test]
    fn webfetch_text_and_default_markdown_strip_tags_scripts_and_entities() {
        let dir = temp_root("webfetch-text");

        let url = serve_webfetch_once(200, WEBFETCH_FIXTURE_HTML);
        let out = execute("webfetch", &json!({"url": url, "format": "text"}), &dir);
        assert!(out.contains("Hello & welcome"), "{out}");
        assert!(out.contains("World 'quoted' <tag> \"dq\""), "{out}");
        assert!(!out.contains("SCRIPTSECRET"), "{out}");
        assert!(!out.contains("STYLESECRET"), "{out}");
        assert!(!out.contains("<h1>"), "{out}");
        assert!(!out.contains("<p>"), "{out}");
        assert!(!out.contains("&amp;"), "{out}");
        assert!(!out.contains("&#39;"), "{out}");

        // Absent format defaults to markdown, stripped the same crude way.
        let url = serve_webfetch_once(200, WEBFETCH_FIXTURE_HTML);
        let out = execute("webfetch", &json!({"url": url}), &dir);
        assert!(out.contains("Hello & welcome"), "{out}");
        assert!(!out.contains("SCRIPTSECRET"), "{out}");
        assert!(!out.contains("<h1>"), "{out}");

        cleanup(&dir);
    }

    #[test]
    fn webfetch_html_returns_raw_markup() {
        let dir = temp_root("webfetch-html");
        let url = serve_webfetch_once(200, WEBFETCH_FIXTURE_HTML);
        let out = execute("webfetch", &json!({"url": url, "format": "html", "timeout": 5}), &dir);
        assert!(out.contains("<h1>Hello &amp; welcome</h1>"), "{out}");
        assert!(out.contains("<script>"), "{out}");
        assert!(out.contains("SCRIPTSECRET"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn webfetch_rejects_image_and_non_text_content_types() {
        let dir = temp_root("webfetch-types");

        let url = serve_webfetch_once_with_type(200, "png", "image/png");
        let out = execute("webfetch", &json!({"url": url, "format": "text"}), &dir);
        assert_eq!(out, "Error: Unsupported fetched image content type: image/png");

        let url = serve_webfetch_once_with_type(200, "%PDF", "application/pdf");
        let out = execute("webfetch", &json!({"url": url}), &dir);
        assert_eq!(out, "Error: Unsupported fetched file content type: application/pdf");
        cleanup(&dir);
    }

    #[test]
    fn webfetch_404_is_an_error() {
        let dir = temp_root("webfetch-404");
        let url = serve_webfetch_once(404, "nope");
        let out = execute("webfetch", &json!({"url": url, "format": "text"}), &dir);
        assert!(out.contains("Error"), "{out}");
        assert!(out.contains("404"), "{out}");
        cleanup(&dir);
    }

    #[test]
    fn webfetch_validates_url_and_format_and_def() {
        let dir = temp_root("webfetch-validate");

        assert!(
            execute("webfetch", &json!({}), &dir).contains("url is required"),
            "missing url must be reported"
        );
        assert!(
            execute("webfetch", &json!({"url": "ftp://example.com/x"}), &dir).contains("Error"),
            "non-http(s) url must be reported"
        );
        assert!(
            execute("webfetch", &json!({"url": "http://127.0.0.1/", "format": "pdf"}), &dir).contains("invalid format"),
            "bad format must be reported"
        );
        assert!(
            execute("webfetch", &json!({"url": "http://127.0.0.1/", "timeout": 0}), &dir)
                .contains("timeout must be between 1 and 120 seconds"),
            "zero timeout must be rejected"
        );
        assert!(
            execute("webfetch", &json!({"url": "http://127.0.0.1/", "timeout": 121}), &dir)
                .contains("timeout must be between 1 and 120 seconds"),
            "excessive timeout must be rejected"
        );

        let defs = tool_defs();
        assert!(
            defs.iter().all(|d| d.name != "webfetch"),
            "webfetch is no longer a direct tool; Code Mode offers fetch"
        );
        cleanup(&dir);
    }

    const DDG_FIXTURE_HTML: &str = "<html><body>\
        <div class=\"result results_links web-result \">\
        <h2 class=\"result__title\"><a rel=\"nofollow\" class=\"result__a\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Frust%2Dlang.org%2F&amp;rut=3027b8d3118d\">Rust Programming Language</a></h2>\
        <a class=\"result__snippet\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Frust%2Dlang.org%2F&amp;rut=3027b8d3118d\"><b>Rust</b> is blazingly fast &amp; safe &#39;always&#39;</a>\
        </div>\
        <div class=\"result results_links web-result \">\
        <h2 class=\"result__title\"><a href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust%2Dlang.org%2Fbook%2F%3Fsearch%3Drust%26lang%3Den&amp;rut=abc\" class=\"result__a\">The Rust Book &lt;Guide&gt;</a></h2>\
        </div>\
        <div class=\"result results_links web-result \">\
        <h2 class=\"result__title\"><a rel=\"nofollow\" class=\"result__a\" href=\"https://example.com/direct\">Direct &quot;Link&quot;</a></h2>\
        <a class=\"result__snippet\" href=\"https://example.com/direct\">A <span>direct</span> snippet&nbsp;here</a>\
        </div>\
        </body></html>";

    #[test]
    fn websearch_parse_ddg_html_extracts_title_url_and_snippet() {
        let parsed = parse_ddg_html(DDG_FIXTURE_HTML);
        assert_eq!(
            parsed,
            vec![
                (
                    "Rust Programming Language".to_string(),
                    "https://rust-lang.org/".to_string(),
                    "Rust is blazingly fast & safe 'always'".to_string(),
                ),
                (
                    "The Rust Book <Guide>".to_string(),
                    // `uddg` is decoded after splitting on `&amp;`, so the
                    // encoded `%26`/`%3D` inside it survive as data.
                    "https://doc.rust-lang.org/book/?search=rust&lang=en".to_string(),
                    // No snippet before the next result: not stolen from it.
                    String::new(),
                ),
                (
                    "Direct \"Link\"".to_string(),
                    "https://example.com/direct".to_string(),
                    "A direct snippet here".to_string(),
                ),
            ]
        );
        assert_eq!(parse_ddg_html(""), Vec::<(String, String, String)>::new());
        assert_eq!(
            parse_ddg_html("<html><body>No results</body></html>"),
            Vec::<(String, String, String)>::new()
        );
    }

    #[test]
    fn websearch_percent_encodes_query_and_formats_output() {
        assert_eq!(percent_encode_query_component("rust lang"), "rust+lang");
        assert_eq!(percent_encode_query_component("a&b=c?d+e"), "a%26b%3Dc%3Fd%2Be");
        assert_eq!(percent_encode_query_component("café ~ok-_.x"), "caf%C3%A9+~ok-_.x");

        let results = parse_ddg_html(DDG_FIXTURE_HTML);
        assert_eq!(
            format_websearch_output("rust lang", &results, 2),
            "1. Rust Programming Language\n   https://rust-lang.org/\n   Rust is blazingly fast & safe 'always'\n2. The Rust Book <Guide>\n   https://doc.rust-lang.org/book/?search=rust&lang=en\n   "
        );
        assert_eq!(format_websearch_output("rust lang", &[], 5), "No results for query: rust lang");
        assert_eq!(format_websearch_output("rust lang", &results, 0), "No results for query: rust lang");
    }

    #[test]
    fn websearch_validates_query_and_def() {
        let dir = temp_root("websearch-validate");
        assert!(execute("websearch", &json!({}), &dir).contains("query is required"));
        assert!(execute("websearch", &json!({"query": ""}), &dir).contains("query is required"));
        assert!(execute("websearch", &json!({"query": "   "}), &dir).contains("query is required"));
        assert!(execute("websearch", &json!({"query": 42}), &dir).contains("query is required"));

        let defs = tool_defs();
        let def = defs.iter().find(|d| d.name == "websearch").expect("websearch tool def");
        assert_eq!(def.parameters["required"], json!(["query"]));
        assert_eq!(def.parameters["properties"]["query"]["type"], json!("string"));
        assert!(def.parameters["properties"].get("count").is_none());
        cleanup(&dir);
    }

    #[test]
    fn snapshot_store_dir_lives_outside_the_worktree() {
        let dir = temp_root("snapshot-dir");
        let store = snapshot_store_dir(&dir);
        assert!(!store.starts_with(&dir), "store must not pollute worktree: {}", store.display());
        assert!(store.starts_with(crate::session::global_data_root().join("tool-snapshots")));
        // No store yet: listing is empty, not an error.
        assert_eq!(list_snapshots(&dir), Vec::<(String, PathBuf)>::new());
        cleanup(&dir);
    }

    #[test]
    fn snapshot_before_write_in_dedupes_lists_and_restores() {
        let dir = temp_root("snapshot-in");
        let file = write_fixture(&dir, "src/a.txt", "original\n");

        let hash = snapshot_before_write_in(&dir, &file).expect("existing file snapshots");
        assert_eq!(hash.len(), 16);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{hash}");
        let stored = snapshot_store_dir(&dir).join(&hash);
        assert_eq!(std::fs::read_to_string(&stored).expect("stored bytes"), "original\n");
        // Snapshotting does not modify the source.
        assert_eq!(std::fs::read_to_string(&file).expect("source intact"), "original\n");

        // Identical content (even from another file) dedupes to one entry.
        let twin = write_fixture(&dir, "src/b.txt", "original\n");
        assert_eq!(snapshot_before_write_in(&dir, &twin), Some(hash.clone()));
        assert_eq!(list_snapshots(&dir).len(), 1);

        // Changed content gets its own entry; listing is sorted by hash.
        write_fixture(&dir, "src/a.txt", "changed\n");
        let hash2 = snapshot_before_write_in(&dir, &file).expect("second snapshot");
        assert_ne!(hash2, hash);
        let listed = list_snapshots(&dir);
        assert_eq!(listed.len(), 2);
        let listed_hashes: Vec<&str> = listed.iter().map(|(h, _)| h.as_str()).collect();
        let mut sorted = listed_hashes.clone();
        sorted.sort();
        assert_eq!(listed_hashes, sorted);
        assert!(listed.iter().all(|(_, p)| p.is_file()));

        // Restore overwrites the mutated file with the snapshot bytes,
        // and creates parent directories for a fresh destination.
        restore_snapshot_in(&dir, &hash, &file).expect("restore original");
        assert_eq!(std::fs::read_to_string(&file).expect("restored"), "original\n");
        let fresh = dir.join("new/deep/restored.txt");
        restore_snapshot_in(&dir, &hash2, &fresh).expect("restore to new path");
        assert_eq!(std::fs::read_to_string(&fresh).expect("restored fresh"), "changed\n");

        // Nothing to snapshot: missing file and directory.
        assert_eq!(snapshot_before_write_in(&dir, &dir.join("missing.txt")), None);
        assert_eq!(snapshot_before_write_in(&dir, &dir.join("src")), None);

        // Unknown hash and malformed/traversal hashes are errors, and a
        // failed restore leaves the destination untouched.
        write_fixture(&dir, "src/a.txt", "keep me\n");
        let before = std::fs::read_to_string(&file).expect("seed");
        assert!(restore_snapshot_in(&dir, "0000000000000000", &file).is_err());
        assert_eq!(
            restore_snapshot_in(&dir, "../escape", &file).expect_err("traversal"),
            "Invalid snapshot hash: ../escape"
        );
        assert!(restore_snapshot_in(&dir, "zzzzzzzzzzzzzzzz", &file).is_err());
        assert_eq!(std::fs::read_to_string(&file).expect("untouched"), before);

        cleanup(&dir);
    }

    #[test]
    fn snapshot_empty_and_binary_files_round_trip_byte_exact() {
        let dir = temp_root("snapshot-bytes");

        // Empty file: FNV-1a of no bytes is the offset basis itself.
        let empty = write_fixture(&dir, "empty.txt", "");
        let hash = snapshot_before_write_in(&dir, &empty).expect("empty file snapshots");
        assert_eq!(hash, "cbf29ce484222325");
        let gone = dir.join("gone.txt");
        restore_snapshot_in(&dir, &hash, &gone).expect("restore empty");
        assert_eq!(std::fs::read(&gone).expect("empty restored"), Vec::<u8>::new());

        // Binary content (NUL, invalid UTF-8) is copied byte-exact.
        let bin = dir.join("bin.dat");
        let bytes: &[u8] = b"\x00\xff\xfe binary \x80\n";
        std::fs::write(&bin, bytes).expect("seed binary");
        let bin_hash = snapshot_before_write_in(&dir, &bin).expect("binary snapshots");
        std::fs::write(&bin, b"overwritten").expect("mutate binary");
        restore_snapshot_in(&dir, &bin_hash, &bin).expect("restore binary");
        assert_eq!(std::fs::read(&bin).expect("binary restored"), bytes);

        cleanup(&dir);
    }

    #[test]
    fn snapshot_bare_forms_infer_store_from_markers_and_parent() {
        let dir = temp_root("snapshot-bare");

        // File directly in the root: no markers above the temp dir, so
        // the fallback (the file's own directory) is the store root.
        let top = write_fixture(&dir, "top.txt", "top\n");
        let hash = snapshot_before_write(&top).expect("bare snapshot");
        assert_eq!(list_snapshots(&dir), vec![(hash.clone(), snapshot_store_dir(&dir).join(&hash))]);
        std::fs::write(&top, "mutated\n").expect("mutate");
        let other = dir.join("other.txt");
        restore_snapshot(&hash, &other).expect("bare restore");
        assert_eq!(std::fs::read_to_string(&other).expect("bare restored"), "top\n");

        // A `.git` marker makes the marked root the store even for a
        // nested file (the usual project layout).
        let proj = temp_root("snapshot-bare-proj");
        std::fs::create_dir_all(proj.join(".git")).expect("git marker");
        let nested = write_fixture(&proj, "src/deep/file.txt", "nested\n");
        let nested_hash = snapshot_before_write(&nested).expect("marked snapshot");
        assert_eq!(
            list_snapshots(&proj),
            vec![(nested_hash.clone(), snapshot_store_dir(&proj).join(&nested_hash))]
        );
        std::fs::write(&nested, "changed\n").expect("mutate nested");
        restore_snapshot(&nested_hash, &nested).expect("marked restore");
        assert_eq!(std::fs::read_to_string(&nested).expect("nested restored"), "nested\n");

        cleanup(&proj);
        cleanup(&dir);
    }

    #[test]
    fn execute_write_and_edit_snapshot_before_modify_and_restore() {
        let dir = temp_root("snapshot-execute");
        let file = dir.join("a.txt");

        // `write` creates the file; nothing exists to snapshot yet.
        assert_eq!(
            execute("write", &json!({"filePath": "a.txt", "content": "original\n"}), &dir),
            "Created file successfully: a.txt"
        );
        assert_eq!(list_snapshots(&dir), Vec::<(String, PathBuf)>::new());

        // `edit` snapshots the pre-edit content before modifying it.
        assert_eq!(
            execute(
                "edit",
                &json!({"filePath": "a.txt", "oldString": "original", "newString": "edited"}),
                &dir
            ),
            "Edited a.txt (1 replacement)"
        );
        assert_eq!(std::fs::read_to_string(&file).expect("edited"), "edited\n");
        let listed = list_snapshots(&dir);
        assert_eq!(listed.len(), 1, "edit must snapshot exactly once: {listed:?}");
        let (hash, stored) = &listed[0];
        assert_eq!(stored, &snapshot_store_dir(&dir).join(hash));
        assert!(stored.is_file(), "snapshot exists in store dir");
        assert_eq!(std::fs::read_to_string(stored).expect("stored"), "original\n");

        restore_snapshot_in(&dir, hash, &file).expect("restore original");
        assert_eq!(std::fs::read_to_string(&file).expect("restored"), "original\n");

        // `write` overwriting an existing file snapshots it too.
        assert_eq!(
            execute("write", &json!({"filePath": "a.txt", "content": "edited\n"}), &dir),
            "Wrote file successfully: a.txt"
        );
        assert_eq!(
            execute("write", &json!({"filePath": "a.txt", "content": "overwritten\n"}), &dir),
            "Wrote file successfully: a.txt"
        );
        restore_snapshot_in(&dir, hash, &file).expect("restore original again");
        assert_eq!(std::fs::read_to_string(&file).expect("restored"), "original\n");
        let edited_hash = list_snapshots(&dir)
            .into_iter()
            .find(|(_, p)| std::fs::read_to_string(p).ok().as_deref() == Some("edited\n"))
            .map(|(h, _)| h)
            .expect("write-overwrite snapshot of edited content");
        restore_snapshot_in(&dir, &edited_hash, &file).expect("restore edited");
        assert_eq!(std::fs::read_to_string(&file).expect("restored"), "edited\n");
        cleanup(&dir);
    }

    #[test]
    fn file_diff_lines_prefix_suffix_trim_and_block_order() {
        // Identical (and trailing-newline-only differences) diff empty.
        assert_eq!(file_diff_lines("a\nb\n", "a\nb\n"), Vec::<String>::new());
        assert_eq!(file_diff_lines("", ""), Vec::<String>::new());
        assert_eq!(file_diff_lines("a\n", "a"), Vec::<String>::new());

        // One changed line: common context trimmed, `-` block then `+`.
        assert_eq!(file_diff_lines("a\nb\nc\n", "a\nx\nc\n"), vec!["-b", "+x"]);
        // Pure insertion / deletion.
        assert_eq!(file_diff_lines("a\nc\n", "a\nb\nc\n"), vec!["+b"]);
        assert_eq!(file_diff_lines("a\nb\nc\n", "a\nc\n"), vec!["-b"]);
        // Everything changed.
        assert_eq!(file_diff_lines("a\nb", "c\nd"), vec!["-a", "-b", "+c", "+d"]);
        assert_eq!(file_diff_lines("", "x\ny\n"), vec!["+x", "+y"]);
        assert_eq!(file_diff_lines("x\ny\n", ""), vec!["-x", "-y"]);
        // CRLF line endings compare by line content.
        assert_eq!(file_diff_lines("a\r\nb\r\n", "a\r\nc\r\n"), vec!["-b", "+c"]);
    }

    #[test]
    fn file_diff_lines_caps_at_200() {
        let before: Vec<String> = (0..300).map(|i| format!("x{i}")).collect();
        let after: Vec<String> = (0..300).map(|i| format!("y{i}")).collect();
        let diff = file_diff_lines(&before.join("\n"), &after.join("\n"));
        assert_eq!(diff.len(), 200);
        assert_eq!(diff.first().expect("first"), "-x0");
        // Removals come first, so the truncation lands inside that block.
        assert_eq!(diff.last().expect("last"), "-x199");
    }
}

// --- Snapshot restore wrapper / content lookup ---
//
// Honest limits of the store above: it is content-addressed only. There
// is no filename index and no timestamp/order recorded per entry, so
// "the newest snapshot for file X" cannot be answered from the store
// (identical content from any number of files deduplicates to one
// entry). Session revert therefore uses the recorded tool inputs and
// the staged message boundary primarily; these helpers only restore
// bytes for a hash the caller already recorded, or prove that exact
// bytes were snapshotted at some point.

/// Restore snapshot `hash` from `snapshot_store_dir(cwd)` onto `dest`.
///
/// Thin wrapper delegating to [`restore_snapshot_in`] (which exists, so
/// the bare [`restore_snapshot`] form — store inferred from `dest` —
/// is not used; the caller-supplied `cwd` is authoritative). Errors are
/// propagated unchanged: malformed hash, missing snapshot, or a failed
/// write, with `dest` untouched on failure. Parent directories of
/// `dest` are created.
#[allow(dead_code)]
pub fn apply_snapshot_restore(cwd: &Path, hash: &str, dest: &Path) -> Result<(), String> {
    restore_snapshot_in(cwd, hash, dest)
}

/// Return the snapshot hash for `content` iff bytes with that hash are
/// already present in `snapshot_store_dir(cwd)`; `None` otherwise
/// (including when the store does not exist yet). This is a lookup
/// only: it never writes to or creates the store.
///
/// The hash is the store's FNV-1a name for `content` (see the caveat in
/// the snapshot section above: FNV is a dedup key, not an integrity
/// guarantee, so a planted/colliding entry under that name counts).
/// The store has no filename index, so this cannot answer which file
/// the content came from or whether it is the latest snapshot for a
/// given file — only that these exact bytes were snapshotted sometime.
#[allow(dead_code)]
pub fn snapshot_for_content(cwd: &Path, content: &[u8]) -> Option<String> {
    let hash = fnv1a64_hex(content);
    snapshot_store_dir(cwd).join(&hash).is_file().then_some(hash)
}

#[cfg(test)]
mod snapshot_restore_wrapper_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-tools-r8restore-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_fixture(dir: &Path, rel: &str, content: &str) -> PathBuf {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(&p, content).expect("write fixture");
        p
    }

    #[test]
    fn apply_snapshot_restore_restores_and_creates_parents() {
        let dir = temp_root("apply");
        let file = write_fixture(&dir, "src/a.txt", "original\n");
        let hash = snapshot_before_write_in(&dir, &file).expect("existing file snapshots");

        std::fs::write(&file, "mutated\n").expect("mutate");
        apply_snapshot_restore(&dir, &hash, &file).expect("wrapper restore");
        assert_eq!(std::fs::read_to_string(&file).expect("restored"), "original\n");

        // Fresh destination: parent directories are created.
        let fresh = dir.join("new/deep/restored.txt");
        apply_snapshot_restore(&dir, &hash, &fresh).expect("wrapper restore to new path");
        assert_eq!(std::fs::read_to_string(&fresh).expect("restored fresh"), "original\n");

        cleanup(&dir);
    }

    #[test]
    fn apply_snapshot_restore_errors_leave_dest_untouched() {
        let dir = temp_root("apply-err");
        let file = write_fixture(&dir, "a.txt", "keep me\n");
        let before = std::fs::read_to_string(&file).expect("seed");

        // Well-formed but missing hash.
        assert!(apply_snapshot_restore(&dir, "0000000000000000", &file).is_err());
        // Traversal / malformed hashes keep `restore_snapshot_in`'s error.
        assert_eq!(
            apply_snapshot_restore(&dir, "../escape", &file).expect_err("traversal"),
            "Invalid snapshot hash: ../escape"
        );
        assert!(apply_snapshot_restore(&dir, "zzzzzzzzzzzzzzzz", &file).is_err());
        assert_eq!(std::fs::read_to_string(&file).expect("untouched"), before);

        cleanup(&dir);
    }

    #[test]
    fn snapshot_for_content_hit_miss_and_no_store_creation() {
        let dir = temp_root("for-content");

        // Miss before anything was snapshotted, and lookup alone must
        // not create the store directory.
        assert_eq!(snapshot_for_content(&dir, b"original\n"), None);
        assert!(!snapshot_store_dir(&dir).exists(), "lookup must not create the store");

        let file = write_fixture(&dir, "src/a.txt", "original\n");
        let hash = snapshot_before_write_in(&dir, &file).expect("existing file snapshots");
        assert_eq!(snapshot_for_content(&dir, b"original\n"), Some(hash.clone()));
        // Different bytes (and a trailing-newline difference) miss.
        assert_eq!(snapshot_for_content(&dir, b"changed\n"), None);
        assert_eq!(snapshot_for_content(&dir, b"original"), None);

        // The hash is content-only: the same bytes from another file
        // resolve to the same entry.
        let twin = write_fixture(&dir, "src/b.txt", "original\n");
        assert_eq!(snapshot_before_write_in(&dir, &twin), Some(hash));

        // Empty content hashes to the FNV offset basis.
        let empty = write_fixture(&dir, "empty.txt", "");
        assert_eq!(snapshot_for_content(&dir, b""), None, "empty file not snapshotted yet");
        let empty_hash = snapshot_before_write_in(&dir, &empty).expect("empty file snapshots");
        assert_eq!(empty_hash, "cbf29ce484222325");
        assert_eq!(snapshot_for_content(&dir, b""), Some(empty_hash));

        cleanup(&dir);
    }
}

#[cfg(test)]
mod range_content_type_tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-tools-r10range-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_range_header_single_rfc7233_forms() {
        assert_eq!(parse_range_header("bytes=0-499"), Some((0, Some(499))));
        assert_eq!(parse_range_header("bytes=500-"), Some((500, None)));
        assert_eq!(parse_range_header("bytes=0-0"), Some((0, Some(0))));
        // Unit is case-insensitive; optional whitespace is tolerated.
        assert_eq!(parse_range_header("BYTES=10-20"), Some((10, Some(20))));
        assert_eq!(parse_range_header("  bytes= 10 - 20  "), Some((10, Some(20))));
    }

    #[test]
    fn parse_range_header_rejects_invalid_multi_and_suffix() {
        // Suffix needs the resource length: None here, handled by
        // `resolve_range_header` instead.
        assert_eq!(parse_range_header("bytes=-500"), None);
        assert_eq!(parse_range_header("bytes=-"), None);
        // Single-range only.
        assert_eq!(parse_range_header("bytes=0-100,200-399"), None);
        // end < start, missing dash, wrong unit, non-digits, overflow,
        // a leading `+` (Rust's u64 parser would accept it; RFC DIGIT
        // does not), and non-ASCII digits.
        assert_eq!(parse_range_header("bytes=100-99"), None);
        assert_eq!(parse_range_header("bytes=500"), None);
        assert_eq!(parse_range_header("items=0-10"), None);
        assert_eq!(parse_range_header("bytes=abc-def"), None);
        assert_eq!(parse_range_header("bytes=0-99999999999999999999999"), None);
        assert_eq!(parse_range_header("bytes=+5-10"), None);
        assert_eq!(parse_range_header("bytes=0-١٠"), None);
        assert_eq!(parse_range_header(""), None);
        assert_eq!(parse_range_header("bytes="), None);
    }

    #[test]
    fn resolve_range_header_clamps_suffix_and_unsatisfiable() {
        assert_eq!(resolve_range_header("bytes=0-999", 10), Some((0, 9)));
        assert_eq!(resolve_range_header("bytes=5-", 10), Some((5, 9)));
        assert_eq!(resolve_range_header("bytes=-3", 10), Some((7, 9)));
        assert_eq!(resolve_range_header("bytes=-99", 10), Some((0, 9)));
        // Unsatisfiable for the size, and empty resources.
        assert_eq!(resolve_range_header("bytes=10-", 10), None);
        assert_eq!(resolve_range_header("bytes=10-20", 10), None);
        assert_eq!(resolve_range_header("bytes=-0", 10), None);
        assert_eq!(resolve_range_header("bytes=0-1", 0), None);
        assert_eq!(resolve_range_header("bytes=-1", 0), None);
        assert_eq!(resolve_range_header("nonsense", 10), None);
    }

    #[test]
    fn content_type_kind_classifies_media_types() {
        assert_eq!(content_type_kind("text/html"), ContentKind::Html);
        assert_eq!(content_type_kind("text/html; charset=utf-8"), ContentKind::Html);
        assert_eq!(content_type_kind("TEXT/HTML"), ContentKind::Html);
        assert_eq!(content_type_kind("application/xhtml+xml"), ContentKind::Html);
        assert_eq!(content_type_kind("application/json"), ContentKind::Json);
        assert_eq!(content_type_kind("application/json; charset=utf-8"), ContentKind::Json);
        assert_eq!(content_type_kind("application/vnd.api+json"), ContentKind::Json);
        assert_eq!(content_type_kind("text/json"), ContentKind::Json);
        assert_eq!(content_type_kind("text/plain; charset=utf-8"), ContentKind::Text);
        assert_eq!(content_type_kind("text/markdown"), ContentKind::Text);
        assert_eq!(content_type_kind("application/xml"), ContentKind::Text);
        assert_eq!(content_type_kind("application/atom+xml"), ContentKind::Text);
        assert_eq!(content_type_kind("application/pdf"), ContentKind::Binary);
        assert_eq!(content_type_kind("application/octet-stream"), ContentKind::Binary);
        assert_eq!(content_type_kind("image/png"), ContentKind::Binary);
        // Empty / malformed (no `/`) media types are never assumed textual.
        assert_eq!(content_type_kind(""), ContentKind::Binary);
        assert_eq!(content_type_kind("garbage"), ContentKind::Binary);
        assert_eq!(content_type_kind("text"), ContentKind::Binary);

        assert!(ContentKind::Text.is_textual());
        assert!(ContentKind::Json.is_textual());
        assert!(ContentKind::Html.is_textual());
        assert!(!ContentKind::Binary.is_textual());
    }

    #[test]
    fn unsupported_content_type_error_is_typed_and_spares_html() {
        assert_eq!(
            unsupported_content_type_error("application/pdf"),
            Some("UnsupportedContentType: application/pdf".to_string())
        );
        assert_eq!(
            unsupported_content_type_error("image/png; foo=bar"),
            Some("UnsupportedContentType: image/png".to_string())
        );
        assert_eq!(
            unsupported_content_type_error(""),
            Some("UnsupportedContentType: <missing>".to_string())
        );
        // webfetch accepts html (strips it or returns it raw by format).
        assert_eq!(unsupported_content_type_error("text/html; charset=utf-8"), None);
        assert_eq!(unsupported_content_type_error("text/plain"), None);
        assert_eq!(unsupported_content_type_error("application/json"), None);
    }

    #[test]
    fn convert_webfetch_body_dispatches_on_content_type() {
        let html = "<p>Hello &amp; welcome</p>";
        assert_eq!(
            convert_webfetch_body(html, "text", "text/html; charset=utf-8"),
            Ok("Hello & welcome".to_string())
        );
        assert_eq!(convert_webfetch_body(html, "html", "text/html"), Ok(html.to_string()));
        // Non-HTML textual bodies pass through untouched: no tag
        // stripping, entity decoding, or blank-line dropping.
        let json = "{\"a\": \"<tag> &amp;\"}\n";
        assert_eq!(convert_webfetch_body(json, "markdown", "application/json"), Ok(json.to_string()));
        assert_eq!(convert_webfetch_body("a < b\n", "text", "text/plain"), Ok("a < b\n".to_string()));
        // Binary is rejected with the upstream webfetch error string.
        assert_eq!(
            convert_webfetch_body("\u{0}bytes", "text", "application/pdf"),
            Err("Unsupported fetched file content type: application/pdf".to_string())
        );
        assert_eq!(
            convert_webfetch_body("png", "text", "image/png"),
            Err("Unsupported fetched image content type: image/png".to_string())
        );
        // No header: legacy behaviour for header-less servers.
        assert_eq!(convert_webfetch_body(html, "text", ""), Ok("Hello & welcome".to_string()));
        assert_eq!(convert_webfetch_body(html, "html", ""), Ok(html.to_string()));
    }

    #[test]
    fn split_webfetch_content_type_reads_trailer_only() {
        let raw = format!("line1\nline2\n{WEBFETCH_CT_MARKER}text/html; charset=utf-8");
        let (body, ct) = split_webfetch_content_type(&raw);
        assert_eq!(body, "line1\nline2");
        assert_eq!(ct, Some("text/html; charset=utf-8"));

        // No trailer: the whole payload is the body, nothing is chopped.
        let (body, ct) = split_webfetch_content_type("just a body\nwith lines\n");
        assert_eq!(body, "just a body\nwith lines\n");
        assert_eq!(ct, None);

        // Empty content type (curl reports none) splits cleanly too.
        let raw = format!("body\n{WEBFETCH_CT_MARKER}");
        let (body, ct) = split_webfetch_content_type(&raw);
        assert_eq!(body, "body");
        assert_eq!(ct, Some(""));
    }

    #[test]
    fn read_error_message_maps_not_found_to_file_not_found() {
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(read_path_error_message(&not_found, "src", "src"), "File not found: src");
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(read_path_error_message(&denied, "src", "src"), "Unable to read src");
    }

    #[test]
    fn read_deleted_dir_reports_file_not_found() {
        let dir = temp_root("read-deleted-dir");
        std::fs::create_dir_all(dir.join("gone")).expect("create dir");
        std::fs::remove_dir_all(dir.join("gone")).expect("delete dir");
        assert_eq!(execute("read", &json!({"filePath": "gone"}), &dir), "File not found: gone");
        // A path under a never-existing directory reads the same way.
        assert_eq!(
            execute("read", &json!({"filePath": "nope/inner.txt"}), &dir),
            "File not found: nope/inner.txt"
        );
        cleanup(&dir);
    }
}

#[cfg(test)]
mod machine_tool_tests {
    use super::*;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn test_dir(name: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opencode-machine-tool-test-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn seed_paired_machine(name: &str, home: &str, key_byte: u8) {
        crate::routes_misc::seed_machine_record_for_test(name);
        let hello = crate::tunnel_ws::LinkHello {
            protocol: 3,
            os: "linux".to_owned(),
            arch: "x64".to_owned(),
            home: home.to_owned(),
            shell: Some("sh".to_owned()),
            instance: format!("inst-{name}"),
            processes: Vec::new(),
            links: Vec::new(),
            version: Some("0.2.0".to_owned()),
            capabilities: Vec::new(),
        };
        crate::routes_misc::machine_link_accepted(77, name, &hello, [key_byte; 32], "websocket", None);
        crate::tunnel_ws::seed_live_machine_hello_for_test(name, hello);
    }

    #[test]
    fn machine_tool_defs_gated_by_machines_flag() {
        let names = |defs: Vec<ToolDef>| defs.into_iter().map(|d| d.name).collect::<Vec<_>>();
        let machine_names = vec![
            "machine_list".to_string(),
            "machine_copy".to_string(),
            "machine_move".to_string(),
            "machine_forward".to_string(),
            "machine_unforward".to_string(),
        ];
        // The unconditional catalog carries the five tools.
        let all = names(tool_defs());
        for name in &machine_names {
            assert!(all.contains(name), "tool_defs must carry {name}: {all:?}");
        }

        let off = test_dir("flag-off");
        std::fs::write(off.join("opencode.json"), r#"{"experimental":{"machines":false}}"#).expect("write off config");
        let visible_off = names(visible_tool_defs(&off.to_string_lossy()));
        for name in &machine_names {
            assert!(!visible_off.contains(name), "flag off must hide {name}: {visible_off:?}");
        }
        assert!(visible_off.contains(&"shell".to_string()), "{visible_off:?}");

        let on = test_dir("flag-on");
        std::fs::write(on.join("opencode.json"), r#"{"experimental":{"machines":true}}"#).expect("write on config");
        let visible_on = names(visible_tool_defs(&on.to_string_lossy()));
        let offered: Vec<String> = visible_on.iter().filter(|n| machine_names.contains(n)).cloned().collect();
        assert_eq!(
            offered, machine_names,
            "flag on offers the five machine tools in registration order"
        );

        let _ = std::fs::remove_dir_all(&off);
        let _ = std::fs::remove_dir_all(&on);
    }

    #[test]
    fn machine_path_resolution_table() {
        seed_paired_machine("mtgpu1", "/home/worker", 1);
        let cwd = test_dir("paths");
        let abs = |text: &str| resolve_machine_transfer_path(text, &cwd).expect("path resolves");

        let gpu = abs("mtgpu1:/data/a.bin");
        assert_eq!(gpu.env, MachinePathEnv::Machine("mtgpu1".to_string()));
        assert_eq!(gpu.absolute, "/data/a.bin");
        assert_eq!(gpu.resource, "mtgpu1:/data/a.bin");

        let gpu_home = abs("mtgpu1:~/x.bin");
        assert_eq!(gpu_home.absolute, "/home/worker/x.bin");
        assert_eq!(gpu_home.resource, "mtgpu1:/home/worker/x.bin");
        assert_eq!(abs("mtgpu1:~").absolute, "/home/worker");

        let local_abs = abs("/tmp/mt-outside/a.bin");
        assert_eq!(local_abs.env, MachinePathEnv::Local);
        assert_eq!(local_abs.resource, "/tmp/mt-outside/a.bin");
        assert!(!local_abs.internal);

        let local_rel = abs("a.bin");
        assert_eq!(local_rel.absolute, cwd.join("a.bin").to_string_lossy());
        assert_eq!(local_rel.resource, "a.bin");
        assert!(local_rel.internal);

        assert_eq!(abs("local:/srv/a.bin").resource, "/srv/a.bin");
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            let local_home = abs("local:~/a.bin");
            assert_eq!(local_home.absolute, format!("{}/a.bin", home.trim_end_matches('/')));
        }

        // Not-absolute machine-relative text on a known machine.
        let err = resolve_machine_transfer_path("mtgpu1:relative", &cwd).expect_err("relative machine path refused");
        assert!(err.contains("Machine paths are absolute"), "{err}");
        // Unknown machine, rooted and uppercase-typo shapes.
        let err = resolve_machine_transfer_path("zzzunknown9:/a.bin", &cwd).expect_err("unknown machine refused");
        assert!(err.contains("No machine named \"zzzunknown9\""), "{err}");
        let err = resolve_machine_transfer_path("MTGPU1:/a.bin", &cwd).expect_err("uppercase machine refused");
        assert!(err.contains("No machine named \"MTGPU1\""), "{err}");
        // Unknown prefix with relative rest falls back to a plain path.
        let plain = abs("ghost9:relative");
        assert_eq!(plain.env, MachinePathEnv::Local);
        assert_eq!(plain.resource, "ghost9:relative");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn machine_permission_requests_match_upstream_sequence() {
        seed_paired_machine("mtgpu3", "/home/worker", 3);
        let cwd = test_dir("perm-work");
        let outside = test_dir("perm-outside");
        let to = outside.join("b.bin");
        let args = json!({"from": "mtgpu3:/data/a.bin", "to": to.to_string_lossy()});

        let copy = machine_tool_permission_requests("machine_copy", &args, &cwd);
        let shape: Vec<(String, String, String)> = copy
            .iter()
            .map(|r| (r.action.clone(), r.resources.join(" "), r.save.join(" ")))
            .collect();
        assert_eq!(
            shape,
            vec![
                (
                    "external_directory".to_string(),
                    format!("mtgpu3:/data/* {}/*", posix_dirname(&to.to_string_lossy())),
                    format!("mtgpu3:/data/* {}/*", posix_dirname(&to.to_string_lossy()))
                ),
                ("read".to_string(), "mtgpu3:/data/a.bin".to_string(), "mtgpu3:*".to_string()),
                ("edit".to_string(), to.to_string_lossy().into_owned(), "*".to_string()),
            ]
        );

        let moved = machine_tool_permission_requests("machine_move", &args, &cwd);
        assert_eq!(moved.len(), 4, "{moved:?}");
        assert_eq!(moved[3].action, "edit");
        assert_eq!(moved[3].resources, vec!["mtgpu3:/data/a.bin".to_string()]);
        assert_eq!(moved[3].save, vec!["mtgpu3:*".to_string()]);

        // The single-request form is the primary (read) assert.
        let single = tool_permission_request("machine_copy", &args, &cwd);
        assert_eq!(single.action, "read");
        assert_eq!(single.resources, vec!["mtgpu3:/data/a.bin".to_string()]);

        // Forward: one machine_forward assert, resource "{from} {to}".
        let forward_args = json!({"from": {"machine": "mtgpu3", "port": 3000}, "to": {"machine": "mtpro3", "port": 8000}});
        let forward = machine_tool_permission_requests("machine_forward", &forward_args, &cwd);
        assert_eq!(forward.len(), 1, "{forward:?}");
        assert_eq!(forward[0].action, "machine_forward");
        assert_eq!(forward[0].resources, vec!["mtgpu3:3000 mtpro3:8000".to_string()]);
        assert_eq!(forward[0].save, forward[0].resources);

        // Same-machine transfer: validation precedes approval upstream,
        // so no requests derive.
        let same = json!({"from": "mtgpu3:/data/a.bin", "to": "mtgpu3:/data/b.bin"});
        assert!(machine_tool_permission_requests("machine_copy", &same, &cwd).is_empty());

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn machine_transfer_validation_and_forward_schema_errors() {
        seed_paired_machine("mtgpu2", "/home/worker", 2);
        let cwd = test_dir("valid-work");

        let err = execute_machine_tool("machine_copy", &json!({"from": "/tmp/a.bin", "to": "/tmp/b.bin"}), &cwd)
            .await
            .expect_err("both-local refused");
        assert_eq!(err, "At least one path must be on a machine, such as `gpu:~/file`.");

        let err = execute_machine_tool("machine_move", &json!({"from": "mtgpu2:/a.bin", "to": "mtgpu2:/b.bin"}), &cwd)
            .await
            .expect_err("same-machine refused");
        assert!(err.contains("Source and destination must be on different machines"), "{err}");

        for bad in [
            json!({"from": {"machine": "*", "port": 3000}, "to": {"machine": "mtgpu2", "port": 8000}}),
            json!({"from": {"machine": "mtpro2", "port": 3000}, "to": {"machine": "local", "port": 8000}}),
        ] {
            let err = execute_machine_tool("machine_forward", &bad, &cwd)
                .await
                .expect_err("invalid forward machine refused before permission");
            assert!(err.contains(".machine:"), "{err}");
            assert!(machine_tool_permission_requests("machine_forward", &bad, &cwd).is_empty());
        }

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // ---- in-process fake workers (upstream fixture pattern) ----

    type FakeFiles = Arc<Mutex<HashMap<String, Vec<u8>>>>;

    #[derive(Default)]
    struct FakePeerNet {
        receives: HashMap<(String, String), (String, String)>,
        connects: Vec<String>,
    }

    fn fake_reply_ok(req: u64, ty: &str, result: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"type": ty, "req": req, "ok": true, "result": result})).expect("encode reply")
    }

    fn fake_handle(
        machine: &str,
        frame: &Value,
        files: &FakeFiles,
        dirs: &Arc<Mutex<HashSet<String>>>,
        all: &Arc<Mutex<HashMap<String, FakeFiles>>>,
        net: &Arc<Mutex<FakePeerNet>>,
        received: &Arc<Mutex<Vec<String>>>,
    ) -> Option<Vec<u8>> {
        let ty = frame.get("type").and_then(Value::as_str)?.to_string();
        let req = frame.get("req").and_then(Value::as_u64).unwrap_or(0);
        if let Some(rest) = ty.strip_prefix("peer-") {
            received.lock().expect("received lock").push(ty.clone());
            match rest {
                "connect" => net.lock().expect("net lock").connects.push(machine.to_string()),
                "receive" => {
                    let link = frame.get("link").and_then(Value::as_str).unwrap_or_default().to_string();
                    let token = frame.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
                    let path = frame.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
                    net.lock()
                        .expect("net lock")
                        .receives
                        .insert((link, token), (machine.to_string(), path));
                }
                "send" => {
                    let link = frame.get("link").and_then(Value::as_str).unwrap_or_default().to_string();
                    let token = frame.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
                    let path = frame.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
                    let grant = net.lock().expect("net lock").receives.remove(&(link, token));
                    if let Some((to_machine, to_path)) = grant {
                        let bytes = files.lock().expect("files lock").get(&path).cloned().unwrap_or_default();
                        let target_files = all.lock().expect("all lock").get(&to_machine).cloned();
                        if let Some(target_files) = target_files {
                            target_files.lock().expect("files lock").insert(to_path, bytes);
                        }
                    }
                }
                _ => {}
            }
            return Some(serde_json::to_vec(&json!({"type": "peer", "req": req, "ok": true})).expect("encode peer reply"));
        }
        if ty != "fs" {
            return None;
        }
        let call = frame.get("call").and_then(Value::as_str).unwrap_or_default();
        let path = frame.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
        let err = |message: &str| {
            serde_json::to_vec(&json!({"type": "fs", "req": req, "ok": false, "error": {"kind": "not_found", "message": message}}))
                .expect("encode fs error")
        };
        let info = |kind: &str, size: usize| json!({"type": kind, "size": size, "mtimeMs": 0});
        match call {
            "stat" => {
                if dirs.lock().expect("dirs lock").contains(&path) {
                    Some(fake_reply_ok(req, "fs", info("directory", 0)))
                } else if let Some(bytes) = files.lock().expect("files lock").get(&path) {
                    let size = bytes.len();
                    Some(fake_reply_ok(req, "fs", info("file", size)))
                } else {
                    Some(err("no such file"))
                }
            }
            "read" => {
                let Some(bytes) = files.lock().expect("files lock").get(&path).cloned() else {
                    return Some(err("no such file"));
                };
                let (offset, length) = frame
                    .get("range")
                    .map(|range| {
                        (
                            range.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
                            range.get("length").and_then(Value::as_u64).unwrap_or(usize::MAX as u64) as usize,
                        )
                    })
                    .unwrap_or((0, bytes.len()));
                let slice = if offset >= bytes.len() {
                    Vec::new()
                } else {
                    bytes[offset..usize::min(offset.saturating_add(length), bytes.len())].to_vec()
                };
                Some(fake_reply_ok(
                    req,
                    "fs",
                    json!({"info": info("file", bytes.len()), "bytes": crate::pty_ws::base64_encode(&slice)}),
                ))
            }
            "write" | "append" => {
                let bytes = frame
                    .get("bytes")
                    .and_then(Value::as_str)
                    .and_then(crate::pty_ws::base64_decode)
                    .unwrap_or_default();
                let mut guard = files.lock().expect("files lock");
                if call == "append" {
                    guard.entry(path).or_default().extend_from_slice(&bytes);
                } else {
                    guard.insert(path, bytes);
                }
                Some(fake_reply_ok(req, "fs", Value::Null))
            }
            "remove" => {
                files.lock().expect("files lock").remove(&path);
                Some(fake_reply_ok(req, "fs", Value::Null))
            }
            "move" => {
                let from = frame.get("from").and_then(Value::as_str).unwrap_or_default();
                let to = frame.get("to").and_then(Value::as_str).unwrap_or_default().to_string();
                let moved = files.lock().expect("files lock").remove(from);
                if let Some(bytes) = moved {
                    files.lock().expect("files lock").insert(to, bytes);
                }
                Some(fake_reply_ok(req, "fs", Value::Null))
            }
            _ => Some(fake_reply_ok(req, "fs", Value::Null)),
        }
    }

    fn spawn_fake_worker(
        machine: &str,
        all: &Arc<Mutex<HashMap<String, FakeFiles>>>,
        net: &Arc<Mutex<FakePeerNet>>,
    ) -> (FakeFiles, Arc<Mutex<Vec<String>>>) {
        let files: FakeFiles = Arc::new(Mutex::new(HashMap::new()));
        all.lock().expect("all lock").insert(machine.to_string(), files.clone());
        let dirs = Arc::new(Mutex::new(HashSet::from([
            "/".to_string(),
            "/data".to_string(),
            "/srv".to_string(),
        ])));
        let received = Arc::new(Mutex::new(Vec::new()));
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        crate::machine_driver::register_conn(machine, 1, &format!("inst-{machine}"), out_tx);
        let driver = crate::machine_driver::driver_for(machine);
        let (files_c, dirs_c, all_c, net_c, received_c) = (files.clone(), dirs, all.clone(), net.clone(), received.clone());
        let machine_owned = machine.to_string();
        tokio::spawn(async move {
            while let Some(frame_bytes) = out_rx.recv().await {
                let Ok(frame) = serde_json::from_slice::<Value>(&frame_bytes) else {
                    continue;
                };
                if let Some(reply) = fake_handle(&machine_owned, &frame, &files_c, &dirs_c, &all_c, &net_c, &received_c) {
                    driver.deliver_app(&reply);
                }
            }
        });
        (files, received)
    }

    async fn run_machine_tool(name: &str, args: Value, cwd: &Path) -> Result<String, String> {
        tokio::time::timeout(Duration::from_secs(15), execute_machine_tool(name, &args, cwd))
            .await
            .expect("machine tool timed out")
    }

    #[tokio::test]
    async fn relay_copy_machine_to_local_and_local_to_machine() {
        seed_paired_machine("mtrelay1", "/home/worker", 11);
        let net = Arc::new(Mutex::new(FakePeerNet::default()));
        let all = Arc::new(Mutex::new(HashMap::new()));
        let (files, _) = spawn_fake_worker("mtrelay1", &all, &net);
        let payload: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        files
            .lock()
            .expect("files lock")
            .insert("/data/big.bin".to_string(), payload.clone());

        let cwd = test_dir("relay-work");
        let out_dir = test_dir("relay-out");
        let out = out_dir.join("big.bin");
        let text = run_machine_tool(
            "machine_copy",
            json!({"from": "mtrelay1:/data/big.bin", "to": out.to_string_lossy()}),
            &cwd,
        )
        .await
        .expect("relay copy settles");
        assert_eq!(text, format!("Copied mtrelay1:/data/big.bin to {}.", out.to_string_lossy()));
        assert_eq!(tokio::fs::read(&out).await.expect("read relayed output"), payload);
        let leftovers: Vec<String> = std::fs::read_dir(&out_dir)
            .expect("read out dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".opencode-copy-"))
            .collect();
        assert!(leftovers.is_empty(), "temp relay files left: {leftovers:?}");

        // Relay guard: a directory source refuses before any bytes move.
        let err = run_machine_tool("machine_copy", json!({"from": "mtrelay1:/data", "to": out.to_string_lossy()}), &cwd)
            .await
            .expect_err("directory source refused");
        assert_eq!(err, "Source mtrelay1:/data is a directory, not a file.");

        // Local -> machine move removes the local source after the copy.
        let source_local = cwd.join("local.bin");
        std::fs::write(&source_local, b"moved-bytes").expect("write local source");
        let text = run_machine_tool(
            "machine_move",
            json!({"from": source_local.to_string_lossy(), "to": "mtrelay1:/srv/moved.bin"}),
            &cwd,
        )
        .await
        .expect("relay move settles");
        // The local source is inside the session cwd, so its resource
        // is the cwd-relative path (upstream internal rule).
        assert_eq!(text, "Moved local.bin to mtrelay1:/srv/moved.bin.");
        assert!(!source_local.exists(), "move must remove the local source");
        assert_eq!(
            files.lock().expect("files lock").get("/srv/moved.bin").map(Vec::as_slice),
            Some(b"moved-bytes".as_slice())
        );

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[tokio::test]
    async fn direct_peer_copy_and_move_between_fake_workers() {
        seed_paired_machine("mtpeer1", "/home/worker", 21);
        seed_paired_machine("mtpeer2", "/home/worker", 22);
        let net = Arc::new(Mutex::new(FakePeerNet::default()));
        let all = Arc::new(Mutex::new(HashMap::new()));
        let (from_files, from_received) = spawn_fake_worker("mtpeer1", &all, &net);
        let (to_files, _) = spawn_fake_worker("mtpeer2", &all, &net);
        from_files
            .lock()
            .expect("files lock")
            .insert("/data/a.bin".to_string(), b"weights".to_vec());

        let cwd = test_dir("direct-work");
        let text = run_machine_tool(
            "machine_copy",
            json!({"from": "mtpeer1:/data/a.bin", "to": "mtpeer2:/srv/a.bin"}),
            &cwd,
        )
        .await
        .expect("direct copy settles");
        assert_eq!(text, "Copied mtpeer1:/data/a.bin to mtpeer2:/srv/a.bin.");
        assert_eq!(
            to_files.lock().expect("files lock").get("/srv/a.bin").map(Vec::as_slice),
            Some(b"weights".as_slice())
        );
        assert!(
            from_files.lock().expect("files lock").contains_key("/data/a.bin"),
            "copy keeps source"
        );

        let text = run_machine_tool(
            "machine_move",
            json!({"from": "mtpeer1:/data/a.bin", "to": "mtpeer2:/srv/b.bin"}),
            &cwd,
        )
        .await
        .expect("direct move settles");
        assert_eq!(text, "Moved mtpeer1:/data/a.bin to mtpeer2:/srv/b.bin.");
        assert_eq!(
            to_files.lock().expect("files lock").get("/srv/b.bin").map(Vec::as_slice),
            Some(b"weights".as_slice())
        );
        assert!(
            !from_files.lock().expect("files lock").contains_key("/data/a.bin"),
            "move removes source"
        );

        let received = from_received.lock().expect("received lock").clone();
        assert_eq!(
            received.iter().filter(|ty| ty.as_str() == "peer-connect").count(),
            1,
            "one peer link serves both transfers: {received:?}"
        );
        assert!(received.iter().any(|ty| ty == "peer-send"), "{received:?}");

        let _ = std::fs::remove_dir_all(&cwd);
    }
}

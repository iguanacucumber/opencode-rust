//! Model-backed session compaction (manual `POST /compact` and automatic
//! threshold compaction). Keeps the synchronous deterministic fallback in
//! `Engine::compact` for locations without a resolvable model.

use super::*;
use serde_json::{Map, json};

const SUMMARY_TEMPLATE: &str = "You MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.
<template>
## Objective
- [one or two brief sentences describing what the user is trying to accomplish]

## Requirements
- [constraints, preferences, requirements, and scope boundaries stated by the user, or \"(none)\"]

## Decisions
- [decisions already made and why, or \"(none)\"]

## Work State
Break the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.
### Completed
- [goals that have been completed; otherwise \"(none)\"]

### Active
- [goals currently being worked on; otherwise \"(none)\"]

### Blocked
- [anything blocking progress, and why; otherwise \"(none)\"]

## Next Move
1. [ordered list of next actions, or \"(none)\"]

## Relevant Files
List the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write \"(none)\".
- `[file or directory path]`: [brief reason it matters]

## Important Context
- [facts the next agent cannot continue without and cannot easily find on its own, or \"(none)\"]
</template>";

const SUMMARY_RULES: &str = "Rules:
- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.
- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.
- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.
- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.
- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.
- Do not mention the summary process or that context was compacted.";

const NUDGE: &str = "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template.";

const NOTHING_TO_COMPACT: &str = "Nothing to compact yet";

fn build_compaction_prompt(update: bool, legacy: bool, jobs: bool) -> String {
    let shared = [
        format!(
            "Summarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like {}.",
            if jobs { "this session's ID" } else { "the session ID" }
        ),
        SUMMARY_TEMPLATE.to_string(),
        SUMMARY_RULES.to_string(),
        "Do not continue the task or call tools.".to_string(),
        "Return only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary."
            .to_string(),
    ];
    if !update {
        let mut parts = vec![
            "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work."
                .to_string(),
        ];
        parts.extend(shared);
        return parts.join("\n\n");
    }
    let mut parts = vec!["Update the existing checkpoint in the conversation above into one consolidated summary.".to_string()];
    if legacy {
        parts.push("The existing checkpoint was written with an earlier format that recorded far more detail than this one asks for. Rewrite it at the level of detail described below rather than carrying its detail forward. Keep its requirements, decisions, and open questions; they came from earlier conversation with the user.".to_string());
    }
    parts.push("Newer history always takes precedence over the existing checkpoint. Preserve previous information unless newer history clearly contradicts, supersedes, resolves, or makes it stale. If something is no longer relevant to continuing the work, you may remove it.".to_string());
    parts.push("Incorporate newer requirements, decisions, progress, and context. Reconcile Work State and Next Move: move completed work out of Active, remove resolved blockers and answered questions, and preserve unresolved or pending work.".to_string());
    parts.push(format!(
        "Return only the updated Markdown sections. Do not reproduce the {} wrapper tags from the previous checkpoint.",
        if jobs {
            "`<conversation-checkpoint>`, `<summary>`, `<recent-context>`, `<subagents>`, or `<background-work>`"
        } else {
            "`<conversation-checkpoint>`, `<summary>`, or `<recent-context>`"
        }
    ));
    parts.extend(shared);
    parts.join("\n\n")
}

fn summary_headings() -> Vec<&'static str> {
    SUMMARY_TEMPLATE.split('\n').filter(|line| line.starts_with("##")).collect()
}

fn summary_is_filled(text: &str) -> bool {
    let headings = summary_headings();
    text.split('\n').any(|line| headings.contains(&line.trim()))
}

fn token_estimate(text: &str) -> u64 {
    estimate_tokens(text.chars().count() as u64) + 1
}

fn add_usage(total: &mut Value, usage: &Value) {
    let added = token_usage_from_provider(usage);
    if !total.is_object() {
        *total = added;
        return;
    }
    let wrapped_total = json!({"tokens": total});
    let wrapped_added = json!({"tokens": added});
    let sum = |key: &str| token_field(&wrapped_total, key).saturating_add(token_field(&wrapped_added, key));
    *total = json!({
        "input": sum("input"),
        "output": sum("output"),
        "reasoning": sum("reasoning"),
        "cache": {"read": sum("cache.read"), "write": sum("cache.write")},
    });
}

fn compaction_keep_tokens(directory: &str) -> u64 {
    let cfg = crate::config::load(directory);
    let raw = &cfg.raw;
    [
        raw.pointer("/compaction/keep/tokens"),
        raw.pointer("/compaction/keep"),
        raw.pointer("/compaction/preserve_recent_tokens"),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| value.as_u64().or_else(|| value.as_f64().filter(|v| *v >= 0.0).map(|v| v as u64)))
    .unwrap_or(15_000)
}

/// Select the verbatim recent tail kept beside the summary
/// (`splitConversation`). Returns the first kept message id, or `None` when
/// the whole conversation is summarized and no tail is kept.
fn select_keep_id(messages: &[Value], previous: Option<&Value>, keep: u64) -> Result<Option<String>, String> {
    let mut entries: Vec<(String, String, bool)> = Vec::new();
    for message in messages {
        let text = recent_text_for_message(message);
        if text.is_empty() {
            continue;
        }
        let ty = message
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| message.get("role").and_then(Value::as_str))
            .unwrap_or("");
        let is_task_input =
            ty == "user" || (ty == "synthetic" && message.pointer("/metadata/source").and_then(Value::as_str) == Some("automation"));
        let msg_id = message.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        entries.push((msg_id, text, is_task_input));
    }
    if entries.is_empty() {
        return Err(NOTHING_TO_COMPACT.to_string());
    }
    let mut total = 0u64;
    let mut start = entries.len();
    while start > 0 {
        let next = total.saturating_add(token_estimate(&entries[start - 1].1));
        if next > keep {
            break;
        }
        total = next;
        start -= 1;
    }
    if start == 0 {
        let latest_input = entries.iter().rposition(|(_, _, task)| *task);
        if let Some(latest) = latest_input.filter(|index| *index > 0) {
            start = latest;
        } else {
            let previous_kept = previous
                .and_then(|message| message.pointer("/metadata/recent"))
                .and_then(Value::as_str)
                .is_some_and(|recent| !recent.is_empty());
            if !previous_kept {
                start = entries.len();
            }
        }
    }
    Ok(entries.get(start).map(|(message_id, _, _)| message_id.clone()))
}

fn hook_messages(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let content = match message.content.as_ref() {
                Some(Value::Array(parts)) => parts.clone(),
                Some(Value::String(text)) => vec![json!({"type": "text", "text": text})],
                Some(other) => vec![json!({"type": "text", "text": other.to_string()})],
                None => Vec::new(),
            };
            json!({"role": message.role, "content": content})
        })
        .collect()
}

struct HookOutcome {
    result: Option<(String, Value, Value, Option<Value>)>,
}

async fn apply_compaction_hook(
    directory: &str,
    session_id: &str,
    agent: &str,
    model: &ModelInfo,
    system: &mut String,
    messages: &mut Vec<ChatMessage>,
    options: &mut Value,
) -> Result<HookOutcome, String> {
    if !crate::plugin_host::has_active_hook_async(directory, "session", "compaction").await {
        return Ok(HookOutcome { result: None });
    }
    let event = json!({
        "sessionID": session_id,
        "agent": agent,
        "model": {"providerID": model.provider_id, "id": model.model_id},
        "system": if system.is_empty() {
            Vec::<Value>::new()
        } else {
            vec![json!({"type": "text", "text": system})]
        },
        "messages": hook_messages(messages),
        "options": options,
        "tools": {},
    });
    let updated = crate::plugin_host::trigger_hook_async(directory, "session", "compaction", &event).await?;
    if let Some(result) = updated.get("result") {
        if let Some(summary) = result.as_str() {
            return Ok(HookOutcome {
                result: Some((
                    summary.to_string(),
                    result.get("native").cloned().unwrap_or(Value::Null),
                    result.get("metadata").cloned().unwrap_or(Value::Null),
                    result.get("tokens").cloned(),
                )),
            });
        }
        if let Some(summary) = result.get("summary").and_then(Value::as_str) {
            return Ok(HookOutcome {
                result: Some((
                    summary.to_string(),
                    result.get("native").cloned().unwrap_or(Value::Null),
                    result.get("metadata").cloned().unwrap_or(Value::Null),
                    result.get("tokens").cloned(),
                )),
            });
        }
    }
    if let Some(parts) = updated.get("system").and_then(Value::as_array) {
        let joined = parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part.get("text").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n");
        *system = joined;
    }
    if let Some(updated_options) = updated.get("options") {
        *options = updated_options.clone();
    }
    if let Some(updated_messages) = updated.get("messages").and_then(Value::as_array) {
        let mut parsed = Vec::new();
        let mut valid = true;
        for message in updated_messages {
            if let Some(text) = message.as_str() {
                parsed.push(ChatMessage::text("user", text));
                continue;
            }
            match serde_json::from_value::<ChatMessage>(message.clone()) {
                Ok(mut item) => {
                    if let Some(parts) = item.content.as_ref().and_then(Value::as_array) {
                        let joined = parts
                            .iter()
                            .filter_map(|part| part.as_str().or_else(|| part.get("text").and_then(Value::as_str)))
                            .collect::<Vec<_>>()
                            .join("\n");
                        item.content = Some(Value::String(joined));
                    }
                    parsed.push(item);
                }
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid && !parsed.is_empty() {
            *messages = parsed;
        }
    }
    Ok(HookOutcome { result: None })
}

fn apply_options_to_model(model: &ModelInfo, options: &Value) -> ModelInfo {
    let Some(options) = options.as_object() else {
        return model.clone();
    };
    let mut next = model.clone();
    let mut settings = next.settings.as_object().cloned().unwrap_or_default();
    let mut changed = false;
    if let Some(max_tokens) = options.get("maxTokens").filter(|value| value.is_number()) {
        settings.insert("max_tokens".to_string(), max_tokens.clone());
        changed = true;
    }
    if let Some(effort) = options.get("reasoningEffort").and_then(Value::as_str) {
        settings.insert("reasoning_effort".to_string(), json!(effort));
        changed = true;
    }
    if changed {
        *std::sync::Arc::make_mut(&mut next.settings) = Value::Object(settings);
    }
    next
}

fn compaction_model(engine: &Engine, info: &Value, directory: &str) -> Option<(ModelInfo, String, Arc<dyn Provider>)> {
    let agents = crate::config::discover_agents(directory);
    let agent = agents
        .iter()
        .find(|agent| agent.get("id").and_then(Value::as_str) == Some("compaction"));
    if agent.and_then(|agent| agent.get("mode")).and_then(Value::as_str) == Some("none") {
        return None;
    }
    let mut selected: Option<ModelInfo> = None;
    if let Some(model) = agent.and_then(|agent| agent.get("model")) {
        let ref_value = if let Some(text) = model.as_str() {
            let (base, variant) = match text.split_once('#') {
                Some((base, variant)) if !variant.is_empty() => (base, Some(variant)),
                _ => (text, None),
            };
            base.split_once('/')
                .map(|(p, m)| (p.to_string(), m.to_string(), variant.map(str::to_string)))
        } else {
            model.get("providerID").and_then(Value::as_str).and_then(|p| {
                model
                    .get("id")
                    .or_else(|| model.get("model"))
                    .or_else(|| model.get("modelID"))
                    .and_then(Value::as_str)
                    .map(|m| {
                        (
                            p.to_string(),
                            m.to_string(),
                            model
                                .get("variant")
                                .and_then(Value::as_str)
                                .filter(|variant| !variant.is_empty())
                                .map(str::to_string),
                        )
                    })
            })
        };
        if let Some((pid, mid, variant)) = ref_value
            && let Some(base) = engine.registry.model(&pid, &mid)
        {
            selected = Some(match variant {
                Some(variant) => crate::providers::openrouter::with_variant(&base, Some(&variant)),
                None => base,
            });
        }
    }
    if selected.is_none() {
        let info_model = info.get("model");
        let (pid, mid, variant) = if let Some(model) = info_model {
            (
                model.get("providerID").and_then(Value::as_str).unwrap_or("").to_string(),
                model
                    .get("id")
                    .or_else(|| model.get("modelID"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                model
                    .get("variant")
                    .and_then(Value::as_str)
                    .filter(|variant| !variant.is_empty())
                    .map(str::to_string),
            )
        } else {
            let (pid, mid) = engine.default_model_for(directory);
            (pid, mid, None)
        };
        if !pid.is_empty()
            && !mid.is_empty()
            && let Some(base) = engine.registry.model(&pid, &mid)
        {
            selected = Some(match variant {
                Some(variant) => crate::providers::openrouter::with_variant(&base, Some(&variant)),
                None => base,
            });
        }
    }
    let model = selected?;
    if !model.model_type.eq_ignore_ascii_case("chat") {
        return None;
    }
    let provider = engine.registry.get(&model.provider_id)?;
    Some((
        model,
        agent
            .map(|a| a.get("id").and_then(Value::as_str).unwrap_or("compaction"))
            .unwrap_or("compaction")
            .to_string(),
        provider,
    ))
}

fn model_ref_wire(model: &ModelInfo, info: &Value) -> Value {
    let mut model_ref = json!({"id": model.model_id, "providerID": model.provider_id});
    if let Some(variant) = info
        .pointer("/model/variant")
        .and_then(Value::as_str)
        .filter(|variant| !variant.is_empty())
        .filter(|_| {
            info.pointer("/model/providerID").and_then(Value::as_str) == Some(model.provider_id.as_str())
                && info
                    .pointer("/model/id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id == model.model_id || id == model.id)
        })
    {
        model_ref["variant"] = json!(variant);
    }
    model_ref
}

struct CompactionRequestResult {
    text: String,
    usage: Value,
    finish: Option<String>,
    error: Option<String>,
}

const COMPACTION_SUBAGENTS_MAX_IDLE: usize = 10;
const COMPACTION_SUBAGENTS_MAX: usize = 20;
const COMPACTION_SUBAGENT_TITLE_MAX_CHARS: usize = 120;
const COMPACTION_BACKGROUND_MAX: usize = 20;
const COMPACTION_BACKGROUND_COMMAND_MAX_CHARS: usize = 200;

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(value: &str, max: usize) -> String {
    let mut chars = value.chars();
    let collected: Vec<char> = chars.by_ref().collect();
    if collected.len() <= max {
        value.to_string()
    } else {
        let mut out: String = collected[..max.saturating_sub(1)].iter().collect();
        out.push('…');
        out
    }
}

fn compaction_background_entry(job: &crate::job::JobInfo, session_id: &str) -> Option<Value> {
    if job.session_id != session_id {
        return None;
    }
    match &job.spec {
        crate::job::JobSpec::Shell { shell_id, command } => Some(json!({
            "kind": "shell",
            "sessionID": session_id,
            "shellID": shell_id,
            "command": truncate_chars(&collapse_whitespace(command), COMPACTION_BACKGROUND_COMMAND_MAX_CHARS),
        })),
        crate::job::JobSpec::Image { path, model } => Some(json!({
            "kind": "image",
            "sessionID": session_id,
            "path": path,
            "model": model,
        })),
        crate::job::JobSpec::Video { path } => Some(json!({
            "kind": "video",
            "sessionID": session_id,
            "path": path,
        })),
        crate::job::JobSpec::CodeMode => Some(json!({
            "kind": "codemode",
            "sessionID": session_id,
            "jobID": job.id,
        })),
        crate::job::JobSpec::Subagent { .. } => None,
    }
}

impl Engine {
    /// Direct subagents and running background jobs for compaction metadata
    /// (upstream `SessionCompactionSubagents.collect` /
    /// `SessionCompactionBackground.collect`).
    fn compaction_metadata_lists(&self, session_id: &str) -> (Vec<Value>, Vec<Value>) {
        let infos = self.all_session_infos();
        let mut parent_of: HashMap<String, String> = HashMap::new();
        for info in &infos {
            if let (Some(id), Some(parent)) = (info.get("id").and_then(Value::as_str), info.get("parentID").and_then(Value::as_str)) {
                parent_of.insert(id.to_string(), parent.to_string());
            }
        }
        let running_jobs = self
            .jobs_store()
            .map(|store| {
                store.list(
                    &crate::job::JobFilter {
                        status: Some(crate::job::JobStatus::Running),
                        session_id: Some(session_id.to_string()),
                        descendants: true,
                        kind: None,
                    },
                    &|id| parent_of.get(id).cloned(),
                )
            })
            .unwrap_or_default();

        let direct_child = |from: &str| -> Option<String> {
            let mut current = from.to_string();
            let mut seen = std::collections::HashSet::new();
            while current != session_id && seen.insert(current.clone()) {
                let parent = parent_of.get(&current)?.clone();
                if parent == session_id {
                    return Some(current);
                }
                current = parent;
            }
            None
        };
        let mut working: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut delegated: std::collections::HashSet<String> = std::collections::HashSet::new();
        for job in &running_jobs {
            match &job.spec {
                crate::job::JobSpec::Subagent { child_session_id, .. } => {
                    delegated.insert(child_session_id.clone());
                    if let Some(child) = direct_child(child_session_id) {
                        working.insert(child);
                    }
                }
                _ => {
                    if let Some(child) = direct_child(&job.session_id) {
                        working.insert(child);
                    }
                }
            }
        }

        let mut children: Vec<&Value> = infos
            .iter()
            .filter(|info| {
                info.get("parentID").and_then(Value::as_str) == Some(session_id)
                    && !side::is_side_info(info)
                    && !info.pointer("/time/archived").is_some_and(|value| !value.is_null())
            })
            .collect();
        children.sort_by(|a, b| {
            let key = |info: &Value| {
                (
                    info.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0),
                    info.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                )
            };
            key(b).cmp(&key(a))
        });
        let mut subagents: Vec<Value> = Vec::new();
        for child in children {
            let Some(child_id) = child.get("id").and_then(Value::as_str) else {
                continue;
            };
            let automation_run = child_id.starts_with("ses_aut_");
            let codemode_agent = child.pointer("/metadata/codemodeAgent").is_some();
            if (automation_run || codemode_agent) && !delegated.contains(child_id) {
                continue;
            }
            let busy = child
                .pointer("/time/busy")
                .and_then(Value::as_i64)
                .is_some_and(|busy| child.pointer("/time/idle").and_then(Value::as_i64).is_none_or(|idle| busy > idle));
            let status = if working.contains(child_id) || busy { "running" } else { "idle" };
            let mut entry = Map::new();
            entry.insert("id".to_string(), Value::String(child_id.to_string()));
            if let Some(agent) = child.get("agent").and_then(Value::as_str).filter(|value| !value.is_empty()) {
                entry.insert("agent".to_string(), Value::String(agent.to_string()));
            }
            if let Some(title) = child.get("title").and_then(Value::as_str).map(collapse_whitespace) {
                let title = truncate_chars(&title, COMPACTION_SUBAGENT_TITLE_MAX_CHARS);
                if !title.is_empty() {
                    entry.insert("title".to_string(), Value::String(title));
                }
            }
            entry.insert("status".to_string(), Value::String(status.to_string()));
            subagents.push(Value::Object(entry));
        }
        let running: Vec<Value> = subagents
            .iter()
            .filter(|entry| entry.get("status").and_then(Value::as_str) == Some("running"))
            .cloned()
            .collect();
        let idle: Vec<Value> = subagents
            .into_iter()
            .filter(|entry| entry.get("status").and_then(Value::as_str) == Some("idle"))
            .take(COMPACTION_SUBAGENTS_MAX_IDLE)
            .collect();
        let subagents = running.into_iter().chain(idle).take(COMPACTION_SUBAGENTS_MAX).collect();

        let background: Vec<Value> = running_jobs
            .iter()
            .filter_map(|job| compaction_background_entry(job, session_id))
            .take(COMPACTION_BACKGROUND_MAX)
            .collect();
        (subagents, background)
    }

    /// Model-backed compaction used by the HTTP route and automatic
    /// threshold compaction. Falls back to the deterministic local compaction
    /// when the session has no resolvable chat model/provider.
    pub(crate) async fn compact_async(
        &self,
        id: &str,
        reason: &str,
        input_id: Option<&str>,
        delivery: &str,
        allow_running: bool,
    ) -> Result<Value, SessionError> {
        let info = self.find_info(id).ok_or_else(|| SessionError::NotFound(id.to_string()))?;
        self.ensure_info_loaded(id, &info);
        self.migrate_inline_tool_media(id);
        if !allow_running {
            self.ensure_not_running(id)?;
        }
        let info = if info.get("revert").is_some_and(|v| !v.is_null()) {
            self.commit_revert_core(id, &info)?
        } else {
            info
        };
        let directory = session_location_directory(&info).unwrap_or_else(|| self.directory.clone());
        let compaction_id = input_id
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| gen_id("msg"));
        let Some((model, agent_id, provider)) = compaction_model(self, &info, &directory) else {
            return self.compact_with_id(id, Some(&compaction_id));
        };
        if reason == "manual" {
            self.deliver_pending_inbox_id(id, &compaction_id);
        }
        let context = self.context_messages(id);
        let previous = context.first().cloned().filter(is_completed_compaction);
        let previous_legacy = previous
            .as_ref()
            .and_then(|message| message.get("summary").and_then(Value::as_str))
            .is_some_and(|summary| summary.contains("## Additional Context"));
        let keep = compaction_keep_tokens(&directory);
        let split = select_keep_id(&context, previous.as_ref(), keep);
        let keep_id = match split {
            Ok(value) => value,
            Err(error) => return self.publish_compaction_unavailable(id, reason, input_id, delivery, &error),
        };
        let prompt = build_compaction_prompt(previous.is_some(), previous_legacy, true);

        let mut started_data = json!({"sessionID": id, "reason": reason});
        if reason == "manual" {
            started_data["inputID"] = json!(compaction_id);
        }
        self.emit_session_event(id, "session.compaction.started", started_data);

        let mut messages: Vec<ChatMessage> = self
            .to_chat_values(Some(id), context.iter())
            .into_iter()
            .filter(|message| message.role != "system")
            .collect();
        drop(context);
        let mut system = system_prompt(&directory);
        let mut options = json!({});
        let hook_outcome = apply_compaction_hook(&directory, id, &agent_id, &model, &mut system, &mut messages, &mut options)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(target: "plugin_host", error = %error, "session.compaction plugin hook failed");
                HookOutcome { result: None }
            });

        let mut total_usage = token_usage_from_provider(&Value::Null);
        let mut total_cost = 0.0_f64;
        let mut summary = String::new();
        let mut metadata = Value::Null;
        let mut failure: Option<Value> = None;

        if let Some((hook_summary, native, hook_metadata, tokens)) = hook_outcome.result {
            summary = hook_summary;
            if metadata.is_null() && hook_metadata.is_object() {
                metadata = hook_metadata;
            }
            if let Some(tokens) = tokens {
                let (recorded_tokens, cost) = recorded_usage(&model, &json!({"tokens": tokens}));
                total_usage = recorded_tokens.clone();
                total_cost = cost;
                self.record_usage_event(id, "compaction", &recorded_tokens, cost);
            }
            if !native.is_null() {
                if !metadata.is_object() {
                    metadata = json!({});
                }
                metadata["native"] = native;
            }
        } else {
            let request_model = apply_options_to_model(&model, &options);
            let mut request_messages = messages;
            if !system.is_empty() {
                request_messages.insert(0, ChatMessage::text("system", system.clone()));
            }
            let mut last_text = String::new();
            for attempt in 0..2 {
                let mut attempt_messages = if attempt == 0 {
                    std::mem::take(&mut request_messages)
                } else {
                    // Retry path: rebuild the base transcript instead of
                    // retaining/cloning a full media-laden copy across attempts.
                    let mut rebuilt: Vec<ChatMessage> = self
                        .to_chat_values(Some(id), self.context_messages(id).iter())
                        .into_iter()
                        .filter(|message| message.role != "system")
                        .collect();
                    if !system.is_empty() {
                        rebuilt.insert(0, ChatMessage::text("system", system.clone()));
                    }
                    rebuilt
                };
                attempt_messages.push(ChatMessage::text("user", prompt.clone()));
                if attempt == 1 {
                    attempt_messages.push(ChatMessage::text("user", NUDGE));
                }
                let result = self
                    .stream_compaction_request(provider.as_ref(), &request_model, attempt_messages, id)
                    .await;
                if result.usage.is_object() {
                    let (tokens, cost) = recorded_usage(&request_model, &result.usage);
                    add_usage(&mut total_usage, &tokens);
                    total_cost += cost;
                    self.record_usage_event(id, "compaction", &tokens, cost);
                }
                if let Some(error) = result.error {
                    failure = Some(json!({"type": "compaction.failed", "message": error}));
                    break;
                }
                if let Some(finish) = result.finish.as_deref() {
                    if finish == "length" {
                        failure = Some(json!({
                            "type": "compaction.failed",
                            "message": "Compaction summary reached the output token limit"
                        }));
                        break;
                    }
                    if finish == "content-filter" {
                        failure = Some(json!({
                            "type": "provider.content-filter",
                            "message": "Compaction summary was blocked by the provider"
                        }));
                        break;
                    }
                }
                if summary_is_filled(&result.text) {
                    summary = result.text;
                    break;
                }
                last_text = result.text;
                if attempt == 1 {
                    let message = if last_text.trim().is_empty() {
                        "Compaction produced no summary"
                    } else {
                        "Compaction summary did not match the required template"
                    };
                    failure = Some(json!({"type": "compaction.failed", "message": message}));
                }
            }
        }

        if let Some(keep_id) = &keep_id {
            if !metadata.is_object() {
                metadata = json!({});
            }
            metadata["keepID"] = json!(keep_id);
        }

        let now = now_ms();
        if let Some(error) = failure {
            let mut failed_data = json!({
                "sessionID": id,
                "reason": reason,
                "error": error,
                "cost": total_cost,
                "tokens": total_usage,
            });
            if reason == "manual" {
                failed_data["inputID"] = json!(compaction_id);
            }
            self.emit_session_event(id, "session.compaction.failed", failed_data);
            let mut msg = json!({
                "id": compaction_id,
                "sessionID": id,
                "role": "compaction",
                "type": "compaction",
                "status": "failed",
                "reason": reason,
                "error": error,
                "cost": total_cost,
                "tokens": total_usage,
                "time": {"created": now},
            });
            if metadata.is_object() {
                msg["metadata"] = metadata;
            }
            let _ = self.push_message_checked(id, msg.clone());
            if reason == "manual" {
                self.ensure_compaction_inbox(id, &compaction_id, delivery);
            }
            return Ok(msg);
        }

        let (subagents, background) = self.compaction_metadata_lists(id);
        let mut listed = Map::new();
        if !subagents.is_empty() {
            listed.insert("subagents".to_string(), Value::Array(subagents));
        }
        if !background.is_empty() {
            listed.insert("background".to_string(), Value::Array(background));
        }
        if !listed.is_empty() {
            if let Some(existing) = metadata.as_object() {
                for (key, value) in existing {
                    listed.insert(key.clone(), value.clone());
                }
            }
            metadata = Value::Object(listed);
        }

        let model_ref = model_ref_wire(&model, &info);
        let mut msg = json!({
            "id": compaction_id,
            "sessionID": id,
            "role": "compaction",
            "type": "compaction",
            "status": "completed",
            "reason": reason,
            "summary": summary,
            "model": model_ref,
            "cost": total_cost,
            "tokens": total_usage,
            "time": {"created": now},
        });
        if metadata.is_object() {
            msg["metadata"] = metadata;
        }
        self.push_message_checked(id, msg.clone())?;
        let mut ended_data = json!({
            "sessionID": id,
            "reason": reason,
            "model": model_ref,
            "text": summary,
            "cost": total_cost,
            "tokens": total_usage,
        });
        if reason == "manual" {
            ended_data["inputID"] = json!(compaction_id);
        }
        self.emit_session_event(id, "session.compaction.ended", ended_data);
        crate::tool_state::clear(&self.db, id);
        self.emit_session_event(id, "session.compaction", msg.clone());
        if reason == "manual" {
            self.ensure_compaction_inbox(id, &compaction_id, delivery);
        }
        Ok(msg)
    }

    fn publish_compaction_unavailable(
        &self,
        id: &str,
        reason: &str,
        input_id: Option<&str>,
        delivery: &str,
        message: &str,
    ) -> Result<Value, SessionError> {
        let compaction_id = input_id
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| gen_id("msg"));
        let error = json!({"type": "compaction.unavailable", "message": message});
        let mut data = json!({
            "sessionID": id,
            "reason": reason,
            "error": error,
            "cost": 0,
            "tokens": {"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
        });
        if reason == "manual" {
            data["inputID"] = json!(compaction_id);
        }
        self.emit_session_event(id, "session.compaction.failed", data);
        let now = now_ms();
        let msg = json!({
            "id": compaction_id,
            "sessionID": id,
            "role": "compaction",
            "type": "compaction",
            "status": "failed",
            "reason": reason,
            "error": error,
            "cost": 0,
            "tokens": {"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "time": {"created": now},
        });
        let _ = self.push_message_checked(id, msg.clone());
        if reason == "manual" {
            self.ensure_compaction_inbox(id, &compaction_id, delivery);
        }
        Ok(msg)
    }

    async fn stream_compaction_request(
        &self,
        provider: &dyn Provider,
        model: &ModelInfo,
        messages: Vec<ChatMessage>,
        session_id: &str,
    ) -> CompactionRequestResult {
        let mut result = CompactionRequestResult {
            text: String::new(),
            usage: Value::Null,
            finish: None,
            error: None,
        };
        match provider.stream_chat_owned(model, messages, &[], session_id, &[]).await {
            Ok(mut stream) => {
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(StreamEvent::TextDelta(delta)) => {
                            result.text.push_str(&delta);
                            self.emit_session_event(
                                session_id,
                                "session.compaction.delta",
                                json!({"sessionID": session_id, "text": delta}),
                            );
                        }
                        Ok(StreamEvent::Usage(value)) => result.usage = value,
                        Ok(StreamEvent::Done { finish_reason }) => result.finish = finish_reason,
                        Ok(_) => {}
                        Err(error) => {
                            result.error = Some(error.to_string());
                            break;
                        }
                    }
                }
            }
            Err(error) => result.error = Some(error.to_string()),
        }
        if result.error.as_deref().is_some_and(|error| error.contains("unknown finish reason")) {
            result.error = Some("The provider response ended with an unknown finish reason.".to_string());
        }
        result
    }

    pub(super) fn ensure_compaction_inbox(&self, id: &str, compaction_id: &str, delivery: &str) {
        let pending_compaction = self
            .list_inbox(id)
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"));
        if !pending_compaction {
            let delivery = if delivery == "queue" { "queue" } else { "steer" };
            let _ = self.enqueue_with_id_checked_wake(id, compaction_id, "compaction", json!({}), delivery, false);
        }
    }

    /// Automatic compaction threshold check before a model step. Returns
    /// true when a compaction completed.
    pub(crate) async fn maybe_auto_compact(&self, id: &str, model: &ModelInfo) -> bool {
        let Some(limit) = model.limit.as_ref() else {
            return false;
        };
        let context_window = limit
            .get("context")
            .and_then(|value| value.as_f64().or_else(|| value.as_u64().map(|v| v as f64)))
            .filter(|value| *value > 0.0);
        let Some(context_window) = context_window else {
            return false;
        };
        let info = match self.find_info(id) {
            Some(info) => info,
            None => return false,
        };
        let directory = session_location_directory(&info).unwrap_or_else(|| self.directory.clone());
        let (raw, _model) = crate::config::load_shared(&directory);
        let auto = raw.pointer("/compaction/auto").and_then(Value::as_bool).unwrap_or(true);
        if !auto {
            return false;
        }
        let buffer = raw.pointer("/compaction/buffer").and_then(|value| {
            if let Some(number) = value.as_f64().filter(|n| *n >= 0.0) {
                return Some(number);
            }
            let text = value.as_str()?.trim();
            if let Some(percent) = text.strip_suffix('%') {
                return percent.trim().parse::<f64>().ok().map(|p| context_window * (p / 100.0));
            }
            text.parse::<f64>().ok()
        });
        let default_reserve = (context_window * 0.15).max(16_000.0_f64.min(context_window * 0.25));
        let reserve = buffer.unwrap_or(default_reserve);
        let ceiling = (context_window - reserve).max(0.0);
        if ceiling <= 0.0 {
            return false;
        }
        let (last_is_compaction, estimated) = match self.cached_context_token_estimate(id) {
            Some(cached) => cached,
            None => {
                let messages = self.context_messages(id);
                let last_is_compaction = messages
                    .last()
                    .is_some_and(|message| message.get("type").and_then(Value::as_str) == Some("compaction"));
                let estimated = estimate_tokens(messages.iter().map(message_char_estimate).sum());
                (last_is_compaction, estimated)
            }
        };
        if last_is_compaction {
            return false;
        }
        if (estimated as f64) < ceiling {
            return false;
        }
        let result = self.compact_async(id, "auto", None, "steer", true).await;
        matches!(result, Ok(message) if message.get("status").and_then(Value::as_str) == Some("completed"))
    }
}

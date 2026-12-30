//! Mid-conversation tool updates (`experimental.tool_updates`).
//!
//! Ported from upstream `packages/ai/src/tool-updates.ts`, the Anthropic
//! Messages and OpenAI Responses tool-update encodings, and the model
//! compatibility helpers in `packages/core/src/model-resolver.ts`.

use crate::types::{ChatMessage, ModelInfo, ToolDef};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

pub(crate) const MARKER_ROLE: &str = "tool_update";

#[derive(Clone, Debug, Default)]
pub struct ToolChanges {
    pub add: Vec<ToolDef>,
    pub remove: Vec<String>,
}

/// Request-only marker message carrying a `Message.tools` change.
pub fn marker_message(add: Vec<ToolDef>, remove: Vec<String>) -> ChatMessage {
    ChatMessage {
        role: MARKER_ROLE.to_string(),
        content: Some(json!({"add": add, "remove": remove})),
        tool_calls: None,
        tool_call_id: None,
        name: None,
    }
}

pub fn parse_marker(message: &ChatMessage) -> Option<ToolChanges> {
    if !message.role.eq_ignore_ascii_case(MARKER_ROLE) {
        return None;
    }
    let object = message.content.as_ref()?.as_object()?;
    let add = object
        .get("add")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<ToolDef>(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let remove = object
        .get("remove")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    Some(ToolChanges { add, remove })
}

pub fn has_markers(messages: &[ChatMessage]) -> bool {
    messages.iter().any(|message| message.role.eq_ignore_ascii_case(MARKER_ROLE))
}

pub fn tool_names(tools: &[ToolDef]) -> Vec<String> {
    tools.iter().map(|tool| tool.name.clone()).collect()
}

/// Apply one change: removals first, then additions replace a same-named
/// tool in place or append.
pub fn fold_tools(tools: &mut Vec<ToolDef>, add: &[ToolDef], remove: &[String]) {
    // JavaScript `new Map(add.map(...))` keeps first-seen order with
    // last-seen value for duplicate names.
    let mut added: Vec<&ToolDef> = Vec::new();
    for tool in add {
        if let Some(existing) = added.iter_mut().find(|entry| entry.name == tool.name) {
            *existing = tool;
        } else {
            added.push(tool);
        }
    }
    let mut kept: Vec<ToolDef> = Vec::with_capacity(tools.len());
    for tool in tools.drain(..) {
        if remove.iter().any(|name| name == &tool.name) {
            continue;
        }
        if let Some(replacement) = added.iter().find(|candidate| candidate.name == tool.name) {
            kept.push((*replacement).clone());
        } else {
            kept.push(tool);
        }
    }
    let mut names: HashSet<String> = kept.iter().map(|tool| tool.name.clone()).collect();
    for tool in added {
        if names.insert(tool.name.clone()) {
            kept.push(tool.clone());
        }
    }
    *tools = kept;
}

/// Every tool declared by the leading list and any marker, with later
/// same-name definitions replacing earlier ones (OpenAI freeform lookup).
pub fn tools_with_markers(tools: &[ToolDef], messages: &[ChatMessage]) -> Vec<ToolDef> {
    let mut out = tools.to_vec();
    for message in messages {
        if let Some(changes) = parse_marker(message) {
            for tool in changes.add {
                if let Some(existing) = out.iter_mut().find(|candidate| candidate.name == tool.name) {
                    *existing = tool;
                } else {
                    out.push(tool);
                }
            }
        }
    }
    out
}

fn known_tool_update(kind: &str) -> bool {
    matches!(kind, "add" | "remove" | "replace")
}

fn normalized_kinds(value: Option<&Value>) -> Vec<String> {
    let Some(array) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for item in array {
        if let Some(kind) = item.as_str().filter(|kind| known_tool_update(kind))
            && !out.iter().any(|existing| existing == kind)
        {
            out.push(kind.to_string());
        }
    }
    out
}

/// Mid-conversation tool changes the model compatibility accepts in place.
pub fn model_tool_update_kinds(model: &ModelInfo) -> Vec<String> {
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if key.eq_ignore_ascii_case("compatibility")
                && let Some(kinds) = value.get("supportsToolUpdates")
            {
                return normalized_kinds(Some(kinds));
            }
        }
    }
    if let Some(capabilities) = model.capabilities.as_object() {
        if let Some(kinds) = capabilities
            .get("tools")
            .and_then(Value::as_object)
            .and_then(|tools| tools.get("updates"))
        {
            return normalized_kinds(Some(kinds));
        }
        if let Some(value) = capabilities.get("toolUpdates") {
            return normalized_kinds(Some(value));
        }
    }
    Vec::new()
}

/// Clone `model` with the tool-update capability stripped (the flag-off
/// `ModelResolver.withoutToolUpdates` behavior).
pub fn without_tool_updates(model: &ModelInfo) -> ModelInfo {
    let mut out = model.clone();
    if let Some(settings) = out.settings.as_object() {
        let mut settings = settings.clone();
        if let Some(Value::Object(compat)) = settings.get_mut("compatibility") {
            compat.remove("supportsToolUpdates");
        }
        out.settings = Value::Object(settings).into();
    }
    if let Some(capabilities) = out.capabilities.as_object() {
        let mut capabilities = capabilities.clone();
        if let Some(Value::Object(tools)) = capabilities.get_mut("tools") {
            tools.remove("updates");
        }
        capabilities.remove("toolUpdates");
        out.capabilities = Value::Object(capabilities).into();
    }
    out
}

fn system_like(role: &str) -> bool {
    role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") || role.eq_ignore_ascii_case(MARKER_ROLE)
}

/// Approximate upstream `emitsMessage`: whether a message produces a wire
/// turn (empty assistant placeholders and blank user messages do not).
pub fn emits_message(message: &ChatMessage) -> bool {
    if system_like(&message.role) {
        return false;
    }
    let role = message.role.to_ascii_lowercase();
    let non_blank_text = |value: &Value| -> bool {
        match value {
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(parts) => parts.iter().any(|part| {
                part.as_str().is_some_and(|text| !text.trim().is_empty())
                    || part.get("text").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
                    || crate::providers::media_part_data(part).is_some()
            }),
            _ => false,
        }
    };
    match role.as_str() {
        "user" => message.content.as_ref().is_some_and(non_blank_text),
        "tool" | "function" => message.content.as_ref().is_some_and(|value| match value {
            Value::Null => false,
            Value::String(text) => !text.is_empty(),
            Value::Array(parts) => !parts.is_empty(),
            Value::Object(map) => !map.is_empty(),
            _ => true,
        }),
        "assistant" => {
            let text_emits = message.content.as_ref().is_some_and(|content| match content {
                Value::String(text) => !text.trim().is_empty(),
                Value::Array(parts) => parts.iter().any(|part| {
                    if let Some(text) = part.as_str().or_else(|| part.get("text").and_then(Value::as_str)) {
                        !text.trim().is_empty()
                    } else {
                        !part.is_null()
                    }
                }),
                Value::Null => false,
                _ => true,
            });
            let calls_emit = match message.tool_calls.as_ref() {
                None | Some(Value::Null) => false,
                Some(Value::Array(calls)) => !calls.is_empty(),
                Some(_) => true,
            };
            text_emits || calls_emit
        }
        _ => message.content.as_ref().is_some_and(non_blank_text) || message.tool_calls.is_some(),
    }
}

struct Step {
    index: usize,
    native: bool,
    tools: Vec<ToolDef>,
    changes: ToolChanges,
}

/// Plan markers for a protocol whose in-place update encoding covers
/// `supported` kinds and allows them under `placeable`. Markers up to the
/// last non-native one fold into the leading tool list; later effective
/// changes stay as trimmed markers.
pub fn plan(
    messages: &[ChatMessage],
    base_tools: &[ToolDef],
    supported: &[String],
    placeable: impl Fn(&[ChatMessage], usize) -> bool,
) -> (Vec<ToolDef>, Vec<ChatMessage>) {
    let changes: Vec<(usize, ToolChanges)> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| parse_marker(message).map(|changes| (index, changes)))
        .collect();
    if changes.is_empty() {
        return (base_tools.to_vec(), messages.to_vec());
    }
    let first_turn = messages
        .iter()
        .position(|message| !system_like(&message.role))
        .unwrap_or(usize::MAX);
    let mut current_tools = base_tools.to_vec();
    let mut declared: HashSet<String> = current_tools.iter().map(|tool| tool.name.clone()).collect();
    let mut steps: Vec<Step> = Vec::with_capacity(changes.len());
    for (index, change) in changes {
        let added_names: HashSet<&str> = change.add.iter().map(|tool| tool.name.as_str()).collect();
        let removed_names: Vec<String> = current_tools
            .iter()
            .filter(|tool| change.remove.iter().any(|name| name == &tool.name) && !added_names.contains(tool.name.as_str()))
            .map(|tool| tool.name.clone())
            .collect();
        fold_tools(&mut current_tools, &change.add, &change.remove);
        let mut kinds: Vec<&str> = Vec::new();
        if !removed_names.is_empty() {
            kinds.push("remove");
        }
        for tool in &change.add {
            kinds.push(if declared.contains(&tool.name) { "replace" } else { "add" });
        }
        let native = first_turn != usize::MAX
            && index > first_turn
            && kinds.iter().all(|kind| supported.iter().any(|item| item == kind))
            && placeable(messages, index);
        declared.extend(change.add.iter().map(|tool| tool.name.clone()));
        steps.push(Step {
            index,
            native,
            tools: current_tools.clone(),
            changes: ToolChanges {
                add: change.add,
                remove: removed_names,
            },
        });
    }
    let cut = steps.iter().rposition(|step| !step.native);
    let leading = match cut {
        Some(cut) => steps[cut].tools.clone(),
        None => base_tools.to_vec(),
    };
    let mut kept: BTreeMap<usize, ToolChanges> = BTreeMap::new();
    for step in steps.iter().skip(cut.map_or(0, |cut| cut + 1)) {
        kept.insert(step.index, step.changes.clone());
    }
    let mut out = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        if parse_marker(message).is_none() {
            out.push(message.clone());
            continue;
        }
        if let Some(changes) = kept.get(&index) {
            if !changes.add.is_empty() || !changes.remove.is_empty() {
                out.push(marker_message(changes.add.clone(), changes.remove.clone()));
            }
            // A marker's own text, when present, follows the tool change.
            if let Some(text) = message.content.as_ref().and_then(Value::as_str).filter(|text| !text.is_empty()) {
                out.push(ChatMessage::text("system", text));
            }
        } else if let Some(text) = message
            .content
            .as_ref()
            .and_then(|content| content.get("text"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            out.push(ChatMessage::text("system", text));
        }
    }
    (leading, out)
}

/// Fold every marker into the leading tools (protocols without in-place
/// tool updates).
pub fn fold_all(messages: &[ChatMessage], base_tools: &[ToolDef]) -> (Vec<ToolDef>, Vec<ChatMessage>) {
    plan(messages, base_tools, &[], |_, _| false)
}

// --- Anthropic Messages ---

/// Upstream `supportsNativeSystemUpdates`: model-id detection overridden by
/// an explicit `compatibility.supportsSystemUpdates` / capability flag.
pub fn anthropic_supports_native_system_updates(model: &ModelInfo) -> bool {
    if let Some(settings) = model.settings.as_object() {
        for (key, value) in settings {
            if key.eq_ignore_ascii_case("compatibility")
                && let Some(flag) = value.get("supportsSystemUpdates").and_then(Value::as_bool)
            {
                return flag;
            }
        }
    }
    if let Some(capabilities) = model.capabilities.as_object() {
        for key in ["systemUpdates", "system_updates"] {
            if let Some(flag) = capabilities.get(key).and_then(Value::as_bool) {
                return flag;
            }
        }
    }
    let id = format!("{} {}", model.id, model.model_id).to_ascii_lowercase();
    let Some(pos) = id.find("claude") else {
        return false;
    };
    let rest = &id[pos + "claude".len()..];
    let mut numbers: Vec<u32> = Vec::new();
    let mut current = String::new();
    for ch in rest.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            numbers.push(current.parse().unwrap_or(0));
            current.clear();
            if numbers.len() == 2 {
                break;
            }
        }
    }
    if !current.is_empty() && numbers.len() < 2 {
        numbers.push(current.parse().unwrap_or(0));
    }
    let Some(&major) = numbers.first() else {
        return false;
    };
    let minor = numbers.get(1).copied().unwrap_or(0);
    Vue::opus_check(&id, major, minor)
}

struct Vue;
impl Vue {
    fn opus_check(id: &str, major: u32, minor: u32) -> bool {
        if id.contains("opus") && major == 4 {
            return minor >= 8;
        }
        major >= 5
    }
}

fn anthropic_placeable(model: &ModelInfo, messages: &[ChatMessage], index: usize) -> bool {
    if !anthropic_supports_native_system_updates(model) {
        return false;
    }
    let end = messages
        .iter()
        .enumerate()
        .skip(index + 1)
        .find(|(_, message)| message.role.eq_ignore_ascii_case("assistant") && emits_message(message))
        .map(|(at, _)| at)
        .unwrap_or(messages.len());
    messages[..end]
        .iter()
        .rev()
        .find(|message| emits_message(message))
        .is_some_and(|message| message.role.eq_ignore_ascii_case("user") || message.role.eq_ignore_ascii_case("tool"))
}

pub fn plan_anthropic(model: &ModelInfo, messages: &[ChatMessage], base_tools: &[ToolDef]) -> (Vec<ToolDef>, Vec<ChatMessage>) {
    let kinds = model_tool_update_kinds(model);
    plan(messages, base_tools, &kinds, |messages, index| {
        anthropic_placeable(model, messages, index)
    })
}

pub fn anthropic_tool_definition(tool: &ToolDef) -> Value {
    json!({
        "type": "tool_definition",
        "definition": {
            "name": tool.name,
            "description": tool.description,
            "input_schema": tool.parameters,
        }
    })
}

pub fn anthropic_update_blocks(changes: &ToolChanges) -> Vec<Value> {
    let mut blocks: Vec<Value> = changes
        .add
        .iter()
        .map(|tool| json!({"type": "tool_addition", "tool": anthropic_tool_definition(tool)}))
        .collect();
    blocks.extend(
        changes
            .remove
            .iter()
            .map(|name| json!({"type": "tool_removal", "tool": {"type": "tool_reference", "name": name}})),
    );
    blocks
}

/// Release markers held until the next assistant turn (or end of request).
pub fn anthropic_release_held(translated: &mut Vec<Value>, held: &mut Vec<ToolChanges>) -> anyhow::Result<()> {
    if held.is_empty() {
        return Ok(());
    }
    let native = translated
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) != Some("system"))
        .and_then(|message| message.get("role").and_then(Value::as_str))
        .is_some_and(|role| role == "user" || role == "tool");
    if !native {
        return Err(anyhow::anyhow!(
            "Anthropic Messages tool updates must follow a user message or tool result"
        ));
    }
    for changes in held.drain(..) {
        let content = anthropic_update_blocks(&changes);
        if !content.is_empty() {
            translated.push(json!({"role": "system", "content": content}));
        }
    }
    Ok(())
}

// --- OpenAI Responses ---

/// Upstream `declaresInPlace`: models that list `add` and don't opt into
/// automatic context-management compaction receive every leading tool in a
/// leading `additional_tools` developer item.
pub fn responses_declares_in_place(model: &ModelInfo) -> bool {
    if let Some(settings) = model.settings.as_object() {
        for key in ["contextManagement", "context_management"] {
            if settings.get(key).is_some_and(|value| !value.is_null()) {
                return false;
            }
        }
    }
    model_tool_update_kinds(model).iter().any(|kind| kind == "add")
}

pub fn plan_responses(model: &ModelInfo, messages: &[ChatMessage], base_tools: &[ToolDef]) -> (Vec<ToolDef>, Vec<ChatMessage>) {
    let kinds = model_tool_update_kinds(model);
    let declares = responses_declares_in_place(model);
    plan(messages, base_tools, &kinds, |_, _| declares)
}

pub fn responses_incremental_notice(unavailable: &[String]) -> String {
    [
        "Tool update: the tools below are added to the ones you already have. Earlier tools stay available unless marked unavailable, and a tool declared again replaces its earlier definition.".to_string(),
        if unavailable.is_empty() {
            String::new()
        } else {
            format!("Still unavailable: {}.", unavailable.join(", "))
        },
    ]
    .into_iter()
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

pub fn responses_removal_notice(names: &[String]) -> String {
    format!("These tools are no longer available. Do not call them: {}.", names.join(", "))
}

pub fn responses_developer(content: impl Into<String>) -> Value {
    json!({
        "type": "message",
        "role": "developer",
        "content": content.into(),
    })
}

pub fn responses_additional_tools(tools: Vec<Value>) -> Value {
    json!({
        "type": "additional_tools",
        "role": "developer",
        "tools": tools,
    })
}

/// Stateful lowering of kept markers for an OpenAI Responses request.
pub struct ResponsesToolUpdates {
    declared: bool,
    unavailable: Vec<String>,
}

impl ResponsesToolUpdates {
    pub fn new(declared: bool) -> Self {
        Self {
            declared,
            unavailable: Vec::new(),
        }
    }

    pub fn lower(&mut self, changes: &ToolChanges, lower: impl Fn(&ToolDef) -> Value) -> Vec<Value> {
        let added_names: Vec<&str> = changes.add.iter().map(|tool| tool.name.as_str()).collect();
        self.unavailable.retain(|name| !added_names.iter().any(|added| *added == name));
        let mut out = Vec::new();
        if self.declared && !changes.add.is_empty() {
            out.push(responses_developer(responses_incremental_notice(&self.unavailable)));
        }
        if !changes.add.is_empty() {
            out.push(responses_additional_tools(changes.add.iter().map(|tool| lower(tool)).collect()));
        }
        self.declared = self.declared || !changes.add.is_empty();
        for name in &changes.remove {
            if !self.unavailable.iter().any(|existing| existing == name) {
                self.unavailable.push(name.clone());
            }
        }
        if !changes.remove.is_empty() {
            out.push(responses_developer(responses_removal_notice(&changes.remove)));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> ToolDef {
        ToolDef {
            name: name.to_string(),
            description: description.to_string(),
            parameters: json!({"type": "object", "properties": {}}),
            freeform: None,
        }
    }

    fn model_with_updates(kinds: Vec<&str>) -> ModelInfo {
        ModelInfo {
            id: "test".into(),
            model_id: "test".into(),
            provider_id: "test".into(),
            model_type: "chat".into(),
            family: None,
            name: "Test".into(),
            package: None,
            settings: json!({"compatibility": {"supportsToolUpdates": kinds}}).into(),
            headers: Default::default(),
            capabilities: json!({}).into(),
            variants: Vec::new().into(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    #[test]
    fn folds_markers_when_protocol_has_no_updates() {
        let messages = vec![
            ChatMessage::text("system", "sys"),
            ChatMessage::text("user", "hi"),
            marker_message(vec![tool("handoff", "pass it on")], Vec::new()),
        ];
        let (tools, out) = fold_all(&messages, &[tool("read", "read")]);
        assert_eq!(tool_names(&tools), ["read", "handoff"]);
        assert!(!has_markers(&out));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn keeps_effective_marker_after_first_turn() {
        let model = model_with_updates(vec!["add", "remove", "replace"]);
        let messages = vec![
            ChatMessage::text("system", "sys"),
            ChatMessage::text("user", "hi"),
            marker_message(vec![tool("handoff", "pass it on")], Vec::new()),
        ];
        let (tools, out) = plan(
            &messages,
            &[tool("read", "read")],
            &["add".into(), "remove".into(), "replace".into()],
            |_, _| true,
        );
        assert_eq!(tool_names(&tools), ["read"]);
        assert!(has_markers(&out));
        assert_eq!(parse_marker(out.last().unwrap()).unwrap().add[0].name, "handoff");
        let _ = model;
    }

    #[test]
    fn anthropic_detection_matches_claude_versions() {
        let mut model = model_with_updates(Vec::new());
        model.id = "claude-opus-5".into();
        model.model_id = "claude-opus-5".into();
        assert!(anthropic_supports_native_system_updates(&model));
        model.id = "claude-opus-4-8".into();
        model.model_id = "claude-opus-4-8".into();
        assert!(anthropic_supports_native_system_updates(&model));
        model.id = "claude-opus-4-7".into();
        model.model_id = "claude-opus-4-7".into();
        assert!(!anthropic_supports_native_system_updates(&model));
    }

    fn marker_changes(messages: &[ChatMessage]) -> Vec<(Vec<String>, Vec<String>)> {
        messages
            .iter()
            .filter_map(parse_marker)
            .map(|changes| (tool_names(&changes.add), changes.remove))
            .collect()
    }

    fn plan_history(kinds: &[String], messages: &[ChatMessage]) -> (Vec<String>, Vec<(Vec<String>, Vec<String>)>) {
        let (tools, out) = plan(messages, &[tool("read", "read tool"), tool("edit", "edit tool")], kinds, |_, _| {
            true
        });
        (tool_names(&tools), marker_changes(&out))
    }

    #[test]
    fn plan_folds_to_last_unsupported_marker_and_keeps_later_native_ones() {
        let all: Vec<String> = ["add", "remove", "replace"].iter().map(|s| s.to_string()).collect();
        let history = vec![
            ChatMessage::text("user", "One."),
            marker_message(vec![tool("jira", "jira tool")], Vec::new()),
            ChatMessage::text("user", "Two."),
            marker_message(Vec::new(), vec!["edit".into()]),
            ChatMessage::text("user", "Three."),
            marker_message(vec![tool("write", "write tool")], Vec::new()),
            ChatMessage::text("user", "Four."),
            marker_message(vec![tool("read", "read v2")], Vec::new()),
        ];
        let (tools, kept) = plan_history(&all, &history);
        assert_eq!(tools, ["read", "edit"]);
        assert_eq!(
            kept,
            vec![
                (vec!["jira".into()], vec![]),
                (vec![], vec!["edit".into()]),
                (vec!["write".into()], vec![]),
                (vec!["read".into()], vec![]),
            ]
        );
        let (tools, kept) = plan_history(&["add".into(), "replace".into()], &history);
        assert_eq!(tools, ["read", "jira"]);
        assert_eq!(kept, vec![(vec!["write".into()], vec![]), (vec!["read".into()], vec![])]);
        let (tools, kept) = plan_history(&["add".into()], &history[..6]);
        assert_eq!(tools, ["read", "jira"]);
        assert_eq!(kept, vec![(vec!["write".into()], vec![])]);
    }

    #[test]
    fn plan_counts_re_added_or_replaced_tools_as_replacements() {
        let all: Vec<String> = ["add", "remove", "replace"].iter().map(|s| s.to_string()).collect();
        let add_remove: Vec<String> = ["add", "remove"].iter().map(|s| s.to_string()).collect();
        let messages = vec![
            ChatMessage::text("user", "One."),
            marker_message(Vec::new(), vec!["edit".into()]),
            ChatMessage::text("user", "Two."),
            marker_message(vec![tool("edit", "edit tool")], Vec::new()),
        ];
        let (tools, kept) = plan_history(&add_remove, &messages);
        assert_eq!(tools, ["read", "edit"]);
        assert!(kept.is_empty());

        let same_marker = vec![
            ChatMessage::text("user", "One."),
            marker_message(vec![tool("edit", "edit v2")], vec!["edit".into()]),
        ];
        let (_, kept) = plan(
            &same_marker,
            &[tool("read", "read"), tool("edit", "edit")],
            &["replace".into()],
            |_, _| true,
        );
        let kept: Vec<(Vec<String>, Vec<String>)> = kept
            .iter()
            .filter_map(parse_marker)
            .map(|c| (tool_names(&c.add), c.remove))
            .collect();
        assert_eq!(kept, vec![(vec!["edit".into()], vec![])]);
        let (_, out) = plan(
            &same_marker,
            &[tool("read", "read"), tool("edit", "edit")],
            &["remove".into()],
            |_, _| true,
        );
        assert!(!has_markers(&out));
        let _ = all;
    }

    #[test]
    fn plan_drops_unknown_removals_noops_and_pre_conversation_markers() {
        let all: Vec<String> = ["add", "remove", "replace"].iter().map(|s| s.to_string()).collect();
        let messages = vec![
            ChatMessage::text("user", "One."),
            marker_message(Vec::new(), vec!["ghost".into(), "edit".into()]),
            marker_message(Vec::new(), vec!["ghost".into()]),
            marker_message(Vec::new(), Vec::new()),
        ];
        let (tools, out) = plan(&messages, &[tool("read", "read"), tool("edit", "edit")], &all, |_, _| true);
        assert_eq!(tool_names(&tools), ["read", "edit"]);
        assert_eq!(marker_changes(&out), vec![(vec![], vec!["edit".into()])]);
        assert_eq!(out.len(), 2);

        let before = vec![
            marker_message(vec![tool("jira", "jira")], vec!["read".into()]),
            ChatMessage::text("user", "One."),
        ];
        let (tools, out) = plan(&before, &[tool("read", "read"), tool("edit", "edit")], &all, |_, _| true);
        assert_eq!(tool_names(&tools), ["edit", "jira"]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, "user");
    }

    #[test]
    fn anthropic_placeable_rejects_blank_user_before_marker() {
        let all: Vec<String> = ["add", "remove", "replace"].iter().map(|s| s.to_string()).collect();
        let mut model = model_with_updates(Vec::new());
        model.id = "claude-opus-5".into();
        model.model_id = "claude-opus-5".into();
        let messages = vec![
            ChatMessage::text("user", "hi"),
            ChatMessage::text("assistant", "hello"),
            ChatMessage::text("user", "   "),
            marker_message(vec![tool("write", "write")], Vec::new()),
        ];
        let (tools, out) = plan_anthropic(&model, &messages, &[tool("read", "read")]);
        assert_eq!(tool_names(&tools), ["read", "write"]);
        assert!(!has_markers(&out));
        let _ = all;
    }

    #[test]
    fn responses_lowering_matches_upstream_hints_and_removals() {
        let mut model = model_with_updates(vec!["add", "remove", "replace"]);
        model.id = "gpt-6-astra".into();
        model.model_id = "gpt-6-astra".into();
        assert!(responses_declares_in_place(&model));
        let messages = vec![
            ChatMessage::text("user", "One."),
            marker_message(Vec::new(), vec!["edit".into(), "write".into()]),
            ChatMessage::text("user", "Two."),
            marker_message(vec![tool("jira", "jira")], Vec::new()),
            ChatMessage::text("user", "Three."),
            marker_message(vec![tool("edit", "edit tool")], Vec::new()),
        ];
        let (tools, out) = plan_responses(
            &model,
            &messages,
            &[tool("read", "read"), tool("edit", "edit"), tool("write", "write")],
        );
        assert_eq!(tool_names(&tools), ["read", "edit", "write"]);
        let mut state = ResponsesToolUpdates::new(true);
        let lowered: Vec<Value> = out
            .iter()
            .filter_map(parse_marker)
            .flat_map(|changes| state.lower(&changes, |tool| json!(tool.name)))
            .collect();
        let trace: Vec<Value> = lowered
            .iter()
            .map(|item| {
                if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                    json!(item["tools"])
                } else {
                    item["content"].clone()
                }
            })
            .collect();
        assert_eq!(
            trace,
            vec![
                json!("These tools are no longer available. Do not call them: edit, write."),
                json!(responses_incremental_notice(&["edit".into(), "write".into()])),
                json!(["jira"]),
                json!(responses_incremental_notice(&["write".into()])),
                json!(["edit"]),
            ]
        );
    }

    #[test]
    fn responses_leading_layout_omits_top_level_and_handles_no_leading_tools() {
        let mut model = model_with_updates(vec!["add", "remove", "replace"]);
        model.id = "gpt-6-astra".into();
        model.model_id = "gpt-6-astra".into();
        let messages = vec![
            ChatMessage::text("user", "Go."),
            marker_message(vec![tool("jira", "jira")], Vec::new()),
            ChatMessage::text("user", "More."),
            marker_message(vec![tool("write", "write")], Vec::new()),
        ];
        let (tools, out) = plan_responses(&model, &messages, &[]);
        assert!(tools.is_empty());
        let mut state = ResponsesToolUpdates::new(false);
        let lowered: Vec<Value> = out
            .iter()
            .filter_map(parse_marker)
            .flat_map(|changes| state.lower(&changes, |tool| json!(tool.name)))
            .collect();
        assert_eq!(lowered.len(), 3);
        assert_eq!(lowered[0]["type"], "additional_tools");
        assert_eq!(lowered[1]["content"], responses_incremental_notice(&[]));
        assert_eq!(lowered[2]["type"], "additional_tools");
    }

    #[test]
    fn anthropic_builder_emits_native_tool_update_blocks_and_beta() {
        let mut model = model_with_updates(vec!["add", "remove", "replace"]);
        model.id = "claude-opus-5".into();
        model.model_id = "claude-opus-5".into();
        let messages = vec![
            ChatMessage::text("user", "Fix it."),
            ChatMessage::text("assistant", "Done."),
            marker_message(vec![tool("write", "write tool")], vec!["edit".into()]),
            ChatMessage::text("user", "Next."),
        ];
        let body = crate::providers::config_provider::build_anthropic_body(
            &model,
            &messages,
            &[tool("read", "read tool"), tool("edit", "edit tool")],
        )
        .unwrap();
        assert_eq!(body["tools"].as_array().unwrap().len(), 2);
        let out = body["messages"].as_array().unwrap();
        assert_eq!(out.len(), 4);
        assert_eq!(out[3]["role"], "system");
        assert_eq!(out[3]["content"][0]["type"], "tool_addition");
        assert_eq!(
            out[3]["content"][0]["tool"]["definition"],
            json!({
                "name": "write",
                "description": "write tool",
                "input_schema": {"type": "object", "properties": {}}
            })
        );
        assert_eq!(
            out[3]["content"][1],
            json!({"type": "tool_removal", "tool": {"type": "tool_reference", "name": "edit"}})
        );
        let betas = crate::providers::required_anthropic_betas(&body);
        assert!(betas.contains(&"inline-tools-2026-09-15"));

        // Without capability or native system updates, markers fold into top-level tools.
        let mut plain = model_with_updates(Vec::new());
        plain.id = "claude-opus-5".into();
        plain.model_id = "claude-opus-5".into();
        let folded = crate::providers::config_provider::build_anthropic_body(
            &plain,
            &messages,
            &[tool("read", "read tool"), tool("edit", "edit tool")],
        )
        .unwrap();
        assert!(folded["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));
        assert_eq!(folded["tools"].as_array().unwrap().len(), 2);
        let names: Vec<&str> = folded["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["read", "write"]);
    }

    #[test]
    fn responses_builder_uses_additional_tools_and_hints() {
        let mut model = model_with_updates(vec!["add", "remove", "replace"]);
        model.id = "gpt-6-astra".into();
        model.model_id = "gpt-6-astra".into();
        let body = crate::providers::go::build_responses_body(
            &model,
            &[ChatMessage::text("user", "Go.")],
            &[tool("read", "read tool"), tool("edit", "edit tool")],
        )
        .unwrap();
        assert!(body.get("tools").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "additional_tools");
        assert_eq!(input[0]["role"], "developer");
        let names: Vec<&str> = input[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["read", "edit"]);

        let messages = vec![
            ChatMessage::text("user", "One."),
            marker_message(Vec::new(), vec!["edit".into(), "write".into()]),
            ChatMessage::text("user", "Two."),
            marker_message(vec![tool("jira", "jira tool")], Vec::new()),
            ChatMessage::text("user", "Three."),
            marker_message(vec![tool("edit", "edit tool")], Vec::new()),
        ];
        let body = crate::providers::go::build_responses_body(
            &model,
            &messages,
            &[tool("read", "read tool"), tool("edit", "edit tool"), tool("write", "write tool")],
        )
        .unwrap();
        let trace: Vec<Value> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                if item["type"] == "additional_tools" {
                    json!(
                        item["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|t| t["name"].as_str())
                            .collect::<Vec<_>>()
                    )
                } else if item["role"] == "developer" {
                    item["content"].clone()
                } else {
                    item["role"].clone()
                }
            })
            .collect();
        assert_eq!(
            trace,
            vec![
                json!(["read", "edit", "write"]),
                json!("user"),
                json!("These tools are no longer available. Do not call them: edit, write."),
                json!("user"),
                json!(responses_incremental_notice(&["edit".into(), "write".into()])),
                json!(["jira"]),
                json!("user"),
                json!(responses_incremental_notice(&["write".into()])),
                json!(["edit"]),
            ]
        );
    }

    #[test]
    fn responses_builder_without_leading_tools_and_context_management_fold() {
        let mut model = model_with_updates(vec!["add", "remove", "replace"]);
        model.id = "gpt-6-astra".into();
        model.model_id = "gpt-6-astra".into();
        let messages = vec![
            ChatMessage::text("user", "Go."),
            marker_message(vec![tool("jira", "jira")], Vec::new()),
            ChatMessage::text("user", "More."),
            marker_message(vec![tool("write", "write")], Vec::new()),
        ];
        let body = crate::providers::go::build_responses_body(&model, &messages, &[]).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["type"], "additional_tools");
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[3]["role"], "developer");
        assert!(input[3]["content"].as_str().unwrap().starts_with("Tool update:"));
        assert_eq!(input[4]["type"], "additional_tools");

        model.settings = json!({
            "compatibility": {"supportsToolUpdates": ["add", "remove", "replace"]},
            "contextManagement": [{"type": "compaction"}]
        })
        .into();
        let body =
            crate::providers::go::build_responses_body(&model, &messages, &[tool("read", "read tool"), tool("edit", "edit tool")]).unwrap();
        assert_eq!(body["tools"].as_array().unwrap().len(), 4);
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["read", "edit", "jira", "write"]);
        assert!(
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["type"] != "additional_tools")
        );
    }

    #[test]
    fn chat_completions_builder_folds_tool_updates() {
        let model = model_with_updates(vec!["add", "remove", "replace"]);
        let messages = vec![
            ChatMessage::text("user", "Go."),
            marker_message(vec![tool("jira", "jira")], vec!["edit".into()]),
        ];
        let body = crate::providers::config_provider::build_body(&model, &messages, &[tool("read", "read"), tool("edit", "edit")]).unwrap();
        let direct = crate::providers::config_provider::build_body(
            &model,
            &[ChatMessage::text("user", "Go.")],
            &[tool("read", "read"), tool("jira", "jira")],
        )
        .unwrap();
        assert_eq!(body, direct);
    }

    #[test]
    fn responses_context_management_disables_in_place_updates() {
        let mut model = model_with_updates(vec!["add", "remove", "replace"]);
        model.settings = json!({
            "compatibility": {"supportsToolUpdates": ["add", "remove", "replace"]},
            "contextManagement": [{"type": "compaction"}]
        })
        .into();
        assert!(!responses_declares_in_place(&model));
        let messages = vec![
            ChatMessage::text("user", "One."),
            marker_message(vec![tool("write", "write")], Vec::new()),
        ];
        let (tools, out) = plan_responses(&model, &messages, &[tool("read", "read")]);
        assert_eq!(tool_names(&tools), ["read", "write"]);
        assert!(!has_markers(&out));
    }
}

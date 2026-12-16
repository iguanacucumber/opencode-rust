//! Freeform tool metadata and provider wire shapes.
//!
//! Upstream `@opencode/ai` lets a tool declare a `freeform` encoding (text,
//! regex or lark) for its single required string parameter. OpenAI Chat
//! Completions and Responses providers encode such tools as custom tools when
//! the model advertises the format in `capabilities.freeform`; other
//! protocols keep sending the JSON function schema. Calls still decode to
//! the normal `{field: raw}` object input everywhere else, so streaming
//! custom calls are re-encoded into JSON argument fragments.

use crate::types::{ChatMessage, ModelInfo, ToolDef};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FreeformFormat {
    Text,
    Regex(String),
    Lark(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CustomTool {
    pub name: String,
    pub field: String,
    pub description: String,
    pub format: FreeformFormat,
}

pub(crate) type CustomTools = HashMap<String, CustomTool>;

/// Freeform formats advertised by `model`. The public model schema keeps
/// them in `capabilities.freeform`; the AI-internal shape nests them under
/// `capabilities.tools.freeform`. Both are accepted so config and catalog
/// models work with the same provider builders.
pub(crate) fn model_freeform_formats(model: &ModelInfo) -> Vec<String> {
    let Some(caps) = model.capabilities.as_object() else {
        return Vec::new();
    };
    let raw = caps
        .get("tools")
        .and_then(Value::as_object)
        .and_then(|tools| tools.get("freeform"))
        .or_else(|| caps.get("freeform"));
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut formats = Vec::new();
    for item in items {
        if let Some(format) = item.as_str().filter(|format| matches!(*format, "text" | "regex" | "lark"))
            && !formats.iter().any(|existing| existing == format)
        {
            formats.push(format.to_owned());
        }
    }
    formats
}

/// Upstream `ToolDefinition.freeformField`: the tool's `freeform` must name a
/// required string parameter, defaulting to the only property. This port
/// currently supports the single-property shape used by `patch`; tools with
/// other parameters stay JSON tools instead of losing their options line.
fn freeform_field(tool: &ToolDef) -> Option<String> {
    let freeform = tool.freeform.as_ref()?.as_object()?;
    let schema = tool.parameters.as_object()?;
    let properties = schema.get("properties").and_then(Value::as_object)?;
    if properties.len() != 1 {
        return None;
    }
    let (only_name, only_schema) = properties.iter().next()?;
    if only_schema.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    if let Some(named) = freeform.get("field").and_then(Value::as_str)
        && named != only_name
    {
        return None;
    }
    let required = schema.get("required").and_then(Value::as_array)?;
    if !required.iter().any(|value| value.as_str() == Some(only_name.as_str())) {
        return None;
    }
    Some(only_name.clone())
}

pub(crate) fn resolve_custom_tool(model: &ModelInfo, tool: &ToolDef) -> Option<CustomTool> {
    let freeform = tool.freeform.as_ref()?.as_object()?;
    let format_type = freeform.get("type").and_then(Value::as_str)?;
    if !model_freeform_formats(model).iter().any(|accepted| accepted == format_type) {
        return None;
    }
    let field = freeform_field(tool)?;
    let format = match format_type {
        "text" => FreeformFormat::Text,
        "regex" => FreeformFormat::Regex(freeform.get("pattern").and_then(Value::as_str)?.to_owned()),
        "lark" => FreeformFormat::Lark(freeform.get("grammar").and_then(Value::as_str)?.to_owned()),
        _ => return None,
    };
    Some(CustomTool {
        name: tool.name.clone(),
        field,
        description: tool.description.clone(),
        format,
    })
}

pub(crate) fn custom_tools(model: &ModelInfo, tools: &[ToolDef]) -> CustomTools {
    tools
        .iter()
        .filter_map(|tool| resolve_custom_tool(model, tool).map(|custom| (tool.name.clone(), custom)))
        .collect()
}

pub(crate) fn custom_fields(model: &ModelInfo, tools: &[ToolDef]) -> HashMap<String, String> {
    custom_tools(model, tools)
        .into_iter()
        .map(|(name, custom)| (name, custom.field))
        .collect()
}

pub(crate) fn fields_for_customs(customs: &CustomTools) -> HashMap<String, String> {
    customs.iter().map(|(name, custom)| (name.clone(), custom.field.clone())).collect()
}

fn chat_format(format: &FreeformFormat) -> Value {
    match format {
        FreeformFormat::Text => json!({"type": "text"}),
        FreeformFormat::Regex(pattern) => {
            json!({"type": "grammar", "grammar": {"syntax": "regex", "definition": pattern}})
        }
        FreeformFormat::Lark(grammar) => {
            json!({"type": "grammar", "grammar": {"syntax": "lark", "definition": grammar}})
        }
    }
}

fn responses_format(format: &FreeformFormat) -> Value {
    match format {
        FreeformFormat::Text => json!({"type": "text"}),
        FreeformFormat::Regex(pattern) => json!({"type": "grammar", "syntax": "regex", "definition": pattern}),
        FreeformFormat::Lark(grammar) => json!({"type": "grammar", "syntax": "lark", "definition": grammar}),
    }
}

/// OpenAI Chat Completions tool entry: custom tool when resolved, otherwise
/// the existing wrapped function shape.
pub(crate) fn chat_tool(tool: &ToolDef, custom: Option<&CustomTool>) -> Value {
    if let Some(custom) = custom {
        json!({
            "type": "custom",
            "custom": {
                "name": custom.name,
                "description": custom.description,
                "format": chat_format(&custom.format),
            },
        })
    } else {
        json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            },
        })
    }
}

/// OpenAI Responses tool entry: flat custom tool when resolved, otherwise
/// the existing flat function shape.
pub(crate) fn responses_tool(tool: &ToolDef, custom: Option<&CustomTool>) -> Value {
    if let Some(custom) = custom {
        json!({
            "type": "custom",
            "name": custom.name,
            "description": custom.description,
            "format": responses_format(&custom.format),
        })
    } else {
        json!({
            "type": "function",
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        })
    }
}

/// Raw freeform text for a decoded `{field: raw}` tool input. Mirrors
/// upstream `OpenAIFreeform.toRaw` without other parameters: a string value of
/// the field passes through; anything else replays as compact JSON.
pub(crate) fn raw_input(custom: &CustomTool, input: &Value) -> String {
    match input.get(&custom.field).and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned()),
    }
}

fn call_name(call: &Value) -> Option<&str> {
    call.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

fn call_id(call: &Value) -> Option<&str> {
    call.get("call_id")
        .or_else(|| call.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn call_input(call: &Value) -> Value {
    let raw = call
        .get("function")
        .and_then(|function| function.get("arguments"))
        .or_else(|| call.get("arguments"));
    match raw {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone())),
        None | Some(Value::Null) => json!({}),
        Some(other) => other.clone(),
    }
}

pub(crate) fn custom_call_name(call: &Value) -> Option<&str> {
    call_name(call)
}

/// Replay assistant tool calls as custom calls when their tool is declared
/// custom in the current request (upstream Chat `lowerToolCall`).
pub(crate) fn rewrite_chat_tool_calls(messages: &mut [ChatMessage], customs: &CustomTools) {
    if customs.is_empty() {
        return;
    }
    for message in messages {
        if !message.role.eq_ignore_ascii_case("assistant") {
            continue;
        }
        let Some(tool_calls) = message.tool_calls.as_mut() else {
            continue;
        };
        let rewrite_one = |call: &Value| -> Option<Value> {
            let name = call_name(call)?;
            let custom = customs.get(name)?;
            let id = call_id(call)?;
            let input = call_input(call);
            Some(json!({
                "id": id,
                "type": "custom",
                "custom": {
                    "name": name,
                    "input": raw_input(custom, &input),
                },
            }))
        };
        match tool_calls {
            Value::Array(calls) => {
                for call in calls.iter_mut() {
                    if let Some(rewritten) = rewrite_one(call) {
                        *call = rewritten;
                    }
                }
            }
            Value::Object(_) => {
                if let Some(rewritten) = rewrite_one(tool_calls) {
                    *tool_calls = rewritten;
                }
            }
            _ => {}
        }
    }
}

/// JSON fragment for the opening of a streamed custom tool call's decoded
/// object input: `{"field":"` (without trailing quote content).
pub(crate) fn stream_open(field: &str) -> String {
    let key = serde_json::to_string(field).unwrap_or_else(|_| "\"input\"".to_owned());
    format!("{{{}:\"", key)
}

/// Escape raw streamed text as JSON string content (no surrounding quotes).
pub(crate) fn stream_escape(raw: &str) -> String {
    serde_json::to_string(raw)
        .map(|quoted| quoted[1..quoted.len() - 1].to_owned())
        .unwrap_or_default()
}

pub(crate) fn stream_close() -> &'static str {
    "\"}"
}

/// Build a full JSON argument string for a non-streamed custom call input.
pub(crate) fn full_arguments(field: &str, raw: &str) -> String {
    let mut object = Map::new();
    object.insert(field.to_owned(), Value::String(raw.to_owned()));
    Value::Object(object).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(capabilities: Value) -> ModelInfo {
        ModelInfo {
            id: "openai/gpt".into(),
            model_id: "gpt".into(),
            provider_id: "openai".into(),
            model_type: "chat".into(),
            family: None,
            name: "GPT".into(),
            package: None,
            settings: json!({}).into(),
            headers: Default::default(),
            capabilities: capabilities.into(),
            variants: Default::default(),
            cost: None,
            limit: None,
            enabled: true,
            status: None,
        }
    }

    fn patch_tool() -> ToolDef {
        ToolDef {
            name: "patch".into(),
            description: "Patch files".into(),
            parameters: json!({
                "type": "object",
                "properties": {"patchText": {"type": "string"}},
                "required": ["patchText"]
            }),
            freeform: Some(json!({"type": "lark", "grammar": "start: /.*/"})),
        }
    }

    #[test]
    fn resolves_matching_model_formats_and_rejects_absent_or_incompatible() {
        let tool = patch_tool();
        let with = model(json!({"tools": true, "freeform": ["lark"]}));
        let custom = resolve_custom_tool(&with, &tool).expect("lark custom");
        assert_eq!(custom.field, "patchText");
        assert_eq!(custom.format, FreeformFormat::Lark("start: /.*/".into()));
        assert!(resolve_custom_tool(&model(json!({"tools": true})), &tool).is_none());
        assert!(resolve_custom_tool(&model(json!({"tools": true, "freeform": ["text"]})), &tool).is_none());
        // Nested AI-internal capability shape is accepted too.
        let nested = model(json!({"tools": {"freeform": ["lark"]}}));
        assert!(resolve_custom_tool(&nested, &tool).is_some());
        let mut wrong = tool.clone();
        wrong.parameters = json!({
            "type": "object",
            "properties": {"patchText": {"type": "number"}},
            "required": ["patchText"]
        });
        assert!(resolve_custom_tool(&with, &wrong).is_none());
    }

    #[test]
    fn chat_and_responses_tool_wires_use_custom_shape_only_when_resolved() {
        let tool = patch_tool();
        let with = model(json!({"tools": true, "freeform": ["lark"]}));
        let customs = custom_tools(&with, std::slice::from_ref(&tool));
        let custom = customs.get("patch");
        assert_eq!(
            chat_tool(&tool, custom),
            json!({
                "type": "custom",
                "custom": {
                    "name": "patch",
                    "description": "Patch files",
                    "format": {"type": "grammar", "grammar": {"syntax": "lark", "definition": "start: /.*/"}}
                }
            })
        );
        assert_eq!(
            responses_tool(&tool, custom),
            json!({
                "type": "custom",
                "name": "patch",
                "description": "Patch files",
                "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.*/"}
            })
        );
        let plain = chat_tool(&tool, None);
        assert_eq!(plain["type"], json!("function"));
        assert_eq!(plain["function"]["name"], json!("patch"));
        assert_eq!(responses_tool(&tool, None)["type"], json!("function"));
    }

    #[test]
    fn stream_fragments_round_trip_to_json_input() {
        let raw = "*** Begin Patch\nsay \"hi\" \\ 💾\n*** End Patch";
        let chunks = [&raw[..10], &raw[10..]];
        let mut joined = stream_open("patchText");
        for chunk in chunks {
            joined.push_str(&stream_escape(chunk));
        }
        joined.push_str(stream_close());
        let parsed: Value = serde_json::from_str(&joined).expect("valid arguments");
        assert_eq!(parsed, json!({"patchText": raw}));
        assert_eq!(
            serde_json::from_str::<Value>(&full_arguments("patchText", raw)).expect("full args"),
            parsed
        );
    }

    #[test]
    fn replays_assistant_tool_calls_as_custom_when_tool_is_current() {
        let with = model(json!({"tools": true, "freeform": ["lark"]}));
        let customs = custom_tools(&with, &[patch_tool()]);
        let mut messages = vec![ChatMessage {
            role: "assistant".into(),
            content: Some(json!("")),
            tool_calls: Some(json!([{
                "id": "call_1",
                "type": "function",
                "function": {"name": "patch", "arguments": "{\"patchText\":\"*** Begin Patch\\n*** End Patch\"}"}
            }])),
            tool_call_id: None,
            name: None,
        }];
        rewrite_chat_tool_calls(&mut messages, &customs);
        assert_eq!(
            messages[0].tool_calls,
            Some(json!([{
                "id": "call_1",
                "type": "custom",
                "custom": {"name": "patch", "input": "*** Begin Patch\n*** End Patch"}
            }]))
        );
    }
    #[test]
    fn chat_sse_custom_call_streams_json_argument_fragments_and_closes() {
        use crate::types::StreamEvent;
        let first = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"call_1","type":"custom",
            "custom":{"name":"patch","input":"*** Begin Patch\n"}
        }]}}]});
        let second = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"custom":{"input":"*** End Patch\n"}
        }]}}]});
        let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
        let sse = format!("data: {first}\n\ndata: {second}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        let events = crate::providers::parse_sse_text_with_custom(&sse, HashMap::from([("patch".to_string(), "patchText".to_string())]));
        let mut id = String::new();
        let mut name = String::new();
        let mut args = String::new();
        let mut done = None;
        for event in events {
            match event.expect("event parses") {
                StreamEvent::ToolCallDelta {
                    id: event_id,
                    name: event_name,
                    args_delta,
                    ..
                } => {
                    if let Some(event_id) = event_id {
                        id = event_id;
                    }
                    if let Some(event_name) = event_name {
                        name = event_name;
                    }
                    args.push_str(&args_delta);
                }
                StreamEvent::Done { finish_reason } => {
                    if finish_reason.is_some() {
                        done = finish_reason;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(id, "call_1");
        assert_eq!(name, "patch");
        assert_eq!(done.as_deref(), Some("tool_calls"));
        let parsed: Value = serde_json::from_str(&args).expect("custom call closes as JSON arguments");
        assert_eq!(parsed, json!({"patchText":"*** Begin Patch\n*** End Patch\n"}));
    }
}

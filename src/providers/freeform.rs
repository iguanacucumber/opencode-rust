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
pub(crate) struct OptionField {
    pub name: String,
    pub schema: Value,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CustomTool {
    pub name: String,
    pub field: String,
    pub description: String,
    pub format: FreeformFormat,
    pub options: Vec<OptionField>,
    pub options_description: Option<String>,
    pub options_grammar: Option<String>,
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
    let named = freeform.get("field").and_then(Value::as_str);
    if named.is_none() && properties.len() != 1 {
        return None;
    }
    let wanted = named.or_else(|| properties.keys().next().map(|s| s.as_str()))?;
    let property = properties.get(wanted)?;
    if property.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    let required = schema.get("required").and_then(Value::as_array)?;
    if !required.iter().any(|value| value.as_str() == Some(wanted)) {
        return None;
    }
    Some(wanted.to_string())
}

fn value_rule(schema: &Value) -> Option<String> {
    if let Some(items) = schema.get("enum").and_then(Value::as_array) {
        if items.is_empty() {
            return None;
        }
        let values: Vec<String> = items
            .iter()
            .map(|item| serde_json::to_string(item).unwrap_or_else(|_| "null".to_string()))
            .collect();
        return Some(format!("({})", values.join(" | ")));
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("boolean") => Some("(\"true\" | \"false\")".to_string()),
        Some("number") => Some("/-?(?:0|[1-9][0-9]*)(?:\\.[0-9]+)?(?:[eE][+-]?[0-9]+)?/".to_string()),
        Some("string") => Some("/\"(?:[^\"\\\\\\x00-\\x1f]|\\\\[\"\\\\\\/bfnrt]|\\\\u[0-9a-fA-F]{4})*\"/".to_string()),
        Some("integer") => {
            let minimum = schema
                .get("minimum")
                .and_then(Value::as_f64)
                .or_else(|| schema.get("exclusiveMinimum").and_then(Value::as_f64).map(|value| value + 1.0))
                .unwrap_or(f64::NEG_INFINITY);
            if minimum >= 1.0 {
                Some("/[1-9][0-9]*/".to_string())
            } else if minimum >= 0.0 {
                Some("/0|[1-9][0-9]*/".to_string())
            } else {
                Some("/-?(?:0|[1-9][0-9]*)/".to_string())
            }
        }
        _ => None,
    }
}

fn lark_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

fn not_starting_with(prefix: &str) -> String {
    let chars: Vec<char> = prefix.chars().collect();
    let escape_regex = |ch: char| {
        if matches!(
            ch,
            '\\' | '^' | '$' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/'
        ) {
            format!("\\{ch}")
        } else {
            ch.to_string()
        }
    };
    let escape_class = |ch: char| {
        if matches!(ch, '\\' | ']' | '^' | '-' | '/') {
            format!("\\{ch}")
        } else {
            ch.to_string()
        }
    };
    let head = |end: usize| chars[..end].iter().map(|ch| escape_regex(*ch)).collect::<String>();
    let mut alternatives: Vec<String> = Vec::new();
    for (index, ch) in chars.iter().enumerate() {
        alternatives.push(format!("{}[^{}]", head(index), escape_class(*ch)));
    }
    let mut joined = format!("(?:{})[\\s\\S]*", alternatives.join("|"));
    for end in 1..chars.len() {
        joined.push('|');
        joined.push_str(&head(end));
    }
    joined
}

fn line_grammar(fields: &[OptionField], rules: &[String], format: &FreeformFormat) -> String {
    let (body, plain) = match format {
        FreeformFormat::Text => ("ff_body", "ff_plain"),
        _ => ("fb_start", "fb_start"),
    };
    let required = fields.iter().any(|field| field.required);
    let pair_rules: Vec<String> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            format!(
                "{} \" *\" \":\" \" *\" {}",
                lark_string(&serde_json::to_string(&field.name).unwrap_or_else(|_| "\"\"".to_string())),
                rules[index]
            )
        })
        .collect();
    let mut lines = vec![
        format!(
            "start: ff_line {body}{}",
            if required { String::new() } else { format!(" | {plain}") }
        ),
        format!(
            "ff_line: {} \" *\" \"{{{{\" \" *\" ff_pair (\" *\" \",\" \" *\" ff_pair)* \" *\" \"}}}}\" \"\\n\"",
            lark_string("// @options:")
        ),
        format!("ff_pair: {}", pair_rules.join(" | ")),
    ];
    match format {
        FreeformFormat::Text => {
            lines.push("ff_body: /[\\s\\S]+/".to_string());
            lines.push(format!("ff_plain: /{}/", not_starting_with("// @options:")));
        }
        FreeformFormat::Regex(pattern) => {
            let escaped = pattern.replace('/', "\\/");
            lines.push(format!("fb_start: /{escaped}/"));
        }
        FreeformFormat::Lark(grammar) => {
            let renamed = grammar.replacen("start:", "fb_start:", 1);
            lines.push(renamed);
        }
    }
    lines.join("\n")
}

fn describe_options(field: &str, fields: &[OptionField]) -> String {
    let required: Vec<&OptionField> = fields.iter().filter(|field| field.required).collect();
    let example: Vec<&OptionField> = if required.is_empty() {
        vec![
            fields
                .iter()
                .find(|field| field.schema.get("type").and_then(Value::as_str) == Some("boolean"))
                .unwrap_or(&fields[0]),
        ]
    } else {
        required.clone()
    };
    let mut lines = vec![if required.is_empty() {
        format!(
            "To set the parameters below, start with a `// @options:` line holding a JSON object of them, then write `{field}` from the next line. Leave the line out to use the defaults."
        )
    } else {
        format!("Start with a `// @options:` line holding a JSON object of the parameters below, then write `{field}` from the next line.")
    }];
    for item in fields {
        let schema_type = if item.schema.get("enum").and_then(Value::as_array).is_some() {
            let values: Vec<String> = item
                .schema
                .get("enum")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(|value| serde_json::to_string(value).unwrap_or_default()).collect())
                .unwrap_or_default();
            format!("one of {}", values.join(", "))
        } else {
            item.schema.get("type").and_then(Value::as_str).unwrap_or("string").to_string()
        };
        let required_suffix = if item.required { ", required" } else { "" };
        let description = item
            .schema
            .get("description")
            .and_then(Value::as_str)
            .map(|text| format!(": {text}"))
            .unwrap_or_default();
        lines.push(format!(
            "- `{}` ({}{}{}){}",
            item.name, schema_type, required_suffix, "", description
        ));
    }
    lines.push("For example:".to_string());
    let sample = |schema: &Value| -> Value {
        if let Some(first) = schema.get("enum").and_then(Value::as_array).and_then(|items| items.first()) {
            return first.clone();
        }
        match schema.get("type").and_then(Value::as_str) {
            Some("boolean") => json!(true),
            Some("string") => json!("..."),
            Some("integer") | Some("number") => {
                let min = schema.get("minimum").and_then(Value::as_f64).unwrap_or(1.0).max(1.0);
                json!(min as i64)
            }
            _ => json!(null),
        }
    };
    let sample_pairs: Vec<String> = example
        .iter()
        .map(|field| {
            format!(
                "{}: {}",
                serde_json::to_string(&field.name).unwrap_or_default(),
                serde_json::to_string(&sample(&field.schema)).unwrap_or_default()
            )
        })
        .collect();
    lines.push(format!("// @options: {{{}}}", sample_pairs.join(", ")));
    lines.push(format!("<{field}>"));
    lines.join("\n")
}

pub(crate) fn resolve_custom_tool(model: &ModelInfo, tool: &ToolDef) -> Option<CustomTool> {
    let freeform = tool.freeform.as_ref()?.as_object()?;
    let format_type = freeform.get("type").and_then(Value::as_str)?;
    let formats = model_freeform_formats(model);
    if !formats.iter().any(|accepted| accepted == format_type) {
        return None;
    }
    let field = freeform_field(tool)?;
    let format = match format_type {
        "text" => FreeformFormat::Text,
        "regex" => FreeformFormat::Regex(freeform.get("pattern").and_then(Value::as_str)?.to_owned()),
        "lark" => FreeformFormat::Lark(freeform.get("grammar").and_then(Value::as_str)?.to_owned()),
        _ => return None,
    };
    let schema = tool.parameters.as_object()?;
    let properties = schema.get("properties").and_then(Value::as_object)?;
    let required = schema.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
    let options: Vec<OptionField> = properties
        .iter()
        .filter(|(name, _)| name.as_str() != field.as_str())
        .map(|(name, property)| OptionField {
            name: name.clone(),
            schema: property.clone(),
            required: required.iter().any(|value| value.as_str() == Some(name.as_str())),
        })
        .collect();
    let lark = formats.iter().any(|format| format == "lark");
    let (options_description, options_grammar) = if options.is_empty() {
        (None, None)
    } else {
        let rules: Vec<Option<String>> = options.iter().map(|item| value_rule(&item.schema)).collect();
        if rules.iter().any(Option::is_none) || (!lark && format_type != "text") {
            return None;
        }
        let rules: Vec<String> = rules.into_iter().flatten().collect();
        let description = describe_options(&field, &options);
        let grammar = lark.then(|| line_grammar(&options, &rules, &format));
        (Some(description), grammar)
    };
    Some(CustomTool {
        name: tool.name.clone(),
        field,
        description: tool.description.clone(),
        format,
        options,
        options_description,
        options_grammar,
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
fn custom_description(custom: &CustomTool) -> String {
    match &custom.options_description {
        Some(options) => format!("{}\n\n{}", custom.description, options),
        None => custom.description.clone(),
    }
}

fn custom_chat_format(custom: &CustomTool) -> Value {
    if let Some(grammar) = &custom.options_grammar {
        return json!({"type": "grammar", "grammar": {"syntax": "lark", "definition": grammar}});
    }
    chat_format(&custom.format)
}

fn custom_responses_format(custom: &CustomTool) -> Value {
    if let Some(grammar) = &custom.options_grammar {
        return json!({"type": "grammar", "syntax": "lark", "definition": grammar});
    }
    responses_format(&custom.format)
}

pub(crate) fn chat_tool(tool: &ToolDef, custom: Option<&CustomTool>) -> Value {
    if let Some(custom) = custom {
        json!({
            "type": "custom",
            "custom": {
                "name": custom.name,
                "description": custom_description(custom),
                "format": custom_chat_format(custom),
            },
        })
    } else {
        json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "strict": false,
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
            "description": custom_description(custom),
            "format": custom_responses_format(custom),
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
        Some(raw) => {
            if custom.options.is_empty() {
                return raw.to_owned();
            }
            let mut options = Map::new();
            if let Some(object) = input.as_object() {
                for field in &custom.options {
                    if let Some(value) = object.get(&field.name).filter(|value| !value.is_null()) {
                        options.insert(field.name.clone(), value.clone());
                    }
                }
            }
            if options.is_empty() {
                raw.to_owned()
            } else {
                format!("// @options: {}\n{}", Value::Object(options), raw)
            }
        }
        None => serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned()),
    }
}

/// Decode a custom call's raw `// @options: {...}` first line into the tool
/// input object whenever the tool declares a freeform string field.
pub(crate) fn decode_raw_arguments(tool: &ToolDef, input: Value) -> Value {
    let Some(field) = freeform_field(tool) else {
        return input;
    };
    let Some(object) = input.as_object() else {
        return input;
    };
    let Some(raw) = object.get(&field).and_then(Value::as_str) else {
        return input;
    };
    if !raw.starts_with("// @options:") {
        return input;
    }
    let Some((header, body)) = raw.split_once('\n') else {
        return input;
    };
    let options_text = header["// @options:".len()..].trim();
    let Ok(Value::Object(options)) = serde_json::from_str::<Value>(options_text) else {
        return input;
    };
    let mut merged = options;
    for (key, value) in object {
        if key != &field {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged.insert(field, Value::String(body.to_string()));
    Value::Object(merged)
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
pub(crate) fn rewrite_chat_tool_calls_value(tool_calls: &mut Value, customs: &CustomTools) {
    if customs.is_empty() {
        return;
    }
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
        rewrite_chat_tool_calls_value(tool_calls, customs);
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

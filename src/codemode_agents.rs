//! Helpers for Code Mode `codemode_agents` (`agent()`, `agent.start()`, `llm()`).
//!
//! The JavaScript runtime in `codemode.rs` talks to these through host
//! requests; the session engine methods in `session.rs` run the stateless
//! model call and child-session turns. This module owns the JSON Schema
//! output normalization/validation and error classification shared by both.

use serde_json::{Map, Value, json};

#[derive(Debug, Clone)]
pub(crate) struct AgentCallError {
    pub message: String,
    pub limit: bool,
    pub aborted: bool,
}

impl AgentCallError {
    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            limit: false,
            aborted: false,
        }
    }

    pub(crate) fn limit(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            limit: true,
            aborted: false,
        }
    }
}

/// Upstream `CodeModeAgents.CallError.retryable === false`: failures that
/// retrying cannot fix (content filter, output token limit, empty llm reply).
pub(crate) fn is_retryable_message(message: &str) -> bool {
    let withheld = message.starts_with("llm() response from ") && message.contains("was withheld by a content filter");
    let truncated = message.contains("llm() hit the output token limit");
    let empty = message.starts_with("llm() returned an empty response from ");
    !(withheld || truncated || empty)
}

pub(crate) fn is_limit_error(type_hint: Option<&str>, message: &str) -> bool {
    if let Some(kind) = type_hint {
        let lower = kind.to_ascii_lowercase();
        if lower.contains("rate-limit") || lower.contains("rate_limit") || lower.contains("quota") || lower.ends_with("-limit") {
            return true;
        }
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("rate_limit")
        || lower.contains("usage limit")
        || lower.contains("quota")
        || lower.contains("too many requests")
        || lower.contains("429")
}

fn is_valid_type_name(name: &str) -> bool {
    matches!(name, "object" | "array" | "string" | "number" | "integer" | "boolean" | "null")
}

fn walk_schema_definition(schema: &Value) -> Result<(), String> {
    let Some(object) = schema.as_object() else {
        return Err("schema must be a JSON Schema object.".to_string());
    };
    if let Some(ty) = object.get("type") {
        match ty {
            Value::String(name) if is_valid_type_name(name) => {}
            Value::Array(items) if !items.is_empty() && items.iter().all(|item| item.as_str().is_some_and(is_valid_type_name)) => {}
            _ => return Err("schema type is not a valid JSON Schema type.".to_string()),
        }
    }
    if let Some(properties) = object.get("properties") {
        let Some(map) = properties.as_object() else {
            return Err("schema properties must be an object.".to_string());
        };
        for (_, child) in map {
            walk_schema_definition(child)?;
        }
    }
    if let Some(items) = object.get("items") {
        match items {
            Value::Array(list) => {
                for child in list {
                    walk_schema_definition(child)?;
                }
            }
            Value::Object(_) => walk_schema_definition(items)?,
            _ => return Err("schema items must be a schema.".to_string()),
        }
    }
    if let Some(required) = object.get("required") {
        let Some(list) = required.as_array() else {
            return Err("schema required must be an array of strings.".to_string());
        };
        if !list.iter().all(Value::is_string) {
            return Err("schema required must be an array of strings.".to_string());
        }
    }
    if let Some(defs) = object.get("$defs").or_else(|| object.get("definitions")) {
        let Some(map) = defs.as_object() else {
            return Err("schema definitions must be an object.".to_string());
        };
        for (_, child) in map {
            walk_schema_definition(child)?;
        }
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(list) = object.get(key) {
            let Some(list) = list.as_array() else {
                return Err(format!("schema {key} must be an array."));
            };
            for child in list {
                walk_schema_definition(child)?;
            }
        }
    }
    if let Some(enum_values) = object.get("enum")
        && !enum_values.is_array()
    {
        return Err("schema enum must be an array.".to_string());
    }
    Ok(())
}

/// Normalize a script's JSON Schema into the root-object schema sent to the
/// model, wrapping non-object roots as `{value: ...}` (upstream
/// `CodeModeAgents.output`). Returns `(json, wrapped)`.
pub(crate) fn normalize_output_schema(schema: &Value) -> Result<(Value, bool), String> {
    let Some(object) = schema.as_object() else {
        return Err("schema must be a JSON Schema object.".to_string());
    };
    walk_schema_definition(schema)?;
    if object.get("type").and_then(Value::as_str) == Some("object") {
        return Ok((schema.clone(), false));
    }
    let mut wrapper = Map::new();
    for key in ["$schema", "$id", "$defs", "definitions"] {
        if let Some(value) = object.get(key) {
            wrapper.insert(key.to_string(), value.clone());
        }
    }
    wrapper.insert("type".into(), json!("object"));
    let mut properties = Map::new();
    let mut value_schema = Map::new();
    for (key, value) in object {
        if matches!(key.as_str(), "$schema" | "$id" | "$defs" | "definitions") {
            continue;
        }
        value_schema.insert(key.clone(), value.clone());
    }
    properties.insert("value".into(), Value::Object(value_schema));
    wrapper.insert("properties".into(), Value::Object(properties));
    wrapper.insert("required".into(), json!(["value"]));
    wrapper.insert("additionalProperties".into(), json!(false));
    Ok((Value::Object(wrapper), true))
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let Some(pointer) = reference.strip_prefix("#/") else {
        return None;
    };
    let mut current = root;
    for segment in pointer.split('/') {
        let segment = segment.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some() || value.as_f64().is_some_and(|n| n.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn join_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn validate_value(schema: &Value, root: &Value, value: &Value, path: &str, issues: &mut Vec<String>, depth: usize) {
    if depth > 64 {
        issues.push(format!(
            "- {}: schema nesting is too deep",
            if path.is_empty() { "root" } else { path }
        ));
        return;
    }
    let schema = match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => {
            issues.push(format!("- {}: no value is allowed", if path.is_empty() { "root" } else { path }));
            return;
        }
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                match resolve_ref(root, reference) {
                    Some(target) => {
                        validate_value(target, root, value, path, issues, depth + 1);
                        return;
                    }
                    None => {
                        issues.push(format!(
                            "- {}: unresolved schema reference {reference}",
                            if path.is_empty() { "root" } else { path }
                        ));
                        return;
                    }
                }
            }
            map
        }
        _ => return,
    };
    if let Some(expected) = schema.get("type") {
        let matches = match expected {
            Value::String(name) => type_matches(name, value),
            Value::Array(names) => names.iter().filter_map(Value::as_str).any(|name| type_matches(name, value)),
            _ => true,
        };
        if !matches {
            let label = path_display(path);
            let wanted = match expected {
                Value::String(name) => name.clone(),
                Value::Array(names) => names.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" | "),
                _ => "valid value".to_string(),
            };
            issues.push(format!("- {label}: Expected {wanted}"));
            return;
        }
    }
    if let Some(enum_values) = schema.get("enum").and_then(Value::as_array)
        && !enum_values.contains(value)
    {
        issues.push(format!(
            "- {}: Expected one of {}",
            path_display(path),
            enum_values.iter().map(Value::to_string).collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(const_value) = schema.get("const")
        && value != const_value
    {
        issues.push(format!("- {}: Expected {}", path_display(path), const_value));
    }
    if let Some(all) = schema.get("allOf").and_then(Value::as_array) {
        for child in all {
            validate_value(child, root, value, path, issues, depth + 1);
        }
    }
    if let Some(any) = schema.get("anyOf").and_then(Value::as_array) {
        let mut last_issues = Vec::new();
        let mut matched = false;
        for child in any {
            let mut current = Vec::new();
            validate_value(child, root, value, path, &mut current, depth + 1);
            if current.is_empty() {
                matched = true;
                break;
            }
            last_issues = current;
        }
        if !matched {
            if !last_issues.is_empty() && any.len() == 1 {
                issues.extend(last_issues);
            } else {
                issues.push(format!("- {}: Expected a value matching a schema", path_display(path)));
            }
        }
    }
    if let Some(one) = schema.get("oneOf").and_then(Value::as_array) {
        let mut matches = 0usize;
        for child in one {
            let mut current = Vec::new();
            validate_value(child, root, value, path, &mut current, depth + 1);
            if current.is_empty() {
                matches += 1;
            }
        }
        if matches != 1 {
            issues.push(format!("- {}: Expected a value matching one schema", path_display(path)));
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    let child = join_path(path, key);
                    issues.push(format!("- {}: Missing key", path_display(&child)));
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, child_schema) in properties {
                if let Some(child) = object.get(key) {
                    validate_value(child_schema, root, child, &join_path(path, key), issues, depth + 1);
                }
            }
        }
        if let Some(additional) = schema.get("additionalProperties")
            && additional == &Value::Bool(false)
        {
            if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
                for key in object.keys() {
                    if !properties.contains_key(key) {
                        let child = join_path(path, key);
                        issues.push(format!("- {}: Unexpected key", path_display(&child)));
                    }
                }
            } else if !object.is_empty() {
                for key in object.keys() {
                    let child = join_path(path, key);
                    issues.push(format!("- {}: Unexpected key", path_display(&child)));
                }
            }
        } else if let Some(additional_schema) = schema.get("additionalProperties").filter(|value| value.is_object()) {
            let known = schema.get("properties").and_then(Value::as_object);
            for (key, child) in object {
                if known.is_some_and(|properties| properties.contains_key(key)) {
                    continue;
                }
                validate_value(additional_schema, root, child, &join_path(path, key), issues, depth + 1);
            }
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
            && items.len() < min as usize
        {
            issues.push(format!("- {}: Expected at least {min} items", path_display(path)));
        }
        if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
            && items.len() > max as usize
        {
            issues.push(format!("- {}: Expected at most {max} items", path_display(path)));
        }
        if let Some(item_schema) = schema.get("items") {
            for (index, child) in items.iter().enumerate() {
                let child_path = format!("{path}[{index}]");
                validate_value(item_schema, root, child, &child_path, issues, depth + 1);
            }
        }
    }
    if let Some(text) = value.as_str() {
        let len = text.chars().count();
        if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
            && len < min as usize
        {
            issues.push(format!("- {}: Expected at least {min} characters", path_display(path)));
        }
        if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
            && len > max as usize
        {
            issues.push(format!("- {}: Expected at most {max} characters", path_display(path)));
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            issues.push(format!("- {}: Expected at least {min}", path_display(path)));
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            issues.push(format!("- {}: Expected at most {max}", path_display(path)));
        }
    }
}

fn path_display(path: &str) -> String {
    if path.is_empty() { "root".to_string() } else { path.to_string() }
}

/// Validate `value` against the normalized root-object schema, returning the
/// unwrapped value or the formatted issue list (upstream
/// `CodeModeAgents.check`).
pub(crate) fn check_output(schema: &Value, wrapped: bool, value: &Value) -> Result<Value, String> {
    let mut issues = Vec::new();
    validate_value(schema, schema, value, "", &mut issues, 0);
    if issues.is_empty() {
        if wrapped {
            return Ok(value.get("value").cloned().unwrap_or(Value::Null));
        }
        return Ok(value.clone());
    }
    let total = issues.len();
    let lines: Vec<String> = issues.into_iter().take(8).collect();
    let mut out = lines.join("\n");
    if total > 8 {
        out.push_str(&format!("\n- ...and {} more", total - 8));
    }
    Err(out)
}

/// Find a completed tool call with `name` in the assistant messages after
/// `after_id` (inclusive of all messages when `after_id` is `None`),
/// returning its input.
pub(crate) fn last_tool_input_after(messages: &[Value], name: &str, after_id: Option<&str>) -> Option<Value> {
    let mut in_scope = after_id.is_none();
    let mut found: Option<Value> = None;
    for message in messages {
        if !in_scope {
            if message.get("id").and_then(Value::as_str) == after_id {
                in_scope = true;
            }
            continue;
        }
        if message.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) != Some("tool") {
                continue;
            }
            if part.get("name").and_then(Value::as_str) != Some(name) {
                continue;
            }
            if part.pointer("/state/status").and_then(Value::as_str) != Some("completed") {
                continue;
            }
            if let Some(input) = part.pointer("/state/input").cloned() {
                found = Some(input);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_messages_match_v270_plugin_failures() {
        assert!(!is_retryable_message(
            "llm() response from openai/gpt was withheld by a content filter (stop)."
        ));
        assert!(!is_retryable_message(
            "llm() hit the output token limit on openai/gpt (response truncated; output=10, reasoning=2)."
        ));
        assert!(!is_retryable_message(
            "llm() returned an empty response from openai/gpt (finish=stop, output=0, reasoning=0)."
        ));
        assert!(is_retryable_message("rate limited"));
        assert!(is_retryable_message(
            "llm() response from openai/gpt ended with an error (upstream failed)."
        ));
    }

    #[test]
    fn output_schema_wraps_non_object_roots() {
        let (schema, wrapped) = normalize_output_schema(&serde_json::json!({"type": "array", "items": {"type": "string"}})).unwrap();
        assert!(wrapped);
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], serde_json::json!(["value"]));
        assert_eq!(
            check_output(&schema, true, &serde_json::json!({"value": ["a"]})).unwrap(),
            serde_json::json!(["a"])
        );
        assert!(check_output(&schema, true, &serde_json::json!({"value": [1]})).is_err());
    }
}

//! Transient `POST /api/session/{sessionID}/generate` implementation.
//!
//! Mirrors upstream `SessionGenerate.generate` (v2.6.6): materializes
//! attachments and skills without mutating durable history, builds the
//! session-context transcript with the same system prompt/tools/history as
//! the prompt runner, invokes the `session.generate` plugin hook (not
//! `session.context`), calls the provider once, records usage via
//! `session.usage.recorded`, and returns the transient text + normalized
//! usage.

use super::*;
use base64::Engine as _;

pub(crate) const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum GenerateFailure {
    NotFound(String),
    InvalidRequest {
        message: String,
        field: &'static str,
    },
    SkillLoad {
        skill: String,
        message: String,
    },
    ServiceUnavailable(String),
    Provider {
        provider_id: String,
        message: String,
        reason: String,
    },
}

#[derive(Debug)]
pub(crate) struct GenerateOutcome {
    pub text: String,
    pub tokens: Value,
    pub cost: f64,
}

fn invalid(field: &'static str, message: impl Into<String>) -> GenerateFailure {
    GenerateFailure::InvalidRequest {
        message: message.into(),
        field,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hi = (bytes[index + 1] as char).to_digit(16);
                let lo = (bytes[index + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push(((hi << 4) | lo) as u8);
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            b => {
                out.push(b);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mime_from_extension(name: Option<&str>) -> Option<&'static str> {
    let ext = name?.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "text" => Some("text/plain"),
        "md" | "markdown" => Some("text/markdown"),
        "json" => Some("application/json"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "pdf" => Some("application/pdf"),
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "m4a" => Some("audio/mp4"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        _ => None,
    }
}

fn mime_is_textual(mime: &str) -> bool {
    let bare = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    bare.starts_with("text/")
        || matches!(
            bare.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/x-sh"
                | "application/sql"
        )
}

fn is_inline_media_mime(mime: &str) -> bool {
    let bare = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    matches!(
        bare.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf"
    ) || bare.starts_with("audio/")
        || bare.starts_with("video/")
}

fn file_attachment_label(file: &Value, name: Option<&str>) -> String {
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        return name.to_string();
    }
    if let Some(uri) = file.get("uri").and_then(Value::as_str) {
        if uri.starts_with("data:") {
            return "inline attachment".to_string();
        }
        return uri.to_string();
    }
    "inline attachment".to_string()
}

enum MaterializedKind {
    Text(String),
    Media { data_b64: String, mime: String },
}

struct MaterializedFile {
    name: Option<String>,
    description: Option<String>,
    mention: Option<Value>,
    mime: String,
    kind: MaterializedKind,
    source_uri: Option<String>,
}

fn decode_data_uri(uri: &str, label: &str) -> Result<(Vec<u8>, Option<String>), GenerateFailure> {
    let Some(rest) = uri.strip_prefix("data:") else {
        return Err(invalid("files", format!("Invalid attachment data URL: {label}")));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(invalid("files", format!("Invalid attachment data URL: {label}")));
    };
    let parts: Vec<&str> = meta.split(';').collect();
    let declared = parts
        .first()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let is_base64 = parts.iter().any(|part| part.eq_ignore_ascii_case("base64"));
    if is_base64 {
        let Some(bytes) = crate::session::base64_decode(payload) else {
            return Err(invalid("files", format!("Invalid attachment data URL: {label}")));
        };
        Ok((bytes, declared))
    } else {
        Ok((percent_decode(payload).into_bytes(), declared))
    }
}

fn read_attachment_file(
    _engine: &Engine,
    uri: &str,
    label: &str,
) -> Result<(Vec<u8>, Option<String>, Option<String>, Option<String>), GenerateFailure> {
    let parsed = reqwest::Url::parse(uri).map_err(|_| invalid("files", format!("Invalid attachment URI: {label}")))?;
    if parsed.scheme() != "file" {
        return Err(invalid("files", format!("Unsupported attachment URI: {label}")));
    }
    let mut path_url = parsed.clone();
    path_url.set_query(None);
    path_url.set_fragment(None);
    let path = path_url
        .to_file_path()
        .map_err(|_| invalid("files", format!("Invalid file URI: {label}")))?;
    let meta = std::fs::metadata(&path).map_err(|_| invalid("files", format!("Unable to read attachment: {label}")))?;
    let name = path.file_name().and_then(|name| name.to_str()).map(str::to_owned);
    if meta.is_dir() {
        let mut entries: Vec<(bool, String)> = std::fs::read_dir(&path)
            .map_err(|_| invalid("files", format!("Unable to read attachment: {label}")))?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let file_name = entry.file_name().to_str()?.to_string();
                let file_type = entry.file_type().ok()?;
                (file_type.is_file() || file_type.is_dir()).then_some((file_type.is_dir(), file_name))
            })
            .collect();
        entries.sort_by(|a, b| match (a.0, b.0) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.1.cmp(&b.1),
        });
        let listing = entries
            .into_iter()
            .map(|(dir, name)| if dir { format!("{name}/") } else { name })
            .collect::<Vec<_>>()
            .join("\n");
        return Ok((
            listing.into_bytes(),
            Some("application/x-directory".to_string()),
            name,
            Some(uri.to_string()),
        ));
    }
    if !meta.is_file() {
        return Err(invalid("files", format!("Attachment is not a file: {label}")));
    }
    if meta.len() as usize > MAX_ATTACHMENT_BYTES {
        return Err(invalid(
            "files",
            format!("Attachment exceeds the {MAX_ATTACHMENT_BYTES} byte limit: {label}"),
        ));
    }
    let bytes = std::fs::read(&path).map_err(|_| invalid("files", format!("Unable to read attachment: {label}")))?;
    Ok((bytes, None, name, Some(uri.to_string())))
}

fn materialize_file(engine: &Engine, input: &Value) -> Result<MaterializedFile, GenerateFailure> {
    let Some(obj) = input.as_object() else {
        return Err(invalid("files", "files entries must be objects"));
    };
    let Some(uri) = obj.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty()) else {
        return Err(invalid("files", "files[].uri is required and must be a non-empty string"));
    };
    let name_input = obj.get("name").and_then(Value::as_str).map(str::to_owned);
    let description = obj.get("description").and_then(Value::as_str).map(str::to_owned);
    let mention = obj.get("mention").filter(|value| value.is_object()).cloned();
    let label = file_attachment_label(input, name_input.as_deref());

    let mut resolved_name = name_input.clone();
    let mut resolved_source_uri = None;
    let (bytes, declared, detected_name, source_uri) = if uri.starts_with("data:") {
        let (bytes, declared) = decode_data_uri(uri, &label)?;
        (bytes, declared, None::<String>, None::<String>)
    } else if let Some(hash) = uri.strip_prefix("media:") {
        let Some((bytes, mime)) = engine.db.get_blob(hash).ok().flatten() else {
            return Err(invalid("files", format!("Attachment is no longer stored: {uri}")));
        };
        (bytes, Some(mime), None::<String>, None::<String>)
    } else {
        if !uri.starts_with("file:") {
            let parsed = reqwest::Url::parse(uri).map_err(|_| invalid("files", format!("Invalid attachment URI: {uri}")))?;
            if parsed.scheme() != "file" {
                return Err(invalid("files", format!("Unsupported attachment URI: {uri}")));
            }
        }
        let (bytes, mime, name, source) = read_attachment_file(engine, uri, &label)?;
        if resolved_name.is_none() {
            resolved_name = name;
        }
        resolved_source_uri = source;
        (bytes, mime, None::<String>, None::<String>)
    };
    if resolved_name.is_none() {
        resolved_name = detected_name;
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(invalid(
            "files",
            format!("Attachment exceeds the {MAX_ATTACHMENT_BYTES} byte limit: {label}"),
        ));
    }

    let declared_bare = declared.as_deref().map(|mime| {
        let lower = mime.trim().to_ascii_lowercase();
        lower.split(';').next().unwrap_or("").trim().to_string()
    });
    if declared_bare.as_deref() == Some("application/x-directory") {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        return Ok(MaterializedFile {
            name: resolved_name,
            description,
            mention,
            mime: "application/x-directory".to_string(),
            kind: MaterializedKind::Text(text),
            source_uri: resolved_source_uri,
        });
    }

    let sniffed = crate::tools::detect_read_media_mime(&bytes);
    let mime = match sniffed {
        Some(mime) => mime.to_string(),
        None => {
            let candidate = declared_bare
                .clone()
                .filter(|mime| !mime.is_empty() && mime != "application/octet-stream")
                .or_else(|| mime_from_extension(resolved_name.as_deref()).map(str::to_owned));
            let candidate = candidate.unwrap_or_else(|| "application/octet-stream".to_string());
            if mime_is_textual(&candidate) {
                "text/plain".to_string()
            } else {
                candidate
            }
        }
    };

    let mut content = bytes;
    if mime == "text/plain" {
        if let Some(start) = read_attachment_file_range_start(uri) {
            let end = read_attachment_file_range_end(uri);
            let text = String::from_utf8_lossy(&content).into_owned();
            let lines: Vec<&str> = text.split('\n').collect();
            let from = start.saturating_sub(1);
            let to = end.unwrap_or(lines.len()).min(lines.len());
            let selected = if from < to { lines[from..to].join("\n") } else { String::new() };
            return Ok(MaterializedFile {
                name: resolved_name,
                description,
                mention,
                mime,
                kind: MaterializedKind::Text(selected),
                source_uri: resolved_source_uri,
            });
        }
        let text = String::from_utf8_lossy(&content).into_owned();
        return Ok(MaterializedFile {
            name: resolved_name,
            description,
            mention,
            mime,
            kind: MaterializedKind::Text(text),
            source_uri: resolved_source_uri,
        });
    }

    if !is_inline_media_mime(&mime) {
        let shown = resolved_name.as_deref().or_else(|| name_input.as_deref()).unwrap_or(&label);
        return Err(invalid("files", format!("Cannot include {shown} in a one-shot answer ({mime}).")));
    }
    content.shrink_to_fit();
    Ok(MaterializedFile {
        name: resolved_name,
        description,
        mention,
        mime: mime.clone(),
        kind: MaterializedKind::Media {
            data_b64: base64::engine::general_purpose::STANDARD.encode(&content),
            mime,
        },
        source_uri: resolved_source_uri,
    })
}

fn read_attachment_file_range_start(uri: &str) -> Option<usize> {
    reqwest::Url::parse(uri).ok()?.query_pairs().find_map(|(key, value)| {
        (key == "start")
            .then(|| value.parse::<usize>().ok())
            .flatten()
            .filter(|value| *value > 0)
    })
}

fn read_attachment_file_range_end(uri: &str) -> Option<usize> {
    reqwest::Url::parse(uri).ok()?.query_pairs().find_map(|(key, value)| {
        (key == "end")
            .then(|| value.parse::<usize>().ok())
            .flatten()
            .filter(|value| *value > 0)
    })
}

enum UserPart {
    Text(String),
    Media {
        mime: String,
        data_b64: String,
        name: Option<String>,
    },
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn skill_block(skill: &crate::mcp_runtime::ResolvedSkill) -> String {
    format!(
        "<skill_content name=\"{}\">\n{}\n\nSkill: {}\nBase directory: {}\n</skill_content>",
        escape_xml(&skill.name),
        skill.text.trim(),
        skill.id,
        skill.path
    )
}

fn text_attachment_part(file: &MaterializedFile) -> String {
    let label = file
        .name
        .clone()
        .or_else(|| file.source_uri.clone())
        .unwrap_or_else(|| "inline attachment".to_string());
    let content = match &file.kind {
        MaterializedKind::Text(text) => text.as_str(),
        MaterializedKind::Media { .. } => "",
    };
    let mut lines = vec![format!("Attached file: {label}")];
    if let Some(description) = &file.description {
        lines.push(format!("Description: {description}"));
    }
    lines.push(String::new());
    lines.push(content.to_string());
    format!("\n\n{}", lines.join("\n"))
}

fn directory_attachment_part(file: &MaterializedFile) -> String {
    let label = file
        .source_uri
        .clone()
        .or_else(|| file.name.clone())
        .unwrap_or_else(|| "directory".to_string());
    let content = match &file.kind {
        MaterializedKind::Text(text) => text.as_str(),
        MaterializedKind::Media { .. } => "",
    };
    let mut lines = vec![format!("Attached directory: {label}")];
    if let Some(description) = &file.description {
        lines.push(format!("Description: {description}"));
    }
    if !content.is_empty() {
        lines.push(String::new());
        lines.push(content.to_string());
    }
    format!("\n\n{}", lines.join("\n"))
}

fn media_label(file: &MaterializedFile, label_all_inline: bool) -> Option<String> {
    let mention = file
        .mention
        .as_ref()
        .and_then(|mention| mention.get("text"))
        .and_then(Value::as_str);
    let mention_name = mention.and_then(|text| text.strip_prefix('@'));
    if let Some(mention_name) = mention_name {
        let name = file.name.as_deref().unwrap_or("");
        let file_name = name.rsplit('/').next().unwrap_or(name);
        if !name.is_empty() && name != mention_name && file_name != mention_name {
            return Some(format!("Attached file ({}): {name}", mention.unwrap_or("")));
        }
        return Some(format!("Attached file: {}", file.name.as_deref().unwrap_or(mention_name)));
    }
    if label_all_inline {
        if let Some(mention) = mention {
            return Some(match file.name.as_deref() {
                Some(name) => format!("Attached file ({mention}): {name}"),
                None => format!("Attached file: {mention}"),
            });
        }
        if let Some(name) = file.name.as_deref() {
            return Some(format!("Attached file: {name}"));
        }
    }
    None
}

fn build_user_message(parts: Vec<UserPart>) -> Option<ChatMessage> {
    if parts.is_empty() {
        return None;
    }
    let has_media = parts.iter().any(|part| matches!(part, UserPart::Media { .. }));
    if !has_media {
        let text = parts
            .into_iter()
            .filter_map(|part| match part {
                UserPart::Text(text) => Some(text),
                UserPart::Media { .. } => None,
            })
            .collect::<String>();
        return Some(ChatMessage::text("user", text));
    }
    let mut content = Vec::new();
    for part in parts {
        match part {
            UserPart::Text(text) => {
                if !text.is_empty() {
                    content.push(serde_json::json!({"type": "text", "text": text}));
                }
            }
            UserPart::Media { mime, data_b64, name } => {
                content.push(crate::providers::internal_media_part(&mime, &data_b64, name.as_deref()));
            }
        }
    }
    Some(ChatMessage {
        role: "user".to_string(),
        content: Some(Value::Array(content)),
        tool_calls: None,
        tool_call_id: None,
        name: None,
    })
}

fn tool_map_json(tools: &[ToolDef]) -> Value {
    let mut map = serde_json::Map::new();
    for def in tools {
        map.insert(
            def.name.clone(),
            serde_json::json!({
                "description": def.description,
                "input": def.parameters,
            }),
        );
    }
    Value::Object(map)
}

async fn apply_generate_hook(
    directory: &str,
    session_id: &str,
    agent: &str,
    pid: &str,
    mid: &str,
    system: &mut String,
    messages: &mut Vec<ChatMessage>,
    tools: &mut Vec<ToolDef>,
) -> Result<Value, String> {
    if !crate::plugin_host::has_active_plugins_async(directory).await {
        return Ok(Value::Null);
    }
    let system_parts: Vec<Value> = if system.is_empty() {
        Vec::new()
    } else {
        vec![serde_json::json!({"type": "text", "text": system})]
    };
    let event = serde_json::json!({
        "sessionID": session_id,
        "agent": agent,
        "model": {"providerID": pid, "id": mid},
        "system": system_parts,
        "messages": serde_json::to_value(&*messages).unwrap_or_else(|_| Value::Array(Vec::new())),
        "options": {},
        "tools": tool_map_json(tools),
    });
    let updated = crate::plugin_host::trigger_hook_async(directory, "session", "generate", &event).await?;
    if let Some(parts) = updated.get("system").and_then(Value::as_array) {
        let mut joined: Vec<String> = Vec::new();
        for part in parts {
            if let Some(text) = part.as_str() {
                if !text.is_empty() {
                    joined.push(text.to_string());
                }
            } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    joined.push(text.to_string());
                }
            }
        }
        *system = joined.join("\n");
    }
    if let Some(updated_messages) = updated.get("messages").and_then(Value::as_array) {
        // Hook messages may use upstream content-part shape
        // (`{role, content:[{type:"text",text}]}`) or plain strings; accept
        // both, skipping invalid entries while keeping the update if any
        // parsed cleanly.
        let mut parsed = Vec::with_capacity(updated_messages.len());
        let mut valid = true;
        for message in updated_messages {
            if let Some(text) = message.as_str() {
                parsed.push(ChatMessage::text("user", text));
                continue;
            }
            match serde_json::from_value::<ChatMessage>(message.clone()) {
                Ok(mut item) => {
                    if let Some(parts) = item.content.as_ref().and_then(Value::as_array) {
                        let has_text_parts = parts
                            .iter()
                            .all(|part| part.is_string() || part.get("type").and_then(Value::as_str) == Some("text"));
                        if has_text_parts {
                            let joined = parts
                                .iter()
                                .filter_map(|part| part.as_str().or_else(|| part.get("text").and_then(Value::as_str)))
                                .collect::<Vec<_>>()
                                .join("");
                            item.content = Some(Value::String(joined));
                        }
                    }
                    parsed.push(item);
                }
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            *messages = parsed;
        }
    }
    if let Some(updated_tools) = updated.get("tools").and_then(Value::as_object) {
        let mut next: Vec<ToolDef> = Vec::new();
        for def in tools.iter() {
            let Some(patched) = updated_tools.get(&def.name) else {
                continue;
            };
            let mut next_def = def.clone();
            if let Some(description) = patched.get("description").and_then(Value::as_str) {
                next_def.description = description.to_string();
            }
            if let Some(input) = patched.get("input").filter(|value| value.is_object()) {
                next_def.parameters = input.clone();
            }
            next.push(next_def);
        }
        *tools = next;
    }
    Ok(updated)
}

fn apply_generation_options(model: &mut ModelInfo, updated: &Value) {
    let Some(options) = updated.get("options").and_then(Value::as_object) else {
        return;
    };
    if options.is_empty() {
        return;
    }
    let settings = Arc::make_mut(&mut model.settings);
    if !settings.is_object() {
        *settings = serde_json::json!({});
    }
    let Some(map) = settings.as_object_mut() else {
        return;
    };
    for (key, value) in options {
        let wire_key = match key.as_str() {
            "maxTokens" => "max_tokens",
            "temperature" => "temperature",
            "topP" => "top_p",
            "reasoningEffort" => "reasoning_effort",
            other => other,
        };
        if !value.is_null() {
            map.insert(wire_key.to_string(), value.clone());
        }
    }
}

pub(crate) async fn generate(
    engine: &Engine,
    session_id: &str,
    prompt: &str,
    files: &[Value],
    skills: &[Value],
    trace_headers: &[(String, String)],
) -> Result<GenerateOutcome, GenerateFailure> {
    let info = engine
        .get(session_id)
        .ok_or_else(|| GenerateFailure::NotFound(session_id.to_string()))?;
    let session_dir = session_location_directory(&info).unwrap_or_else(|| engine.directory.clone());
    let agent = info.get("agent").and_then(Value::as_str).unwrap_or("build").to_string();

    // Validate + resolve skills before touching the provider.
    let mut user_parts: Vec<UserPart> = Vec::new();
    if !skills.is_empty() {
        let dir_for_skills = session_dir.clone();
        let requested = skills.to_vec();
        let resolved = tokio::task::spawn_blocking(move || -> Result<Vec<(String, Option<Value>)>, GenerateFailure> {
            let mut out = Vec::new();
            for skill in requested {
                let Some(obj) = skill.as_object() else {
                    return Err(invalid("skills", "skills entries must be objects"));
                };
                let Some(id) = obj.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
                    return Err(invalid("skills", "skills[].id is required"));
                };
                let arguments = obj.get("arguments").cloned();
                let loaded = crate::mcp_runtime::resolve_skill_blocking(&dir_for_skills, id, arguments.as_ref()).map_err(|message| {
                    GenerateFailure::SkillLoad {
                        skill: id.to_string(),
                        message,
                    }
                })?;
                let Some(loaded) = loaded else {
                    return Err(invalid("skills", format!("Skill not found: {id}")));
                };
                out.push((skill_block(&loaded), obj.get("mention").cloned()));
            }
            Ok(out)
        })
        .await
        .unwrap_or_else(|error| {
            Err(GenerateFailure::SkillLoad {
                skill: String::new(),
                message: format!("Skill load task failed: {error}"),
            })
        })?;
        for (text, _mention) in resolved {
            user_parts.push(UserPart::Text(text));
        }
    }

    if !prompt.is_empty() {
        user_parts.push(UserPart::Text(prompt.to_string()));
    }

    let mut materialized_files = Vec::with_capacity(files.len());
    for file in files {
        materialized_files.push(materialize_file(engine, file)?);
    }
    let label_all_inline = materialized_files.iter().any(|file| {
        is_inline_media_mime(&file.mime)
            && file
                .mention
                .as_ref()
                .and_then(|mention| mention.get("text"))
                .and_then(Value::as_str)
                .is_some_and(|text| text.starts_with('@'))
    });
    for file in &materialized_files {
        match &file.kind {
            MaterializedKind::Text(_) => {
                if file.mime == "application/x-directory" {
                    user_parts.push(UserPart::Text(directory_attachment_part(file)));
                } else {
                    user_parts.push(UserPart::Text(text_attachment_part(file)));
                }
            }
            MaterializedKind::Media { data_b64, mime } => {
                if let Some(label) = media_label(file, label_all_inline) {
                    user_parts.push(UserPart::Text(label));
                }
                user_parts.push(UserPart::Media {
                    mime: mime.clone(),
                    data_b64: data_b64.clone(),
                    name: file.name.clone(),
                });
            }
        }
    }
    let user_message = build_user_message(user_parts);

    let (pid, mid) = {
        let m = info.get("model").cloned().unwrap_or(Value::Null);
        let pid = m.get("providerID").and_then(Value::as_str).unwrap_or("").to_string();
        let mid = m
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| m.get("modelID").and_then(Value::as_str))
            .or_else(|| m.get("modelId").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        if pid.is_empty() && mid.is_empty() {
            engine.default_model()
        } else {
            (if pid.is_empty() { "openrouter".to_string() } else { pid }, mid)
        }
    };
    let mut model = match engine.registry.model(&pid, &mid) {
        Some(model) if model.model_type.eq_ignore_ascii_case("chat") => model,
        Some(_) | None => {
            return Err(GenerateFailure::ServiceUnavailable(
                "No model specified and no supported model is available".to_string(),
            ));
        }
    };
    let Some(provider) = engine.registry.get(&model.provider_id) else {
        return Err(GenerateFailure::ServiceUnavailable(
            "Generation is unavailable from the session model provider".to_string(),
        ));
    };

    // History: active context messages (compaction-aware), converted with the
    // same message lowerer the prompt runner uses.
    let history_values = engine.context_messages(session_id);
    let mut messages = engine.to_chat_values(Some(session_id), history_values.iter());
    if let Some(user_message) = user_message {
        messages.push(user_message);
    }

    // MCP/plugin tool catalog for the model request (read-only here).
    {
        let directory = engine.directory.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::mcp_runtime::ensure_mcp_for_location(&directory);
            crate::mcp_runtime::await_local_mcp_startup(&directory, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        })
        .await;
    }
    let plugin_tool_infos = crate::plugin_host::plugin_tools_async(&session_dir).await;
    let mut tool_defs = tools::visible_tool_defs(&session_dir);
    for info in &plugin_tool_infos {
        let probe = tools::ToolPermissionRequest {
            metadata: serde_json::json!({}),
            action: info.permission_action(),
            resources: vec!["*".to_string()],
            save: Vec::new(),
        };
        if matches!(
            tools::decide_tool_policy(&session_dir, &probe),
            tools::ToolPolicyDecision::Deny { .. }
        ) {
            continue;
        }
        let def = ToolDef {
            name: info.id.clone(),
            description: info.description.clone(),
            parameters: info.parameters.clone(),
            freeform: None,
        };
        tool_defs.retain(|existing| existing.name != def.name);
        tool_defs.push(def);
    }
    if engine.directory == session_dir {
        let (mcp_tools, mcp_content_tools) = tokio::task::spawn_blocking({
            let dir = session_dir.clone();
            move || (mcp_tool_routes_for_step(&dir), mcp_content_tool_defs(&dir))
        })
        .await
        .unwrap_or((Vec::new(), Vec::new()));
        tool_defs = merge_attached_mcp_tool_defs(tool_defs, &mcp_tools);
        for def in &mcp_content_tools {
            if !tool_defs.iter().any(|existing| existing.name == def.name) {
                tool_defs.push(def.clone());
            }
        }
    }
    append_available_subagents(&session_dir, Some(&info), &agent, &mut tool_defs);

    let agent_system = crate::config::discover_agents(&session_dir)
        .into_iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(agent.as_str()))
        .and_then(|entry| entry.get("system").and_then(Value::as_str).map(str::to_owned))
        .filter(|system| !system.is_empty());
    let mut system = agent_system.unwrap_or_else(|| system_prompt(&session_dir));
    let updated = apply_generate_hook(
        &session_dir,
        session_id,
        &agent,
        &pid,
        &mid,
        &mut system,
        &mut messages,
        &mut tool_defs,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(target: "plugin_host", error = %error, "session.generate plugin hook failed");
        Value::Null
    });
    apply_generation_options(&mut model, &updated);
    if !system.is_empty() {
        messages.insert(0, ChatMessage::text("system", system));
    }
    crate::providers::filter_unsupported_media(&mut messages, &model);

    let mut stream = provider
        .stream_chat_owned(&model, messages, &tool_defs, session_id, trace_headers)
        .await
        .map_err(|error| provider_failure(&pid, error))?;
    use futures_util::StreamExt as _;
    let mut text = String::new();
    let mut usage = Value::Null;
    let mut finish: Option<String> = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
            Ok(StreamEvent::Usage(value)) => usage = value,
            Ok(StreamEvent::Done { finish_reason }) => {
                if finish_reason.is_some() {
                    finish = finish_reason;
                }
            }
            Ok(_) => {}
            Err(error) => return Err(provider_failure(&pid, error)),
        }
    }
    if let Some(reason) = finish.as_deref() {
        let lower = reason.to_ascii_lowercase();
        if lower.contains("content_filter") || lower.contains("content-filter") {
            return Err(GenerateFailure::Provider {
                provider_id: pid.clone(),
                message: format!("{pid}/{mid} withheld its response ({reason})"),
                reason: "content_filter".to_string(),
            });
        }
    }
    let (tokens, cost) = recorded_usage(&model, &usage);
    engine.record_usage_event(session_id, "generate", &tokens, cost);
    Ok(GenerateOutcome { text, tokens, cost })
}

fn provider_failure(provider_id: &str, error: anyhow::Error) -> GenerateFailure {
    if let Some(failure) = error.downcast_ref::<crate::providers::RequestFailure>() {
        return GenerateFailure::Provider {
            provider_id: provider_id.to_string(),
            message: failure.message.clone(),
            reason: failure.reason.clone(),
        };
    }
    let message = format!("{error:#}");
    let reason = if message.contains("content_filter") || message.contains("content-filter") {
        "content_filter"
    } else if message.to_ascii_lowercase().contains("credential") || message.contains("API_KEY not set") || message.contains("api key") {
        "authentication"
    } else {
        "provider"
    };
    GenerateFailure::Provider {
        provider_id: provider_id.to_string(),
        message,
        reason: reason.to_string(),
    }
}

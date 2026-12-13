//! Bundled native CLI client mode for the single `opencode-rust` binary.
//!
//! The binary is multi-call: when the subcommand (after optional global
//! `--server`/`--password` flags, and an optional leading `client` keyword)
//! is one of the client commands, [`run`] talks to a running server over
//! HTTP and the process exits with the client's exit code. Otherwise
//! `main` boots the server exactly as before (including the explicit
//! `serve` spelling). One binary, server + client, nothing extra to
//! install.

use serde_json::{Value, json};
use std::io::Write as _;

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:4096";
pub const CLIENT_COMMANDS: &[&str] = &["info", "models", "sessions", "new", "chat", "run", "client"];

pub const USAGE: &str = "\
Usage: opencode-rust [--server <url>] [--password <pw>] <command> [args]
       opencode-rust client <command> [args]
       opencode-rust serve            run the server (default)

Commands:
  info              print server info as pretty JSON (GET /api/info)
  models            print one providerID/modelID per line (GET /api/model)
  sessions          print `id  title` per line (GET /api/session)
  new [title]       create a session and print its id (POST /api/session)
  chat <id> <text...>  send a prompt and wait for the reply (default; --no-wait prints the enqueue response)
  run <text...>        create a session, send a prompt, and wait for the reply (default; --no-wait prints the enqueue response)

Global flags (before the subcommand):
  --server <url>    server base URL (env OPENCODE_RUST_URL, default http://127.0.0.1:4096)
  --password <pw>   basic-auth password for user \"opencode\" (env OPENCODE_RUST_PASSWORD)

Environment:
  OPENCODE_RUST_CLIENT_TIMEOUT_SECS  max seconds chat/run wait for a reply (default 120)";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedArgs {
    pub server: Option<String>,
    pub password: Option<String>,
    pub command: Option<String>,
    pub rest: Vec<String>,
    pub saw_client_keyword: bool,
    pub saw_global_flag: bool,
    pub missing_flag_value: bool,
}

/// Parse global flags and the subcommand out of full `argv` (including
/// argv[0]). Global `--server`/`--password` flags (both `--flag value` and
/// `--flag=value` forms) may precede the subcommand, and a leading `client`
/// keyword is consumed. Everything after the subcommand is returned
/// verbatim in `rest`.
pub fn parse_client_args(args: &[String]) -> ParsedArgs {
    let mut parsed = ParsedArgs::default();
    let mut i = 1usize;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--server" || tok == "--password" {
            parsed.saw_global_flag = true;
            if i + 1 < args.len() {
                let value = args[i + 1].clone();
                if tok == "--server" {
                    parsed.server = Some(value);
                } else {
                    parsed.password = Some(value);
                }
                i += 2;
            } else {
                parsed.missing_flag_value = true;
                i += 1;
            }
            continue;
        }
        if let Some(value) = tok.strip_prefix("--server=") {
            parsed.saw_global_flag = true;
            parsed.server = Some(value.to_string());
            i += 1;
            continue;
        }
        if let Some(value) = tok.strip_prefix("--password=") {
            parsed.saw_global_flag = true;
            parsed.password = Some(value.to_string());
            i += 1;
            continue;
        }
        if tok == "client" {
            parsed.saw_client_keyword = true;
            i += 1;
            continue;
        }
        break;
    }
    if i < args.len() {
        parsed.command = Some(args[i].clone());
        parsed.rest = args[i + 1..].to_vec();
    }
    parsed
}

/// Whether `argv` selects client mode rather than server mode. The first
/// non-flag token decides: a client command (or the `client` keyword)
/// selects client mode, `serve` and anything else (including no args and
/// server flags such as `--port`) keep server mode untouched. A lone
/// global `--server`/`--password` with no subcommand selects client mode
/// so it reports usage instead of silently booting a server.
pub fn is_client_mode(args: &[String]) -> bool {
    let parsed = parse_client_args(args);
    if parsed.saw_client_keyword {
        return true;
    }
    match parsed.command.as_deref() {
        Some(command) => CLIENT_COMMANDS.contains(&command),
        None => parsed.saw_global_flag,
    }
}

/// Join a base URL and a path with exactly one separating slash.
pub fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    match (base.is_empty(), path.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("/{path}"),
        (false, true) => base.to_string(),
        (false, false) => format!("{base}/{path}"),
    }
}

fn as_array(value: &Value) -> Option<&[Value]> {
    if let Some(items) = value.as_array() {
        return Some(items.as_slice());
    }
    value.get("data").and_then(Value::as_array).map(Vec::as_slice)
}

fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// Extract `providerID/modelID` lines from a `/api/model` response,
/// accepting either `{data: [...]}` or a bare array and falling back to
/// whichever of `modelID`/`id`/`name` is present.
pub fn parse_models(value: &Value) -> Vec<String> {
    let Some(items) = as_array(value) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(s) = item.as_str() {
                return (!s.is_empty()).then(|| s.to_string());
            }
            let provider = str_field(item, &["providerID", "providerId", "provider_id"]);
            let model = str_field(item, &["modelID", "modelId", "id", "model", "name"]);
            match (provider, model) {
                (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
                (None, Some(model)) => Some(model.to_string()),
                _ => None,
            }
        })
        .collect()
}

/// Extract `(id, title)` pairs from a `/api/session` response, accepting
/// either `{data: [...]}` or a bare array.
pub fn parse_sessions(value: &Value) -> Vec<(String, String)> {
    let Some(items) = as_array(value) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = str_field(item, &["id", "sessionID", "sessionId"])?;
            let title = str_field(item, &["title", "name"]).unwrap_or_default();
            Some((id.to_string(), title.to_string()))
        })
        .collect()
}

/// Session id from a create-session response: `data.id`, else `id`.
pub fn extract_session_id(value: &Value) -> Option<String> {
    let data = value.get("data").unwrap_or(value);
    if let Some(id) = data.as_str() {
        return (!id.is_empty()).then(|| id.to_string());
    }
    str_field(data, &["id", "sessionID", "sessionId"]).map(str::to_string)
}

/// Assistant text from a prompt response: joined text parts of
/// `data.content[]` (type `text`), else `data.text`. Returns `None` when
/// the response carries no assistant text (callers fall back to pretty
/// JSON).
pub fn extract_assistant_text(value: &Value) -> Option<String> {
    let data = value.get("data").unwrap_or(value);
    if let Some(text) = data.as_str() {
        return (!text.is_empty()).then(|| text.to_string());
    }
    if let Some(content) = data.get("content") {
        match content {
            Value::String(s) if !s.is_empty() => return Some(s.clone()),
            Value::Array(parts) => {
                let texts: Vec<&str> = parts
                    .iter()
                    .filter(|part| part.get("type").and_then(Value::as_str).is_none_or(|t| t == "text"))
                    .filter_map(|part| {
                        part.get("text")
                            .and_then(Value::as_str)
                            .or_else(|| part.get("content").and_then(Value::as_str))
                            .or_else(|| part.as_str())
                    })
                    .filter(|t| !t.is_empty())
                    .collect();
                if !texts.is_empty() {
                    return Some(texts.join(""));
                }
            }
            _ => {}
        }
    }
    if let Some(text) = data.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    None
}

pub fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Default max seconds `chat`/`run` wait for an assistant reply.
pub const DEFAULT_CLIENT_TIMEOUT_SECS: u64 = 120;

/// How often the wait loop polls for the assistant reply.
pub const CLIENT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Terminal outcome of a wait-for-reply poll over one message list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionOutcome {
    /// A settled assistant reply and its text content (possibly empty).
    Completed(String),
    /// A settled assistant reply carrying an error; the human message.
    Error(String),
}

fn is_assistant_message(message: &Value) -> bool {
    message.get("type").and_then(Value::as_str) == Some("assistant") || message.get("role").and_then(Value::as_str) == Some("assistant")
}

/// Number of assistant messages in a list (either `type` or `role` marks one).
pub fn count_assistant_messages(messages: &[Value]) -> usize {
    messages.iter().filter(|message| is_assistant_message(message)).count()
}

fn has_completed_time(message: &Value) -> bool {
    message.pointer("/time/completed").is_some_and(|value| !value.is_null())
}

/// Error text for an assistant message carrying `finish: "error"` and/or a
/// non-empty `error` field, else `None`. Prefers `error.message` (prefixed
/// with a non-generic `error.type`, e.g. `provider.transport: ...`), then a
/// string `error`, then any text content parts (including `type: "error"`).
fn assistant_error_message(message: &Value) -> Option<String> {
    let finish_error = message.get("finish").and_then(Value::as_str) == Some("error");
    let error = message.get("error").filter(|value| !value.is_null());
    let error_nonempty = error.is_some_and(|value| match value {
        Value::String(s) => !s.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    });
    if !finish_error && !error_nonempty {
        return None;
    }
    if let Some(error) = error {
        if let Some(text) = error.as_str().filter(|s| !s.is_empty()) {
            return Some(text.to_string());
        }
        let message_text = error.get("message").and_then(Value::as_str).filter(|s| !s.is_empty());
        let error_type = error.get("type").and_then(Value::as_str).filter(|s| !s.is_empty());
        return match (error_type, message_text) {
            (Some(ty), Some(msg)) if ty != "error" => Some(format!("{ty}: {msg}")),
            (_, Some(msg)) => Some(msg.to_string()),
            (Some(ty), None) => Some(ty.to_string()),
            (None, None) => None,
        }
        .or_else(|| content_text(message));
    }
    content_text(message).or_else(|| Some("assistant finished with error".to_string()))
}

fn content_text(message: &Value) -> Option<String> {
    match message.get("content") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.get("content").and_then(Value::as_str))
                        .or_else(|| part.as_str())
                })
                .filter(|t| !t.is_empty())
                .collect();
            (!texts.is_empty()).then(|| texts.join(""))
        }
        _ => message
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    }
}

/// Pure completion check over one fetched message list: skip the first
/// `baseline_assistant_count` assistant messages (those already present
/// before the prompt was posted) and return the outcome of the first later
/// assistant message that has settled (`time.completed` present). An
/// assistant carrying an error (`finish: "error"` or an `error` field)
/// yields [`CompletionOutcome::Error`]; any other settled assistant yields
/// [`CompletionOutcome::Completed`] with its text. `None` means keep polling.
pub fn detect_completion(messages: &[Value], baseline_assistant_count: usize) -> Option<CompletionOutcome> {
    for message in messages
        .iter()
        .filter(|message| is_assistant_message(message))
        .skip(baseline_assistant_count)
    {
        if !has_completed_time(message) {
            continue;
        }
        if let Some(error) = assistant_error_message(message) {
            return Some(CompletionOutcome::Error(error));
        }
        return Some(CompletionOutcome::Completed(extract_assistant_text(message).unwrap_or_default()));
    }
    None
}

/// Last assistant text after the baseline (for timeout diagnostics), if any.
pub fn last_assistant_snippet(messages: &[Value], baseline_assistant_count: usize) -> Option<String> {
    let candidates: Vec<&Value> = messages
        .iter()
        .filter(|message| is_assistant_message(message))
        .skip(baseline_assistant_count)
        .collect();
    candidates.into_iter().rev().find_map(extract_assistant_text)
}

/// Parse `OPENCODE_RUST_CLIENT_TIMEOUT_SECS`: whole seconds, falling back to
/// [`DEFAULT_CLIENT_TIMEOUT_SECS`] when missing or invalid.
pub fn parse_client_timeout_secs(raw: Option<&str>) -> std::time::Duration {
    let secs = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CLIENT_TIMEOUT_SECS);
    std::time::Duration::from_secs(secs)
}

fn client_timeout() -> std::time::Duration {
    parse_client_timeout_secs(std::env::var("OPENCODE_RUST_CLIENT_TIMEOUT_SECS").ok().as_deref())
}

/// Split `--wait`/`--no-wait` (and `=true`/`=false` forms) out of `chat`/`run`
/// arguments wherever they appear. Waiting is the default; the last flag wins.
pub fn split_wait_flag(rest: &[String]) -> (bool, Vec<String>) {
    fn parse_bool(value: &str) -> Option<bool> {
        match value {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        }
    }
    let mut wait = true;
    let mut kept = Vec::new();
    for token in rest {
        match token.as_str() {
            "--wait" => wait = true,
            "--no-wait" => wait = false,
            _ if token.strip_prefix("--wait=").is_some_and(|v| parse_bool(v).is_some()) => {
                wait = parse_bool(token.strip_prefix("--wait=").unwrap()).unwrap();
            }
            _ if token.strip_prefix("--no-wait=").is_some_and(|v| parse_bool(v).is_some()) => {
                wait = !parse_bool(token.strip_prefix("--no-wait=").unwrap()).unwrap();
            }
            _ => kept.push(token.clone()),
        }
    }
    (wait, kept)
}

fn timeout_message(timeout: std::time::Duration, session_id: &str, snippet: Option<&str>) -> String {
    let mut message = format!(
        "error: timed out after {}s waiting for assistant reply in session {session_id}",
        timeout.as_secs()
    );
    if let Some(snippet) = snippet.filter(|s| !s.is_empty()) {
        let clipped: String = snippet.chars().take(300).collect();
        message.push_str(&format!("; last assistant output: {clipped}"));
    }
    message
}

#[derive(Debug)]
struct CliError {
    code: i32,
    message: String,
}

impl CliError {
    fn failure(message: String) -> Self {
        Self { code: 1, message }
    }

    fn usage(prefix: Option<&str>) -> Self {
        let message = match prefix {
            Some(prefix) => format!("{prefix}\n\n{USAGE}"),
            None => USAGE.to_string(),
        };
        Self { code: 2, message }
    }
}

struct Client {
    http: reqwest::Client,
    base: String,
    password: Option<String>,
}

impl Client {
    fn new(base: String, password: Option<String>) -> Result<Self, CliError> {
        let http = reqwest::Client::builder()
            .user_agent(format!("opencode-rust-cli/{}", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| CliError::failure(format!("error: failed to build HTTP client: {e}")))?;
        Ok(Self { http, base, password })
    }

    async fn request_text(&self, method: &str, path: &str, body: Option<&Value>) -> Result<String, CliError> {
        let url = join_url(&self.base, path);
        let http_method: reqwest::Method = method
            .parse()
            .map_err(|e| CliError::failure(format!("error: invalid method {method}: {e}")))?;
        let mut request = self.http.request(http_method, &url);
        if let Some(password) = self.password.as_deref().filter(|pw| !pw.is_empty()) {
            request = request.basic_auth("opencode", Some(password));
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| CliError::failure(format!("error: request to {url} failed: {e}")))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| CliError::failure(format!("error: reading response from {url}: {e}")))?;
        if !status.is_success() {
            let message = if text.trim().is_empty() {
                format!("error: HTTP {status} from {url}")
            } else {
                format!("error: HTTP {status}: {text}")
            };
            return Err(CliError::failure(message));
        }
        Ok(text)
    }

    async fn request_json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, CliError> {
        let text = self.request_text(method, path, body).await?;
        Ok(parse_json_text(&text))
    }
}

/// Write one line to stdout. A broken pipe (e.g. `models | head`) ends
/// output quietly with exit code 0 instead of panicking like `println!`.
fn out_line(s: &str) -> Result<(), CliError> {
    let mut stdout = std::io::stdout().lock();
    match writeln!(stdout, "{s}") {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(CliError {
            code: 0,
            message: String::new(),
        }),
        Err(e) => Err(CliError::failure(format!("error: writing to stdout: {e}"))),
    }
}

fn parse_json_text(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

async fn fetch_messages(client: &Client, session_id: &str) -> Result<Value, CliError> {
    let path = format!("/api/session/{session_id}/message?order=asc&limit=50");
    client.request_json("GET", &path, None).await
}

async fn prompt_and_print(client: &Client, session_id: &str, text: &str, wait: bool) -> Result<(), CliError> {
    // The prompt endpoint only enqueues the prompt and spawns the run, so in
    // wait mode snapshot the pre-existing assistant count first: the reply is
    // the first settled assistant message beyond that baseline.
    let baseline = if wait {
        let existing = fetch_messages(client, session_id).await?;
        count_assistant_messages(as_array(&existing).unwrap_or(&[]))
    } else {
        0
    };
    let path = format!("/api/session/{session_id}/prompt");
    let body = json!({"text": text});
    let value = client.request_json("POST", &path, Some(&body)).await?;
    if !wait {
        match extract_assistant_text(&value) {
            Some(text) => out_line(&text)?,
            None => out_line(&pretty_json(&value))?,
        }
        return Ok(());
    }
    let timeout = client_timeout();
    let deadline = std::time::Instant::now() + timeout;
    let mut last_snippet: Option<String> = None;
    loop {
        let messages_value = fetch_messages(client, session_id).await?;
        let messages = as_array(&messages_value).unwrap_or(&[]);
        match detect_completion(messages, baseline) {
            Some(CompletionOutcome::Completed(reply)) => {
                out_line(&reply)?;
                return Ok(());
            }
            Some(CompletionOutcome::Error(error)) => {
                return Err(CliError::failure(format!("error: {error}")));
            }
            None => {}
        }
        if let Some(snippet) = last_assistant_snippet(messages, baseline) {
            last_snippet = Some(snippet);
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(CliError::failure(timeout_message(timeout, session_id, last_snippet.as_deref())));
        }
        tokio::time::sleep(CLIENT_POLL_INTERVAL.min(deadline - now)).await;
    }
}

async fn run_inner(args: &[String]) -> Result<(), CliError> {
    let parsed = parse_client_args(args);
    if parsed.missing_flag_value {
        return Err(CliError::usage(Some("error: --server/--password requires a value")));
    }
    let Some(command) = parsed.command.as_deref() else {
        return Err(CliError::usage(None));
    };
    if matches!(command, "--help" | "-h" | "help") {
        return Err(CliError::usage(None));
    }
    if !CLIENT_COMMANDS.contains(&command) || command == "client" {
        return Err(CliError::usage(Some(&format!("error: unknown command: {command}"))));
    }

    // `--wait`/`--no-wait` apply to chat/run only and may appear anywhere in
    // their arguments; strip them before validating or joining the prompt.
    let (wait, args) = if matches!(command, "chat" | "run") {
        split_wait_flag(&parsed.rest)
    } else {
        (true, parsed.rest.clone())
    };

    // Validate required arguments before touching the network so usage
    // errors exit 2 even when no server is reachable.
    match command {
        "chat" if args.len() < 2 => {
            return Err(CliError::usage(Some("error: chat requires <sessionID> <text...>")));
        }
        "run" if args.is_empty() => {
            return Err(CliError::usage(Some("error: run requires <text...>")));
        }
        _ => {}
    }

    let base = parsed
        .server
        .clone()
        .or_else(|| env_nonempty("OPENCODE_RUST_URL"))
        .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let password = parsed.password.clone().or_else(|| env_nonempty("OPENCODE_RUST_PASSWORD"));
    let client = Client::new(base, password)?;

    match command {
        "info" => {
            let value = client.request_json("GET", "/api/info", None).await?;
            out_line(&pretty_json(&value))?;
        }
        "models" => {
            let value = client.request_json("GET", "/api/model", None).await?;
            for line in parse_models(&value) {
                out_line(&line)?;
            }
        }
        "sessions" => {
            let value = client.request_json("GET", "/api/session", None).await?;
            for (id, title) in parse_sessions(&value) {
                if title.is_empty() {
                    out_line(&id)?;
                } else {
                    out_line(&format!("{id}  {title}"))?;
                }
            }
        }
        "new" => {
            let title = parsed.rest.join(" ");
            let body = if title.is_empty() { json!({}) } else { json!({"title": title}) };
            let value = client.request_json("POST", "/api/session", Some(&body)).await?;
            match extract_session_id(&value) {
                Some(id) => out_line(&id)?,
                None => out_line(&pretty_json(&value))?,
            }
        }
        "chat" => {
            let session_id = &args[0];
            let text = args[1..].join(" ");
            prompt_and_print(&client, session_id, &text, wait).await?;
        }
        "run" => {
            let text = args.join(" ");
            let created = client.request_json("POST", "/api/session", Some(&json!({}))).await?;
            let Some(session_id) = extract_session_id(&created) else {
                return Err(CliError::failure(format!(
                    "error: server did not return a session id: {}",
                    pretty_json(&created)
                )));
            };
            prompt_and_print(&client, &session_id, &text, wait).await?;
        }
        _ => return Err(CliError::usage(Some(&format!("error: unknown command: {command}")))),
    }
    Ok(())
}

/// Entry point for client mode. Returns the process exit code: 0 on
/// success, 1 on HTTP/connection failure, 2 on usage errors.
pub async fn run(args: &[String]) -> i32 {
    let result = run_inner(args).await;
    let code = match &result {
        Ok(()) => 0,
        Err(e) => {
            // Code 0 with an empty message is the quiet broken-pipe exit.
            if !e.message.is_empty() {
                if e.message.ends_with('\n') {
                    eprint!("{}", e.message);
                } else {
                    eprintln!("{}", e.message);
                }
                let _ = std::io::stderr().flush();
            }
            e.code
        }
    };
    let _ = std::io::stdout().flush();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn join_url_slashes() {
        assert_eq!(join_url("http://127.0.0.1:4096", "/api/info"), "http://127.0.0.1:4096/api/info");
        assert_eq!(join_url("http://127.0.0.1:4096/", "/api/info"), "http://127.0.0.1:4096/api/info");
        assert_eq!(join_url("http://127.0.0.1:4096/", "api/info"), "http://127.0.0.1:4096/api/info");
        assert_eq!(join_url("http://127.0.0.1:4096", "api/info"), "http://127.0.0.1:4096/api/info");
        assert_eq!(join_url("http://h/base/", "/api/info"), "http://h/base/api/info");
    }

    #[test]
    fn parse_global_flags_before_command() {
        let p = parse_client_args(&argv(&["opencode-rust", "--server", "http://x:1", "--password", "pw", "info"]));
        assert_eq!(p.server.as_deref(), Some("http://x:1"));
        assert_eq!(p.password.as_deref(), Some("pw"));
        assert_eq!(p.command.as_deref(), Some("info"));
        assert!(p.rest.is_empty());
    }

    #[test]
    fn parse_global_flags_equals_form_and_client_keyword() {
        let p = parse_client_args(&argv(&["opencode-rust", "--server=http://x:1", "client", "chat", "ses_1", "hi"]));
        assert_eq!(p.server.as_deref(), Some("http://x:1"));
        assert!(p.saw_client_keyword);
        assert_eq!(p.command.as_deref(), Some("chat"));
        assert_eq!(p.rest, vec!["ses_1".to_string(), "hi".to_string()]);
    }

    #[test]
    fn parse_missing_flag_value() {
        let p = parse_client_args(&argv(&["opencode-rust", "--server"]));
        assert!(p.missing_flag_value);
        assert_eq!(p.command, None);
    }

    #[test]
    fn is_client_mode_matrix() {
        assert!(is_client_mode(&argv(&["opencode-rust", "info"])));
        assert!(is_client_mode(&argv(&["opencode-rust", "models"])));
        assert!(is_client_mode(&argv(&["opencode-rust", "--server", "http://x", "sessions"])));
        assert!(is_client_mode(&argv(&["opencode-rust", "client"])));
        assert!(is_client_mode(&argv(&["opencode-rust", "client", "--help"])));
        assert!(is_client_mode(&argv(&["opencode-rust", "--server", "http://x"])));
        assert!(!is_client_mode(&argv(&["opencode-rust"])));
        assert!(!is_client_mode(&argv(&["opencode-rust", "serve"])));
        assert!(!is_client_mode(&argv(&["opencode-rust", "--port", "4097"])));
        assert!(!is_client_mode(&argv(&["opencode-rust", "--help"])));
        assert!(!is_client_mode(&argv(&["opencode-rust", "bogus"])));
    }

    #[test]
    fn models_data_wrapper() {
        let v = json!({"data": [
            {"providerID": "openai", "modelID": "gpt-x", "id": "gpt-x", "name": "GPT X"},
            {"providerID": "anthropic", "id": "claude-y"}
        ]});
        assert_eq!(parse_models(&v), vec!["openai/gpt-x".to_string(), "anthropic/claude-y".to_string()]);
    }

    #[test]
    fn models_bare_array_and_fallbacks() {
        let v = json!([
            {"id": "only-id"},
            {"name": "only-name"},
            {"modelID": "mid", "providerID": "prov"},
            "plain-string",
            {"providerID": "no-model"},
            {}
        ]);
        assert_eq!(
            parse_models(&v),
            vec![
                "only-id".to_string(),
                "only-name".to_string(),
                "prov/mid".to_string(),
                "plain-string".to_string()
            ]
        );
    }

    #[test]
    fn sessions_data_wrapper_and_bare() {
        let v = json!({"data": [{"id": "ses_1", "title": "First"}, {"id": "ses_2"}]});
        assert_eq!(
            parse_sessions(&v),
            vec![("ses_1".to_string(), "First".to_string()), ("ses_2".to_string(), String::new())]
        );
        let bare = json!([{"sessionID": "ses_3", "title": "Third"}, {"title": "no id"}]);
        assert_eq!(parse_sessions(&bare), vec![("ses_3".to_string(), "Third".to_string())]);
    }

    #[test]
    fn session_id_extraction() {
        assert_eq!(extract_session_id(&json!({"data": {"id": "ses_1"}})).as_deref(), Some("ses_1"));
        assert_eq!(extract_session_id(&json!({"id": "ses_2"})).as_deref(), Some("ses_2"));
        assert_eq!(
            extract_session_id(&json!({"data": {"sessionID": "ses_3"}})).as_deref(),
            Some("ses_3")
        );
        assert_eq!(extract_session_id(&json!({"data": {}})), None);
    }

    #[test]
    fn assistant_text_from_content_parts() {
        let v = json!({"data": {"content": [
            {"type": "text", "text": "Hello "},
            {"type": "tool", "text": "ignored"},
            {"type": "text", "text": "world"}
        ]}});
        assert_eq!(extract_assistant_text(&v).as_deref(), Some("Hello world"));
    }

    #[test]
    fn assistant_text_fallbacks() {
        assert_eq!(
            extract_assistant_text(&json!({"data": {"text": "plain"}})).as_deref(),
            Some("plain")
        );
        assert_eq!(
            extract_assistant_text(&json!({"content": [{"type": "text", "text": "bare"}]})).as_deref(),
            Some("bare")
        );
        assert_eq!(
            extract_assistant_text(&json!({"data": {"content": "str-content"}})).as_deref(),
            Some("str-content")
        );
        assert_eq!(extract_assistant_text(&json!({"data": {"payload": {"text": "user echo"}}})), None);
        assert_eq!(extract_assistant_text(&json!({"data": {"content": []}})), None);
        assert_eq!(
            extract_assistant_text(&json!({"data": {"content": [{"type": "text", "text": ""}]}})),
            None
        );
    }

    #[test]
    fn pretty_json_is_indented() {
        let pretty = pretty_json(&json!({"a": 1}));
        assert!(pretty.contains("\n"));
        assert!(pretty.contains("\"a\": 1"));
    }

    fn assistant(text: &str) -> Value {
        json!({
            "id": "msg_a", "type": "assistant", "role": "assistant", "finish": "stop",
            "content": [{"type": "text", "text": text}],
            "time": {"created": 10, "completed": 20}
        })
    }

    #[test]
    fn detect_completed_reply_after_baseline() {
        let messages = vec![
            json!({"id": "m1", "type": "user", "content": [{"type": "text", "text": "hi"}]}),
            assistant("old reply"),
            assistant("new reply"),
        ];
        assert_eq!(
            detect_completion(&messages, 1),
            Some(CompletionOutcome::Completed("new reply".to_string()))
        );
        assert_eq!(
            detect_completion(&messages, 0),
            Some(CompletionOutcome::Completed("old reply".to_string()))
        );
    }

    #[test]
    fn detect_none_for_baseline_only_or_unsettled() {
        // Only pre-existing assistants: nothing new has settled yet.
        assert_eq!(detect_completion(&[assistant("old")], 1), None);
        assert_eq!(detect_completion(&[], 0), None);
        // No time.completed yet: still running.
        let pending = json!({
            "id": "msg_p", "type": "assistant", "finish": "stop",
            "content": [{"type": "text", "text": "partial"}], "time": {"created": 10}
        });
        assert_eq!(detect_completion(&[pending], 0), None);
        // time.completed present but null does not settle it.
        let null_completed = json!({
            "id": "msg_n", "type": "assistant",
            "content": [{"type": "text", "text": "partial"}], "time": {"created": 10, "completed": null}
        });
        assert_eq!(detect_completion(&[null_completed], 0), None);
    }

    #[test]
    fn detect_error_finish_with_provider_type() {
        let messages = vec![json!({
            "id": "msg_e", "type": "assistant", "finish": "error",
            "content": [{"type": "text", "text": "Partial"}],
            "error": {"type": "provider.transport", "message": "provider stream failed: boom"},
            "time": {"created": 10, "completed": 20}
        })];
        assert_eq!(
            detect_completion(&messages, 0),
            Some(CompletionOutcome::Error(
                "provider.transport: provider stream failed: boom".to_string()
            ))
        );
    }

    #[test]
    fn detect_error_from_error_field_without_error_finish() {
        let messages = vec![json!({
            "id": "msg_e", "type": "assistant", "finish": "content-filter",
            "content": [{"type": "text", "text": "blocked"}],
            "error": {"type": "provider.content-filter", "message": "Provider blocked the response"},
            "time": {"created": 10, "completed": 20}
        })];
        assert_eq!(
            detect_completion(&messages, 0),
            Some(CompletionOutcome::Error(
                "provider.content-filter: Provider blocked the response".to_string()
            ))
        );
    }

    #[test]
    fn detect_error_string_field_generic_type_and_error_part() {
        let string_error = vec![json!({
            "id": "m1", "type": "assistant", "error": "plain failure",
            "time": {"created": 1, "completed": 2}
        })];
        assert_eq!(
            detect_completion(&string_error, 0),
            Some(CompletionOutcome::Error("plain failure".to_string()))
        );
        // push_provider_error shape: generic type "error" is not prefixed.
        let generic = vec![json!({
            "id": "m2", "type": "assistant", "finish": "error",
            "content": [{"type": "error", "text": "no provider key"}],
            "error": {"type": "error", "message": "no provider key"},
            "time": {"created": 1, "completed": 2}
        })];
        assert_eq!(
            detect_completion(&generic, 0),
            Some(CompletionOutcome::Error("no provider key".to_string()))
        );
        // finish=error with only an error-typed content part.
        let part_only = vec![json!({
            "id": "m3", "type": "assistant", "finish": "error",
            "content": [{"type": "error", "text": "kaboom"}],
            "time": {"created": 1, "completed": 2}
        })];
        assert_eq!(
            detect_completion(&part_only, 0),
            Some(CompletionOutcome::Error("kaboom".to_string()))
        );
    }

    #[test]
    fn detect_skips_baseline_error_and_unsettled_then_completed() {
        let old_error = json!({
            "id": "m_old", "type": "assistant", "finish": "error",
            "error": {"type": "provider.transport", "message": "old boom"},
            "time": {"created": 1, "completed": 2}
        });
        let pending = json!({
            "id": "m_p", "type": "assistant",
            "content": [{"type": "text", "text": "working"}], "time": {"created": 3}
        });
        let done = assistant("fresh reply");
        assert_eq!(
            detect_completion(&[old_error, pending.clone(), done], 1),
            Some(CompletionOutcome::Completed("fresh reply".to_string()))
        );
        // The unsettled candidate is still the snippet source on timeout.
        assert_eq!(last_assistant_snippet(&[pending], 0).as_deref(), Some("working"));
        assert_eq!(last_assistant_snippet(&[assistant("old")], 1), None);
    }

    #[test]
    fn count_assistants_by_type_or_role() {
        let messages = vec![
            json!({"type": "user"}),
            json!({"type": "assistant"}),
            json!({"role": "assistant"}),
            json!({"role": "user", "type": "user"}),
            json!("not-an-object"),
        ];
        assert_eq!(count_assistant_messages(&messages), 2);
    }

    #[test]
    fn split_wait_flag_default_and_overrides() {
        let (wait, kept) = split_wait_flag(&argv(&["ses_1", "hello"]));
        assert!(wait);
        assert_eq!(kept, vec!["ses_1".to_string(), "hello".to_string()]);

        let (wait, kept) = split_wait_flag(&argv(&["--no-wait", "ses_1", "hello"]));
        assert!(!wait);
        assert_eq!(kept, vec!["ses_1".to_string(), "hello".to_string()]);

        let (wait, kept) = split_wait_flag(&argv(&["ses_1", "hello", "--no-wait"]));
        assert!(!wait);
        assert_eq!(kept, vec!["ses_1".to_string(), "hello".to_string()]);

        let (wait, _) = split_wait_flag(&argv(&["--no-wait", "--wait", "hi"]));
        assert!(wait);
        let (wait, _) = split_wait_flag(&argv(&["--wait=false", "hi"]));
        assert!(!wait);
        let (wait, _) = split_wait_flag(&argv(&["--no-wait=true", "hi"]));
        assert!(!wait);
        // Lookalikes stay part of the prompt text.
        let (wait, kept) = split_wait_flag(&argv(&["--waiting", "hi"]));
        assert!(wait);
        assert_eq!(kept, vec!["--waiting".to_string(), "hi".to_string()]);
    }

    #[test]
    fn parse_timeout_secs_fallbacks() {
        assert_eq!(parse_client_timeout_secs(None), std::time::Duration::from_secs(120));
        assert_eq!(parse_client_timeout_secs(Some("5")), std::time::Duration::from_secs(5));
        assert_eq!(parse_client_timeout_secs(Some(" 7 ")), std::time::Duration::from_secs(7));
        assert_eq!(parse_client_timeout_secs(Some("0")), std::time::Duration::ZERO);
        assert_eq!(parse_client_timeout_secs(Some("bogus")), std::time::Duration::from_secs(120));
        assert_eq!(parse_client_timeout_secs(Some("-1")), std::time::Duration::from_secs(120));
        assert_eq!(parse_client_timeout_secs(Some("")), std::time::Duration::from_secs(120));
    }

    #[test]
    fn timeout_message_includes_snippet() {
        let timeout = std::time::Duration::from_secs(3);
        assert_eq!(
            timeout_message(timeout, "ses_1", Some("half an answer")),
            "error: timed out after 3s waiting for assistant reply in session ses_1; last assistant output: half an answer"
        );
        assert_eq!(
            timeout_message(timeout, "ses_1", None),
            "error: timed out after 3s waiting for assistant reply in session ses_1"
        );
    }

    #[test]
    fn usage_lists_wait_default_and_no_wait() {
        assert!(USAGE.contains("--no-wait"));
        assert!(USAGE.contains("OPENCODE_RUST_CLIENT_TIMEOUT_SECS"));
    }
}

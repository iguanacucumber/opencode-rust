use super::*;

// --- automation (experimental) ---
// Port of upstream core/automation.ts create/list/get/pause/resume/runNow/remove
// validation + handlers/automation.ts error mapping. A background scheduler
// spawned at server startup ticks due automations; list/get/resume also run a
// tick synchronously so the store is never stale for API callers.

/// Ids of automations currently executing, so a background tick and a manual
/// run (or two request ticks) never overlap on the same automation.
pub(crate) static AUTOMATIONS_RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Serializes tick passes. Shared between the background scheduler and the
/// lazy ticks in list/get/resume.
pub(crate) static AUTOMATION_TICK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Background scheduler poll cadence. Short due `at` triggers (`in N millis`)
/// must fire promptly; idle ticks only scan the in-memory store.
pub(crate) const AUTOMATION_SCHEDULER_INTERVAL_MS: u64 = 150;

pub(crate) fn automation_invalid(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body("InvalidRequestError", message, vec![("kind", json!("automation"))]),
    )
}

pub(crate) fn automation_forbidden(message: &str) -> axum::response::Response {
    err_status(StatusCode::FORBIDDEN, crate::types::err_body("ForbiddenError", message, Vec::new()))
}

pub(crate) const AUTOMATIONS_DISABLED_MSG: &str = "Automations are disabled. Set automations to true in config to enable them.";

pub(crate) fn automation_id_invalid(id: &str) -> Option<axum::response::Response> {
    if id.starts_with("aut_") {
        None
    } else {
        Some(err_status(
            StatusCode::BAD_REQUEST,
            crate::types::err_body(
                "InvalidRequestError",
                "Expected a string starting with \"aut_\"",
                vec![("kind", json!("Params")), ("field", json!("automationID"))],
            ),
        ))
    }
}

pub(crate) fn automation_info(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.retain(|k, _| !k.starts_with('_'));
    }
    out
}

pub(crate) fn dir_config_raw(dir: &str) -> Value {
    crate::config::load(dir).raw
}

pub(crate) fn automations_enabled(dir: &str) -> bool {
    let raw = dir_config_raw(dir);
    if let Some(v) = raw.get("automations").and_then(|v| v.as_bool()) {
        return v;
    }
    // Global fallback (lowest priority).
    if let Ok(text) = std::fs::read_to_string(crate::config::global_config_path()) {
        let parsed = parse_jsonc_value(&text);
        if let Some(v) = parsed.get("automations").and_then(|v| v.as_bool()) {
            return v;
        }
    }
    true
}

pub(crate) fn permission_effect_for_dir(dir: &str, action: &str) -> Option<String> {
    let raw = dir_config_raw(dir);
    if let Some(obj) = raw.get("permission").and_then(|v| v.as_object()) {
        if let Some(effect) = obj.get(action).and_then(|v| v.as_str()) {
            return Some(effect.to_owned());
        }
    }
    match raw.get("permissions") {
        Some(Value::Array(rules)) => {
            let mut found: Option<String> = None;
            for rule in rules {
                if rule.get("action").and_then(|v| v.as_str()) == Some(action) && rule.get("resource").and_then(|v| v.as_str()) == Some("*")
                {
                    found = rule.get("effect").and_then(|v| v.as_str()).map(str::to_owned);
                }
            }
            found
        }
        Some(Value::Object(obj)) => obj.get(action).and_then(|v| v.as_str()).map(str::to_owned),
        _ => None,
    }
}

pub(crate) fn cron_field_matches(spec: &str, value: i64, min: i64, max: i64) -> bool {
    spec.split(',').any(|part| {
        let part = part.trim();
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<i64>().unwrap_or(0)),
            None => (part, 1),
        };
        if step <= 0 {
            return false;
        }
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            match (a.parse::<i64>(), b.parse::<i64>()) {
                (Ok(a), Ok(b)) => (a, b),
                _ => return false,
            }
        } else {
            match range.parse::<i64>() {
                Ok(v) => (v, v),
                Err(_) => return false,
            }
        };
        value >= lo && value <= hi && (value - lo) % step == 0
    })
}

pub(crate) fn cron_next(expr: &str, now_ms: i64) -> Option<i64> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    // Validate each field parses as a numeric spec.
    let ranges = [(0i64, 59i64), (0, 23), (1, 31), (1, 12), (0, 7)];
    for (i, f) in fields.iter().enumerate() {
        let (lo, hi) = ranges[i];
        let probe = if f.starts_with("*/") { "0" } else { f };
        let sample: &str = probe.split(',').next().unwrap_or("");
        let sample_digits: String = if probe == "*" {
            lo.to_string()
        } else {
            sample.chars().take_while(|c| c.is_ascii_digit()).collect()
        };
        if sample_digits.is_empty() || sample_digits.parse::<i64>().is_err() {
            if !f.contains('-') {
                return None;
            }
        }
        if !cron_field_matches(f, lo, lo, hi) && *f != "*" && !f.starts_with("*/") {
            // Ensure at least the low bound or some value in range could match later by brute scan below.
            let any = (lo..=hi).any(|v| cron_field_matches(f, v, lo, hi));
            if !any {
                return None;
            }
            let _ = probe;
        }
    }
    let start_minute = now_ms.div_euclid(60_000) + 1;
    // Search up to ~4 years of minutes.
    for minute in start_minute..start_minute + 2_200_000 {
        let ts = minute * 60_000;
        let days = ts.div_euclid(86_400_000);
        let tod = ts.rem_euclid(86_400_000);
        let (y, mo, d) = civil_from_days(days);
        let _ = y;
        let hh = tod / 3_600_000;
        let mm = (tod % 3_600_000) / 60_000;
        let dow = (days + 4).rem_euclid(7); // 0=Sunday
        if cron_field_matches(fields[0], mm, 0, 59)
            && cron_field_matches(fields[1], hh, 0, 23)
            && cron_field_matches(fields[2], d, 1, 31)
            && cron_field_matches(fields[3], mo, 1, 12)
            && (cron_field_matches(fields[4], dow, 0, 7) || cron_field_matches(fields[4], dow % 7 + 7 - 7, 0, 7))
        {
            return Some(ts);
        }
    }
    None
}

pub(crate) fn scan_code_tools(code: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut push = |p: String| {
        if !found.contains(&p) {
            found.push(p);
        }
    };
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        if &code[i..i + 5] == "tools" {
            let mut j = i + 5;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n') {
                j += 1;
            }
            let mut segments: Vec<String> = Vec::new();
            let mut ok = true;
            loop {
                if j < bytes.len() && bytes[j] == b'.' {
                    j += 1;
                    let start = j;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'$')) {
                        j += 1;
                    }
                    if start == j {
                        ok = false;
                        break;
                    }
                    segments.push(code[start..j].to_string());
                } else if j < bytes.len() && bytes[j] == b'[' {
                    // tools["ns-name"] or tools['ns']
                    let mut k = j + 1;
                    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if k < bytes.len() && (bytes[k] == b'"' || bytes[k] == b'\'') {
                        let quote = bytes[k];
                        let start = k + 1;
                        let mut e = start;
                        while e < bytes.len() && bytes[e] != quote {
                            e += 1;
                        }
                        if e >= bytes.len() {
                            ok = false;
                            break;
                        }
                        segments.push(code[start..e].to_string());
                        k = e + 1;
                        while k < bytes.len() && matches!(bytes[k], b' ' | b'\t' | b']') {
                            if bytes[k] == b']' {
                                break;
                            }
                            k += 1;
                        }
                        j = k + 1;
                    } else {
                        ok = false;
                        break;
                    }
                } else {
                    break;
                }
            }
            if ok && !segments.is_empty() {
                push(segments.join("."));
            }
            i = j.max(i + 5);
        } else {
            i += 1;
        }
    }
    found
}

pub(crate) fn automation_find_visible(id: &str) -> Result<Value, axum::response::Response> {
    if let Some(resp) = automation_id_invalid(id) {
        return Err(resp);
    }
    let guard = lock_automations();
    let Some(entry) = guard.iter().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id)).cloned() else {
        return Err(err_status(
            StatusCode::NOT_FOUND,
            crate::types::err_body(
                "AutomationNotFoundError",
                &format!("Automation not found: {id}"),
                vec![("automationID", json!(id))],
            ),
        ));
    };
    let directory = entry.get("directory").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    if !directory.is_empty() && !automations_enabled(&directory) {
        return Err(automation_forbidden(AUTOMATIONS_DISABLED_MSG));
    }
    Ok(entry)
}

pub(crate) fn automation_store_update(id: &str, mutator: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let mut guard = lock_automations();
    if let Some(entry) = guard.iter_mut().find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id)) {
        if let Some(obj) = entry.as_object_mut() {
            mutator(obj);
        }
    }
}

/// Load persisted automations into the in-memory store (startup, r11).
pub fn load_automations(db: &crate::storage::Db) {
    let rows = db.list_automations().unwrap_or_default();
    let mut guard = lock_automations();
    for row in rows {
        let rid = row.get("id").and_then(|v| v.as_str()).map(str::to_owned);
        if !guard.iter().any(|e| e.get("id").and_then(|v| v.as_str()) == rid.as_deref()) {
            guard.push(row);
        }
    }
}

/// Serializes durable automation writes with in-memory create/update/delete
/// mutations. Persistence always re-reads the current in-memory entry while
/// holding this lock, so a slow tick or action can never resurrect a
/// concurrently deleted automation or overwrite a newer update with an old
/// snapshot.
pub(crate) static AUTOMATION_PERSIST_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn persist_automation_by_id(db: &crate::storage::Db, id: &str) {
    let _persist = AUTOMATION_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let entry = lock_automations()
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
        .cloned();
    if let Some(entry) = entry {
        let _ = db.put_automation(&entry);
    }
}

pub(crate) fn persist_automations_by_id(db: &crate::storage::Db, ids: &[String]) {
    for id in ids {
        persist_automation_by_id(db, id);
    }
}

pub(crate) fn insert_automation_persisted(db: &crate::storage::Db, entry: Value) {
    let _persist = AUTOMATION_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = db.put_automation(&entry);
    lock_automations().push(entry);
}

pub(crate) fn delete_automation_persisted(db: &crate::storage::Db, id: &str) {
    let _persist = AUTOMATION_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    lock_automations().retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id));
    let _ = db.delete_automation(id);
}

pub(crate) fn automation_advance(entry: &Value, now: i64, manual: bool, force_done: bool) -> (Option<String>, Option<i64>, bool) {
    // Returns (status, nextDueAt, hasNextDue)
    if force_done {
        return (Some("done".to_string()), None, false);
    }
    let trigger = entry.get("trigger").cloned().unwrap_or(json!({}));
    let ttype = trigger.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if manual {
        let cur = entry.get("nextDueAt").and_then(|v| v.as_i64());
        return (None, cur, cur.is_some());
    }
    let expires = entry.get("expires").and_then(|v| v.as_i64());
    match ttype {
        "every" => {
            let every_ms = trigger
                .get("every")
                .and_then(|v| v.as_str())
                .and_then(parse_duration_ms)
                .unwrap_or(60_000);
            let due = entry.get("nextDueAt").and_then(|v| v.as_i64()).unwrap_or(now);
            let next = if due > now {
                due
            } else {
                due + ((now - due) / every_ms + 1) * every_ms
            };
            if expires.is_some_and(|e| next > e) {
                (Some("done".to_string()), None, false)
            } else {
                (None, Some(next), true)
            }
        }
        "cron" => {
            let next = trigger.get("cron").and_then(|v| v.as_str()).and_then(|c| cron_next(c, now));
            match next {
                Some(n) if expires.is_none_or(|e| n <= e) => (None, Some(n), true),
                _ => (Some("done".to_string()), None, false),
            }
        }
        // `at` fires exactly once then finishes; `event` never reschedules on timer.
        "at" | "event" => (Some("done".to_string()), None, false),
        _ => (Some("done".to_string()), None, false),
    }
}

pub(crate) fn automation_apply_advance(id: &str, snapshot: &Value, now: i64, manual: bool, force_done: bool) {
    let (status, next, has_next) = automation_advance(snapshot, now, manual, force_done);
    automation_store_update(id, |obj| {
        if let Some(st) = status {
            obj.insert("status".to_string(), json!(st));
        }
        if has_next {
            if let Some(n) = next {
                obj.insert("nextDueAt".to_string(), json!(n));
            }
        } else {
            obj.remove("nextDueAt");
        }
        obj.insert(
            "time".to_string(),
            json!({
                "created": snapshot.pointer("/time/created").cloned().unwrap_or_else(|| json!(now)),
                "updated": now,
            }),
        );
    });
}

// --- bounded command execution (REVIEW2 blocking) ---
// Thread+channel timeout pattern mirroring `tools.rs` `run_bash`: a waiter
// thread polls `try_wait` and reports over mpsc; the caller waits with
// `recv_timeout` and kills the child on timeout. Reader threads drain the
// pipes fully (so the child never blocks on a full pipe) but retain at most
// CAPTURE_CAP_BYTES per stream, bounding memory while a command runs.
pub(crate) const CAPTURE_CAP_BYTES: usize = 100 * 1024;
pub(crate) const DEFAULT_SHELL_TIMEOUT_MS: u64 = 120_000;
pub(crate) const CODE_ACTION_TIMEOUT_MS: u64 = 30_000;

pub(crate) fn cap_output_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n(truncated)", &s[..end])
}

pub(crate) struct CapturedCommand {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: Option<i32>,
    timed_out: bool,
    spawn_error: Option<String>,
}

pub(crate) fn spawn_capped_reader<R>(reader: Option<R>, cap: usize) -> (std::sync::Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>)
where
    R: std::io::Read + Send + 'static,
{
    let buf = std::sync::Arc::new(Mutex::new(Vec::new()));
    let thread_buf = std::sync::Arc::clone(&buf);
    let handle = std::thread::spawn(move || {
        let Some(mut reader) = reader else { return };
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut b) = thread_buf.lock() {
                        let room = cap.saturating_sub(b.len());
                        if room > 0 {
                            let take = room.min(n);
                            b.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
        }
    });
    (buf, handle)
}

pub(crate) fn snapshot_buf(buf: &std::sync::Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buf.lock().map(|b| b.clone()).unwrap_or_default()
}

/// Blocking bounded capture; call via `tokio::task::spawn_blocking`.
/// `on_pid` fires right after spawn (shell_create stores it for delete-kill).
pub(crate) fn run_command_capped_blocking(
    program: &str,
    args: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
    on_pid: impl FnOnce(u32),
) -> CapturedCommand {
    let mut child = match std::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return CapturedCommand {
                stdout: Vec::new(),
                stderr: Vec::new(),
                code: None,
                timed_out: false,
                spawn_error: Some(e.to_string()),
            };
        }
    };
    on_pid(child.id());
    let (stdout_buf, stdout_thread) = spawn_capped_reader(child.stdout.take(), CAPTURE_CAP_BYTES);
    let (stderr_buf, stderr_thread) = spawn_capped_reader(child.stderr.take(), CAPTURE_CAP_BYTES);
    let child = std::sync::Arc::new(Mutex::new(child));
    let (tx, rx) = std::sync::mpsc::channel::<Result<Option<i32>, std::io::Error>>();
    let waiter_child = std::sync::Arc::clone(&child);
    std::thread::spawn(move || {
        let result = loop {
            let status = match waiter_child.lock() {
                Ok(mut guard) => guard.try_wait(),
                Err(_) => Err(std::io::Error::new(std::io::ErrorKind::Other, "child lock poisoned")),
            };
            match status {
                Ok(Some(status)) => break Ok(status.code()),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => break Err(e),
            }
        };
        let _ = tx.send(result);
    });
    // `timeout_ms == 0` means wait until the command exits (tools.rs semantics);
    // callers here always pass a positive deadline.
    let outcome = if timeout_ms == 0 {
        match rx.recv() {
            Ok(v) => Ok(v),
            Err(_) => Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
        }
    } else {
        rx.recv_timeout(std::time::Duration::from_millis(timeout_ms))
    };
    match outcome {
        Ok(Ok(code)) => {
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            CapturedCommand {
                stdout: snapshot_buf(&stdout_buf),
                stderr: snapshot_buf(&stderr_buf),
                code,
                timed_out: false,
                spawn_error: None,
            }
        }
        Ok(Err(e)) => CapturedCommand {
            stdout: snapshot_buf(&stdout_buf),
            stderr: snapshot_buf(&stderr_buf),
            code: None,
            timed_out: false,
            spawn_error: Some(e.to_string()),
        },
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(mut guard) = child.lock() {
                let _ = guard.kill();
                let _ = guard.wait();
            }
            // Do not join reader threads: grandchildren may keep pipes open.
            CapturedCommand {
                stdout: snapshot_buf(&stdout_buf),
                stderr: snapshot_buf(&stderr_buf),
                code: None,
                timed_out: true,
                spawn_error: None,
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => CapturedCommand {
            stdout: snapshot_buf(&stdout_buf),
            stderr: snapshot_buf(&stderr_buf),
            code: None,
            timed_out: false,
            spawn_error: Some("command waiter disconnected".to_string()),
        },
    }
}

pub(crate) fn captured_combined_text(cap: &CapturedCommand) -> String {
    let mut text = String::from_utf8_lossy(&cap.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&cap.stderr));
    cap_output_bytes(&text, CAPTURE_CAP_BYTES)
}

pub(crate) async fn execute_code_action(s: &crate::AppState, entry: &Value, code: &str) -> (bool, String, Option<Value>, bool) {
    // Returns (ok, output, state, done). Runs `bun -e` with a minimal tools shim
    // (tools.opencode.models) mirroring upstream Code Mode input/output shape.
    let total = s.registry.models_snapshot().len();
    let state_json = entry.get("state").map(|v| v.to_string()).unwrap_or_else(|| "null".to_string());
    let args_json = entry
        .pointer("/action/args")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "null".to_string());
    let runs = entry.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0);
    let mut script = String::new();
    script.push_str(&format!(
        "const tools = {{ opencode: {{ models: async () => ({{ total: {total}, models: [] }}) }} }};\n"
    ));
    script.push_str(&format!(
        "const input = {{ state: {state_json}, now: {}, runs: {runs}, args: {args_json} }};\n",
        crate::types::now_ms()
    ));
    script.push_str("(async () => { const __r = await (async () => {\n");
    script.push_str(code);
    script.push_str("\n})(); console.log('__AUTOMATION_RESULT__' + JSON.stringify(__r === undefined ? null : __r)); })().catch((e) => { console.error(e && e.stack ? e.stack : String(e)); process.exit(3); });\n");
    let directory = entry.get("directory").and_then(|v| v.as_str()).unwrap_or(&s.directory).to_owned();
    let bun_args = vec!["-e".to_string(), script];
    let joined = tokio::task::spawn_blocking(move || {
        run_command_capped_blocking("bun", &bun_args, std::path::Path::new(&directory), CODE_ACTION_TIMEOUT_MS, |_| {})
    })
    .await;
    let captured = match joined {
        Ok(c) => c,
        Err(e) => return (false, format!("failed to run code action: {e}"), None, false),
    };
    if let Some(e) = &captured.spawn_error {
        return (false, format!("failed to run code action: {e}"), None, false);
    }
    if captured.timed_out {
        let text = captured_combined_text(&captured);
        let text = if text.is_empty() {
            format!("(timeout after {CODE_ACTION_TIMEOUT_MS}ms, killed)")
        } else {
            format!("{text}\n(timeout after {CODE_ACTION_TIMEOUT_MS}ms, killed)")
        };
        return (false, text, None, false);
    }
    if captured.code == Some(0) {
        let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
        let mut result: Value = Value::Null;
        let mut logs: Vec<String> = Vec::new();
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("__AUTOMATION_RESULT__") {
                result = serde_json::from_str(rest).unwrap_or(Value::Null);
            } else {
                logs.push(line.to_string());
            }
        }
        let state = result.get("state").cloned();
        let done = result.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
        (true, logs.join("\n"), state, done)
    } else {
        (false, captured_combined_text(&captured).trim().to_string(), None, false)
    }
}

/// RAII claim on one automation id; released on drop (including early
/// returns and task cancellation).
pub(crate) struct AutomationRunGuard {
    id: String,
}

pub(crate) fn automation_claim(id: &str) -> Option<AutomationRunGuard> {
    let mut guard = AUTOMATIONS_RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if guard.iter().any(|running| running == id) {
        return None;
    }
    guard.push(id.to_owned());
    Some(AutomationRunGuard { id: id.to_owned() })
}

impl Drop for AutomationRunGuard {
    fn drop(&mut self) {
        let mut guard = AUTOMATIONS_RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|running| running != &self.id);
    }
}

/// Caller must hold an [`AutomationRunGuard`] for `snapshot["id"]`.
pub(crate) async fn execute_automation(s: &crate::AppState, snapshot: &Value, manual: bool) {
    let id = snapshot.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    if id.is_empty() {
        return;
    }
    let now = crate::types::now_ms();
    let due = snapshot.get("nextDueAt").and_then(|v| v.as_i64()).unwrap_or(now);
    let late = !manual && (now - due >= 60_000);
    let action = snapshot.get("action").cloned().unwrap_or(json!({}));
    let atype = action.get("type").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let pause_with = |reason: &str| {
        let reason = reason.to_owned();
        automation_store_update(&id.clone(), move |obj| {
            obj.insert("status".to_string(), json!("paused"));
            obj.insert("lastOutcome".to_string(), json!("failed"));
            obj.insert("lastOutput".to_string(), json!(reason));
            obj.insert(
                "time".to_string(),
                json!({"created": snapshot.pointer("/time/created").cloned().unwrap_or_else(|| json!(now)), "updated": now}),
            );
        });
    };
    match atype.as_str() {
        "prompt" => {
            let prompt = action.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let to = action.get("to").cloned().unwrap_or(json!({}));
            let (target_id, summary) = if let Some(sess) = to.get("session").and_then(|v| v.as_str()) {
                if !session_exists(s, sess) {
                    pause_with(&format!("Target session {sess} no longer exists"));
                    return;
                }
                (sess.to_owned(), format!("Prompted {sess}"))
            } else if let Some(subagent) = to.get("subagent").and_then(|v| v.as_str()) {
                let Some(owner) = snapshot.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned) else {
                    pause_with("The session that created this automation no longer exists");
                    return;
                };
                if !session_exists(s, &owner) {
                    pause_with("The session that created this automation no longer exists");
                    return;
                }
                let model_value = to.get("model").and_then(|v| v.as_str()).and_then(|m| {
                    let (base, _variant) = split_model_variant(m);
                    base.split_once('/').map(|(p, mid)| json!({"providerID": p, "id": mid}))
                });
                let created = s.engine.create_session_with(crate::session::CreateSessionInput {
                    parent_id: Some(owner.clone()),
                    location: None,
                    agent: Some(subagent.to_owned()),
                    model: model_value,
                    title: Some(snapshot.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned()),
                    metadata: None,
                    permissions: None,
                });
                match created {
                    Ok(info) => {
                        let child = info.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        crate::job::start_subagent(&s.engine, &s.jobs, &s.bus, &owner, &info);
                        (child.clone(), format!("Started subagent {child}"))
                    }
                    Err(_) => {
                        pause_with("Failed to start subagent session");
                        return;
                    }
                }
            } else {
                pause_with("Prompt action has no target");
                return;
            };
            // Enqueue the prompt (async model execution, failures surface as events).
            let engine = s.engine.clone();
            let jobs = s.jobs.clone();
            let prompt_text = prompt.clone();
            let target_clone = target_id.clone();
            tokio::spawn(async move {
                let result = engine
                    .run_prompt_supervised(&target_clone, prompt_text, Vec::new(), Vec::new())
                    .await;
                crate::job::finish_subagent(&engine, &jobs, &engine.bus, &target_clone, result.is_ok());
            });
            let runs = snapshot.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
            automation_store_update(&id, move |obj| {
                obj.insert("runCount".to_string(), json!(runs));
                obj.insert("lastRunAt".to_string(), json!(now));
                obj.insert("lastOutcome".to_string(), json!(if late { "late" } else { "fired" }));
                obj.insert("lastOutput".to_string(), json!(summary));
            });
            automation_apply_advance(&id, snapshot, now, manual, false);
        }
        "shell" => {
            let Some(owner) = snapshot.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned) else {
                pause_with("A shell action needs a session");
                return;
            };
            if !session_exists(s, &owner) {
                pause_with("The session that authorized this command no longer exists");
                return;
            }
            let command = action.get("command").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let directory = snapshot
                .get("directory")
                .and_then(|v| v.as_str())
                .unwrap_or(&s.directory)
                .to_owned();
            let shell_args = vec!["-c".to_string(), command];
            let joined = tokio::task::spawn_blocking(move || {
                run_command_capped_blocking(
                    "/bin/bash",
                    &shell_args,
                    std::path::Path::new(&directory),
                    DEFAULT_SHELL_TIMEOUT_MS,
                    |_| {},
                )
            })
            .await;
            let (text, ok) = match joined {
                Ok(cap) => {
                    if let Some(e) = &cap.spawn_error {
                        (format!("failed to run shell command: {e}"), false)
                    } else if cap.timed_out {
                        let t = captured_combined_text(&cap);
                        let t = if t.is_empty() {
                            format!("(timeout after {DEFAULT_SHELL_TIMEOUT_MS}ms, killed)")
                        } else {
                            format!("{t}\n(timeout after {DEFAULT_SHELL_TIMEOUT_MS}ms, killed)")
                        };
                        (format!("Exit code: unknown\n{t}"), false)
                    } else {
                        let code = cap.code;
                        let t = captured_combined_text(&cap);
                        (
                            format!(
                                "Exit code: {}\n{t}",
                                code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".into())
                            ),
                            code == Some(0),
                        )
                    }
                }
                Err(e) => (format!("failed to run shell command: {e}"), false),
            };
            let runs = snapshot.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
            let bounded: String = text.chars().take(32 * 1024).collect();
            automation_store_update(&id, move |obj| {
                obj.insert("runCount".to_string(), json!(runs));
                obj.insert("lastRunAt".to_string(), json!(now));
                obj.insert(
                    "lastOutcome".to_string(),
                    json!(if ok { if late { "late" } else { "fired" } } else { "failed" }),
                );
                obj.insert("lastOutput".to_string(), json!(bounded));
            });
            automation_apply_advance(&id, snapshot, now, manual, false);
        }
        "code" => {
            let Some(owner) = snapshot.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned) else {
                pause_with("The session that authorized this automation's tools no longer exists");
                return;
            };
            if !session_exists(s, &owner) {
                pause_with("The session that authorized this automation's tools no longer exists");
                return;
            }
            let code = action.get("code").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let (ok, output, state, done) = execute_code_action(s, snapshot, &code).await;
            let bounded: String = output.chars().take(32 * 1024).collect();
            if ok {
                let runs = snapshot.get("runCount").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
                automation_store_update(&id, move |obj| {
                    obj.insert("runCount".to_string(), json!(runs));
                    obj.insert("lastRunAt".to_string(), json!(now));
                    obj.insert("lastOutcome".to_string(), json!(if late { "late" } else { "fired" }));
                    if !bounded.is_empty() {
                        obj.insert("lastOutput".to_string(), json!(bounded));
                    }
                    if let Some(st) = state {
                        obj.insert("state".to_string(), st);
                    }
                    obj.insert("_failures".to_string(), json!(0));
                });
                automation_apply_advance(&id, snapshot, now, manual, done);
            } else {
                let failures = snapshot.get("_failures").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
                automation_store_update(&id, move |obj| {
                    obj.insert("_failures".to_string(), json!(failures));
                    obj.insert("lastRunAt".to_string(), json!(now));
                    obj.insert("lastOutcome".to_string(), json!("failed"));
                    obj.insert("lastOutput".to_string(), json!(bounded));
                });
                automation_apply_advance(&id, snapshot, now, manual, false);
            }
        }
        _ => {}
    }
}

pub(crate) async fn tick_automations(s: &crate::AppState) {
    // The global tick lock only serializes selection/claim plus the cheap
    // expired/disabled transitions. Long shell/code/model actions execute in
    // detached per-id tasks after the lock is released, so one slow action
    // never blocks other due automations or API requests.
    let mut claimed: Vec<(AutomationRunGuard, Value)> = Vec::new();
    let mut changed_ids: Vec<String> = Vec::new();
    {
        let _tick_guard = AUTOMATION_TICK_LOCK.lock().await;
        let now = crate::types::now_ms();
        let due_ids: Vec<String> = lock_automations()
            .iter()
            .filter(|e| {
                e.get("status").and_then(|v| v.as_str()) == Some("active")
                    && e.get("nextDueAt").and_then(|v| v.as_i64()).is_some_and(|d| d <= now)
            })
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_owned))
            .collect();
        for id in due_ids {
            // Claim per automation; selection isn't admission because a manual
            // run, pause or delete may race the tick.
            let Some(run_guard) = automation_claim(&id) else {
                continue;
            };
            let entry = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned();
            let Some(entry) = entry else {
                continue;
            };
            let now = crate::types::now_ms();
            if entry.get("status").and_then(|v| v.as_str()) != Some("active") {
                continue;
            }
            let Some(due_at) = entry.get("nextDueAt").and_then(|v| v.as_i64()) else {
                continue;
            };
            if due_at > now {
                continue;
            }
            // Event automations are driven by MCP watches, never by the timer.
            if entry.pointer("/trigger/type").and_then(|v| v.as_str()) == Some("event") {
                continue;
            }
            let expires = entry.get("expires").and_then(|v| v.as_i64());
            if expires.is_some_and(|e| now > e) && now - due_at >= 60_000 {
                automation_store_update(&id, move |obj| {
                    obj.insert("status".to_string(), json!("done"));
                    obj.insert("lastOutcome".to_string(), json!("expired"));
                    obj.remove("nextDueAt");
                    obj.insert(
                        "time".to_string(),
                        json!({"created": entry.pointer("/time/created").cloned().unwrap_or_else(|| json!(now)), "updated": now}),
                    );
                });
                changed_ids.push(id);
                continue;
            }
            let directory = entry.get("directory").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            if !directory.is_empty() && !automations_enabled(&directory) {
                let already_disabled = entry.get("lastOutcome").and_then(|v| v.as_str()) == Some("disabled");
                if !already_disabled {
                    automation_store_update(&id, move |obj| {
                        obj.insert("lastOutcome".to_string(), json!("disabled"));
                    });
                    changed_ids.push(id);
                }
                continue;
            }
            claimed.push((run_guard, entry));
        }
    }
    if !changed_ids.is_empty() {
        persist_automations_by_id(&s.engine.db, &changed_ids);
    }
    for (run_guard, entry) in claimed {
        let state = s.clone();
        tokio::spawn(async move {
            let _run_guard = run_guard;
            execute_automation(&state, &entry, false).await;
            let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if !id.is_empty() {
                persist_automation_by_id(&state.engine.db, id);
            }
        });
    }
}

/// Spawns the background automation scheduler. Wakes on a bounded interval,
/// runs `tick_automations`, and is aborted by the server on shutdown.
pub fn spawn_automation_scheduler(state: crate::AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(AUTOMATION_SCHEDULER_INTERVAL_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            tick_automations(&state).await;
        }
    })
}

#[cfg(test)]
mod automation_trigger_tests {
    use super::*;

    #[test]
    fn at_trigger_advances_to_done_once() {
        let entry = json!({
            "id": "aut_at",
            "trigger": {"type": "at", "at": "in 1 second"},
            "status": "active",
            "nextDueAt": 10_000
        });
        assert_eq!(
            automation_advance(&entry, 10_000, false, false),
            (Some("done".to_string()), None, false)
        );
        // Manual run leaves the schedule untouched.
        assert_eq!(automation_advance(&entry, 10_000, true, false), (None, Some(10_000), true));
    }

    #[test]
    fn every_trigger_skips_missed_slots_and_honors_expires() {
        let entry = json!({
            "id": "aut_every",
            "trigger": {"type": "every", "every": "1 minute"},
            "status": "active",
            "nextDueAt": 60_000
        });
        assert_eq!(automation_advance(&entry, 60_000, false, false), (None, Some(120_000), true));
        let missed = json!({
            "id": "aut_every",
            "trigger": {"type": "every", "every": "1 minute"},
            "status": "active",
            "nextDueAt": 1_000,
            "expires": 130_000
        });
        assert_eq!(automation_advance(&missed, 120_000, false, false), (None, Some(121_000), true));
        let expiring = json!({
            "id": "aut_every",
            "trigger": {"type": "every", "every": "1 minute"},
            "status": "active",
            "nextDueAt": 1_000,
            "expires": 100_000
        });
        assert_eq!(
            automation_advance(&expiring, 130_000, false, false),
            (Some("done".to_string()), None, false)
        );
    }

    #[test]
    fn cron_trigger_advances_to_next_slot() {
        // 2026-01-01T00:01:01Z -> next minute boundary 00:02:00Z.
        let now = 1_767_225_600_000 + 61_000;
        let entry = json!({
            "id": "aut_cron",
            "trigger": {"type": "cron", "cron": "* * * * *"},
            "status": "active",
            "nextDueAt": now
        });
        assert_eq!(
            automation_advance(&entry, now, false, false),
            (None, Some(1_767_225_600_000 + 120_000), true)
        );
    }

    #[test]
    fn event_trigger_never_fires_from_timer_advance() {
        let entry = json!({
            "id": "aut_event",
            "trigger": {"type": "event", "server": "ci", "event": "build.changed"},
            "status": "active"
        });
        assert_eq!(
            automation_advance(&entry, 10_000, false, false),
            (Some("done".to_string()), None, false)
        );
    }

    fn unique_automation_id(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("aut_test_{label}_{}_{nanos}", std::process::id())
    }

    #[test]
    fn persist_changed_ids_refreshes_latest_and_never_resurrects_deleted() {
        let db = crate::storage::Db::in_memory().expect("in-memory db");
        let kept_id = unique_automation_id("kept");
        let untouched_id = unique_automation_id("untouched");
        let deleted_id = unique_automation_id("deleted");
        let make = |id: &str, status: &str| {
            json!({
                "id": id,
                "name": id,
                "projectID": "global",
                "directory": "/tmp",
                "trigger": {"type": "every", "every": "1 hour"},
                "tz": "UTC",
                "action": {"type": "shell", "command": "true"},
                "status": status,
                "runCount": 0,
                "time": {"created": 1, "updated": 1},
            })
        };
        insert_automation_persisted(&db, make(&kept_id, "active"));
        insert_automation_persisted(&db, make(&untouched_id, "active"));
        insert_automation_persisted(&db, make(&deleted_id, "active"));

        // Mutation in memory only; persistence picks up the current value.
        automation_store_update(&kept_id, |obj| {
            obj.insert("status".to_string(), json!("paused"));
            obj.insert("runCount".to_string(), json!(7));
        });
        // Changed id list includes a deleted id and omits an untouched id: only
        // the live kept entry is written, never the tombstoned one.
        persist_automations_by_id(&db, &[kept_id.clone(), deleted_id.clone()]);
        let stored = db.get_automation(&kept_id).unwrap().expect("kept row");
        assert_eq!(stored["status"], "paused");
        assert_eq!(stored["runCount"], 7);
        assert!(db.get_automation(&untouched_id).unwrap().is_some());

        delete_automation_persisted(&db, &deleted_id);
        assert!(db.get_automation(&deleted_id).unwrap().is_none());
        // A late tick persistence for an id deleted concurrently must not
        // resurrect the durable row.
        persist_automations_by_id(&db, &[deleted_id.clone()]);
        assert!(db.get_automation(&deleted_id).unwrap().is_none());

        delete_automation_persisted(&db, &kept_id);
        delete_automation_persisted(&db, &untouched_id);
        assert!(lock_automations().iter().all(|entry| {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            id != kept_id && id != untouched_id && id != deleted_id
        }));
    }

    #[test]
    fn persist_and_delete_race_converges_without_resurrection() {
        let db = std::sync::Arc::new(crate::storage::Db::in_memory().expect("in-memory db"));
        let id = unique_automation_id("race");
        insert_automation_persisted(
            &db,
            json!({
                "id": id,
                "name": "race",
                "status": "active",
                "runCount": 0,
            }),
        );
        let writer_db = std::sync::Arc::clone(&db);
        let writer_id = id.clone();
        let writer = std::thread::spawn(move || {
            for run in 1..=300 {
                automation_store_update(&writer_id, |obj| {
                    obj.insert("runCount".to_string(), json!(run));
                });
                persist_automation_by_id(&writer_db, &writer_id);
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(1));
        delete_automation_persisted(&db, &id);
        writer.join().expect("writer thread");
        assert!(db.get_automation(&id).unwrap().is_none(), "delete must win over later persist");
        assert!(
            lock_automations()
                .iter()
                .all(|entry| entry.get("id").and_then(Value::as_str) != Some(id.as_str()))
        );
    }
}

pub(crate) async fn automation_create(State(s): State<crate::AppState>, body: axum::body::Bytes) -> impl IntoResponse {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return automation_invalid("request body must be a JSON object"),
    };
    // Schema-level validation first (framework decode precedes the handler upstream).
    let Some(name) = parsed.get("name").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) else {
        return automation_invalid("name is required and must be a non-empty string");
    };
    let name = name.to_owned();
    let Some(trigger) = parsed.get("trigger").and_then(|v| v.as_object()) else {
        return automation_invalid("trigger is required and must be an object");
    };
    let Some(ttype) = trigger.get("type").and_then(|v| v.as_str()) else {
        return automation_invalid("trigger.type is required");
    };
    if !matches!(ttype, "at" | "every" | "cron" | "event") {
        return automation_invalid(&format!("Unknown trigger type: {ttype}"));
    }
    let ttype = ttype.to_owned();
    let trigger_json = parsed.get("trigger").cloned().unwrap_or(json!({}));
    match ttype.as_str() {
        "at" if trigger.get("at").and_then(|v| v.as_str()).is_none() => {
            return automation_invalid("trigger.at is required and must be a string");
        }
        "every" if trigger.get("every").and_then(|v| v.as_str()).is_none() => {
            return automation_invalid("trigger.every is required and must be a string");
        }
        "cron" if trigger.get("cron").and_then(|v| v.as_str()).is_none() => {
            return automation_invalid("trigger.cron is required and must be a string");
        }
        "event" => {
            if trigger.get("server").and_then(|v| v.as_str()).is_none() || trigger.get("event").and_then(|v| v.as_str()).is_none() {
                return automation_invalid("event trigger requires server and event");
            }
        }
        _ => {}
    }
    let Some(action) = parsed.get("action").and_then(|v| v.as_object()) else {
        return automation_invalid("action is required and must be an object");
    };
    let Some(atype) = action.get("type").and_then(|v| v.as_str()) else {
        return automation_invalid("action.type is required");
    };
    if !matches!(atype, "prompt" | "code" | "shell") {
        return automation_invalid(&format!("Unknown action type: {atype}"));
    }
    let atype = atype.to_owned();
    let action_json = parsed.get("action").cloned().unwrap_or(json!({}));
    // Prompt target exclusivity is schema-level (Target union).
    if atype == "prompt" {
        if action.get("prompt").and_then(|v| v.as_str()).is_none_or(|p| p.is_empty()) {
            return automation_invalid("prompt is required and must be a non-empty string");
        }
        if let Some(to) = action.get("to") {
            let Some(to_obj) = to.as_object() else {
                return automation_invalid("action.to must be an object");
            };
            let has_session = to_obj.contains_key("session") && !to_obj["session"].is_null();
            let has_subagent = to_obj.contains_key("subagent") && !to_obj["subagent"].is_null();
            if has_session && has_subagent {
                return automation_invalid("action.to must name either a session or a subagent, not both");
            }
            if !has_session && !has_subagent {
                return automation_invalid("action.to must name a session or a subagent");
            }
            if let Some(model) = to_obj.get("model") {
                match model.as_str() {
                    Some(m)
                        if {
                            let (base, variant) = split_model_variant(m);
                            base.split_once('/')
                                .is_some_and(|(p, mid)| !p.is_empty() && !mid.is_empty() && !p.contains('#'))
                                && variant.is_none_or(|v| !v.is_empty())
                        } => {}
                    _ => return automation_invalid("action.to.model must be \"providerID/modelID[#variant]\""),
                }
            }
        }
    }
    if atype == "code" && action.get("code").and_then(|v| v.as_str()).is_none_or(|c| c.is_empty()) {
        return automation_invalid("code is required and must be a non-empty string");
    }
    if atype == "shell" && action.get("command").and_then(|v| v.as_str()).is_none_or(|c| c.is_empty()) {
        return automation_invalid("command is required and must be a non-empty string");
    }

    // Owner session, directory, enabled (core create order).
    let session_id = parsed.get("sessionID").and_then(|v| v.as_str()).map(str::to_owned);
    let mut owner_info: Option<Value> = None;
    if let Some(sid) = &session_id {
        match session_info(&s, sid) {
            Some(info) => owner_info = Some(info),
            None => {
                return err_status(
                    StatusCode::NOT_FOUND,
                    crate::types::err_body(
                        "SessionNotFoundError",
                        &format!("Session not found: {sid}"),
                        vec![("sessionID", json!(sid))],
                    ),
                );
            }
        }
    }
    let directory = match &owner_info {
        Some(info) => session_directory(info).unwrap_or_else(|| s.directory.clone()),
        None => parsed
            .get("directory")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| s.directory.clone())),
    };
    if !std::path::Path::new(&directory).is_absolute() {
        return automation_invalid(&format!("Directory must be an absolute path: {directory}"));
    }
    if !std::path::Path::new(&directory).exists() {
        return automation_invalid(&format!("Directory does not exist: {directory}"));
    }
    if !automations_enabled(&directory) {
        return automation_forbidden(AUTOMATIONS_DISABLED_MSG);
    }

    let now = crate::types::now_ms();
    // Event watches require a local tool-call invocation; stateless HTTP cannot provide one.
    if ttype == "event" {
        return automation_invalid("Create an event automation from a tool call in a local session");
    }
    // First due time + trigger validation.
    let (next_due, every_ms): (Option<i64>, i64) = match ttype.as_str() {
        "at" => {
            let at = trigger_json.get("at").and_then(|v| v.as_str()).unwrap_or("");
            let Some(ts) = parse_time_ms(at, now) else {
                return automation_invalid(&format!("Invalid time: {at}"));
            };
            if ts <= now {
                return automation_invalid(&format!("Time is in the past: {at}"));
            }
            (Some(ts), 0)
        }
        "every" => {
            let every = trigger_json.get("every").and_then(|v| v.as_str()).unwrap_or("");
            let Some(ms) = parse_duration_ms(every) else {
                return automation_invalid(&format!("Invalid duration: {every}"));
            };
            if ms <= 0 {
                return automation_invalid(&format!("Duration must be positive: {every}"));
            }
            let minimum = if atype == "code" { 15_000 } else { 60_000 };
            if ms < minimum {
                return automation_invalid(if atype == "code" {
                    "every must be at least 15 seconds"
                } else {
                    "every must be at least 1 minute"
                });
            }
            (Some(now + ms), ms)
        }
        "cron" => {
            let cron = trigger_json.get("cron").and_then(|v| v.as_str()).unwrap_or("");
            match cron_next(cron, now) {
                Some(n) => (Some(n), 0),
                None => return automation_invalid("Invalid cron expression"),
            }
        }
        _ => (None, 0),
    };
    let _ = every_ms;
    let expires_ms: Option<i64> = match parsed.get("expires") {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) => match parse_time_ms(e, now) {
            Some(ts) => Some(ts),
            None => return automation_invalid(&format!("Invalid time: {e}")),
        },
        Some(_) => return automation_invalid("expires must be a string"),
    };
    if let Some(exp) = expires_ms {
        let first = next_due.unwrap_or(now);
        if first > exp {
            return automation_invalid("The automation expires before it first runs");
        }
    }

    // Resolve + authorize the action.
    let stored_action: Value = match atype.as_str() {
        "prompt" => {
            let prompt_text = action_json.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let to_in = action_json.get("to").cloned();
            let to: Value = match &to_in {
                Some(to_v) => {
                    if let Some(sess) = to_v.get("session").and_then(|v| v.as_str()) {
                        if !session_exists(&s, sess) {
                            return err_status(
                                StatusCode::NOT_FOUND,
                                crate::types::err_body(
                                    "SessionNotFoundError",
                                    &format!("Session not found: {sess}"),
                                    vec![("sessionID", json!(sess))],
                                ),
                            );
                        }
                        json!({"session": sess})
                    } else if let Some(sub) = to_v.get("subagent").and_then(|v| v.as_str()) {
                        if owner_info.is_none() {
                            return automation_invalid("A prompt to a subagent needs a session to be its parent");
                        }
                        if matches!(
                            permission_effect_for_dir(&directory, "subagent").as_deref(),
                            Some("ask") | Some("deny")
                        ) {
                            return automation_invalid(&format!("Cannot start subagent {sub}: permission denied"));
                        }
                        let mut obj = json!({"subagent": sub});
                        if let Some(m) = to_v.get("model") {
                            if let Some(o) = obj.as_object_mut() {
                                o.insert("model".to_string(), m.clone());
                            }
                        }
                        obj
                    } else {
                        return automation_invalid("action.to must name a session or a subagent");
                    }
                }
                None => match &session_id {
                    Some(sid) => json!({"session": sid}),
                    None => {
                        return automation_invalid("A prompt action needs `to` when there is no session");
                    }
                },
            };
            json!({"type": "prompt", "prompt": prompt_text, "to": to})
        }
        "shell" => {
            if owner_info.is_none() {
                return automation_invalid("A shell action needs a session");
            }
            if matches!(
                permission_effect_for_dir(&directory, "shell").as_deref(),
                Some("ask") | Some("deny")
            ) {
                return automation_forbidden("Permission denied for shell");
            }
            json!({"type": "shell", "command": action_json.get("command").cloned().unwrap_or(Value::Null)})
        }
        "code" => {
            if owner_info.is_none() {
                return automation_invalid("A code action needs a session");
            }
            let code_text = action_json.get("code").and_then(|v| v.as_str()).unwrap_or("");
            let tools = scan_code_tools(code_text);
            const FORBIDDEN_TOOLS: [&str; 5] = [
                "automation.create",
                "automation.pause",
                "automation.resume",
                "automation.delete",
                "opencode.session.move",
            ];
            if let Some(bad) = tools.iter().find(|t| FORBIDDEN_TOOLS.contains(&t.as_str())) {
                return automation_invalid(&format!("Tool {bad} cannot be used inside an automation"));
            }
            let mut checked: Vec<String> = vec!["execute".to_string()];
            checked.extend(tools.iter().cloned());
            if code_text.contains("fetch") {
                checked.push("webfetch".to_string());
            }
            if code_text.contains("Bun") {
                checked.push("read".to_string());
            }
            for item in &checked {
                if matches!(permission_effect_for_dir(&directory, item).as_deref(), Some("ask") | Some("deny")) {
                    return automation_forbidden(&format!("Permission denied for {item}"));
                }
            }
            let mut obj = json!({"type": "code", "code": code_text});
            if let Some(args) = action_json.get("args") {
                if let Some(o) = obj.as_object_mut() {
                    o.insert("args".to_string(), args.clone());
                }
            }
            obj
        }
        _ => unreachable!(),
    };

    let project_id = owner_info
        .as_ref()
        .and_then(|i| i.get("projectID").and_then(|v| v.as_str()).map(str::to_owned))
        .unwrap_or_else(|| "global".to_string());
    let tz = trigger_json
        .get("tz")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| {
            dir_config_raw(&directory)
                .get("timezone")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "UTC".to_string());
    let mut entry = json!({
        "id": crate::types::gen_id("aut"),
        "name": name,
        "projectID": project_id,
        "directory": directory,
        "trigger": trigger_json,
        "tz": tz,
        "action": stored_action,
        "status": "active",
        "runCount": 0,
        "time": {"created": now, "updated": now},
    });
    if let Some(sid) = &session_id {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("sessionID".to_string(), json!(sid));
        }
    }
    if let Some(exp) = expires_ms {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("expires".to_string(), json!(exp));
        }
    }
    if let Some(due) = next_due {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("nextDueAt".to_string(), json!(due));
        }
    }
    let out = automation_info(&entry);
    insert_automation_persisted(&s.engine.db, entry);
    Json(json!({"data": out})).into_response()
}

pub(crate) async fn automation_list(State(s): State<crate::AppState>, Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    tick_automations(&s).await;
    let session_filter = q.get("sessionID").cloned();
    let directory_filter = q.get("directory").cloned();
    if let Some(sid) = &session_filter {
        match session_info(&s, sid) {
            None => {
                return err_status(
                    StatusCode::NOT_FOUND,
                    crate::types::err_body(
                        "SessionNotFoundError",
                        &format!("Session not found: {sid}"),
                        vec![("sessionID", json!(sid))],
                    ),
                )
                .into_response();
            }
            Some(info) => {
                if let Some(dir) = session_directory(&info) {
                    if !automations_enabled(&dir) {
                        return automation_forbidden(AUTOMATIONS_DISABLED_MSG).into_response();
                    }
                }
            }
        }
    }
    if let Some(dir) = &directory_filter {
        if !std::path::Path::new(dir).is_absolute() {
            return automation_invalid(&format!("Directory must be an absolute path: {dir}")).into_response();
        }
        if !automations_enabled(dir) {
            return automation_forbidden(AUTOMATIONS_DISABLED_MSG).into_response();
        }
    }
    let data: Vec<Value> = lock_automations()
        .iter()
        .filter(|e| {
            if let Some(sid) = &session_filter {
                if e.get("sessionID").and_then(|v| v.as_str()) != Some(sid.as_str()) {
                    return false;
                }
            }
            if let Some(dir) = &directory_filter {
                if e.get("directory").and_then(|v| v.as_str()) != Some(dir.as_str()) {
                    return false;
                }
            }
            let row_dir = e.get("directory").and_then(|v| v.as_str()).unwrap_or("");
            automations_enabled(row_dir)
        })
        .map(automation_info)
        .collect();
    Json(json!({"data": data})).into_response()
}

pub(crate) async fn automation_get(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    tick_automations(&s).await;
    match automation_find_visible(&id) {
        Ok(entry) => Json(json!({"data": automation_info(&entry)})).into_response(),
        Err(resp) => resp.into_response(),
    }
}

pub(crate) async fn automation_pause(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(entry) => {
            let now = crate::types::now_ms();
            if entry.get("status").and_then(|v| v.as_str()) == Some("active") {
                let created = entry.pointer("/time/created").cloned().unwrap_or_else(|| json!(now));
                automation_store_update(&id, move |obj| {
                    obj.insert("status".to_string(), json!("paused"));
                    obj.insert("time".to_string(), json!({"created": created, "updated": now}));
                });
            }
            persist_automation_by_id(&s.engine.db, &id);
            let updated = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(entry);
            Json(json!({"data": automation_info(&updated)})).into_response()
        }
    }
}

pub(crate) async fn automation_resume(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    tick_automations(&s).await;
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(entry) => {
            let now = crate::types::now_ms();
            if entry.get("status").and_then(|v| v.as_str()) == Some("paused") {
                let expires = entry.get("expires").and_then(|v| v.as_i64());
                let trigger_type = entry.pointer("/trigger/type").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let next_due = entry.get("nextDueAt").and_then(|v| v.as_i64());
                if expires.is_some_and(|e| now > e) {
                    automation_store_update(&id, move |obj| {
                        obj.insert("status".to_string(), json!("done"));
                        obj.remove("nextDueAt");
                    });
                } else {
                    // Recompute a missed repeating slot; keep a missed `at` due for one late run.
                    let following = match (trigger_type.as_str(), next_due) {
                        ("every", Some(due)) if due <= now => {
                            let every_ms = entry
                                .pointer("/trigger/every")
                                .and_then(|v| v.as_str())
                                .and_then(parse_duration_ms)
                                .filter(|ms| *ms > 0);
                            every_ms.map(|ms| due + ((now - due) / ms + 1) * ms)
                        }
                        ("cron", _) => entry
                            .pointer("/trigger/cron")
                            .and_then(|v| v.as_str())
                            .and_then(|c| cron_next(c, now)),
                        _ => next_due,
                    };
                    let done =
                        trigger_type != "event" && (following.is_none() || expires.is_some_and(|e| following.is_some_and(|n| n > e)));
                    let created_at = entry.pointer("/time/created").cloned().unwrap_or_else(|| json!(now));
                    automation_store_update(&id, move |obj| {
                        obj.insert("status".to_string(), json!(if done { "done" } else { "active" }));
                        match following {
                            Some(n) if !done => {
                                obj.insert("nextDueAt".to_string(), json!(n));
                            }
                            _ => {
                                obj.remove("nextDueAt");
                            }
                        }
                        obj.insert("_failures".to_string(), json!(0));
                        obj.insert(
                            "time".to_string(),
                            json!({
                                "created": created_at,
                                "updated": now,
                            }),
                        );
                    });
                }
            }
            persist_automation_by_id(&s.engine.db, &id);
            let updated = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(entry);
            Json(json!({"data": automation_info(&updated)})).into_response()
        }
    }
}

pub(crate) async fn automation_run(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(entry) => {
            if entry.get("status").and_then(|v| v.as_str()) != Some("active") {
                return automation_invalid("Resume the automation before running it").into_response();
            }
            if entry.pointer("/trigger/type").and_then(|v| v.as_str()) == Some("event") {
                return automation_invalid("An event automation runs only when its event arrives").into_response();
            }
            let Some(_run_guard) = automation_claim(&id) else {
                return automation_invalid("Automation is already running").into_response();
            };
            // Re-read after claiming so a scheduler run that just finished is reflected.
            let fresh = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(entry);
            if fresh.get("status").and_then(|v| v.as_str()) != Some("active") {
                return automation_invalid("Resume the automation before running it").into_response();
            }
            execute_automation(&s, &fresh, true).await;
            persist_automation_by_id(&s.engine.db, &id);
            let updated = lock_automations()
                .iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                .cloned()
                .unwrap_or(fresh);
            Json(json!({"data": automation_info(&updated)})).into_response()
        }
    }
}

pub(crate) async fn automation_delete(State(s): State<crate::AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match automation_find_visible(&id) {
        Err(resp) => resp.into_response(),
        Ok(_) => {
            delete_automation_persisted(&s.engine.db, &id);
            StatusCode::NO_CONTENT.into_response()
        }
    }
}

//! Minimal MCP spawn-on-location-load runtime.
//!
//! On first load of a location (hooked in `routes_misc::fs_list`), spawn
//! each `type: "local"` server from the merged config once per
//! `(directory, name)`: write the `initialize` handshake plus
//! `notifications/initialized`, then keep the child (and its stdin) alive
//! in a static map so later loads dedupe via `try_wait`. Spawn/handshake
//! failures warn only and never fail the triggering request. No request
//! routing to servers yet (no tools/list, calls, or shutdown).

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write as _,
    process::{Child, ChildStdin, Command, Stdio},
    sync::Mutex,
};

struct LiveMcp {
    child: Child,
    // Kept open for the child's lifetime: servers exit on stdin EOF.
    #[allow(dead_code)]
    stdin: Option<ChildStdin>,
}

static LIVE_MCP: std::sync::LazyLock<Mutex<HashMap<(String, String), LiveMcp>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Local MCP servers of a merged config as sorted `(name, command)` pairs.
///
/// Primary shape is the `mcp.servers` map; when it is absent (or not an
/// object) the legacy direct `mcp` map is used, skipping non-object
/// entries. Only `type: "local"` servers with a non-empty all-string
/// `command` and `disabled` not `true` qualify; remote and malformed
/// entries are skipped.
fn local_mcp_servers(cfg: &Value) -> Vec<(String, Vec<String>)> {
    let Some(mcp) = cfg.get("mcp").and_then(Value::as_object) else {
        return Vec::new();
    };
    let map = mcp.get("servers").and_then(Value::as_object).unwrap_or(mcp);
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (name, server) in map {
        if !server.is_object() {
            continue;
        }
        if server.get("type").and_then(Value::as_str) != Some("local") {
            continue;
        }
        if server.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(command) = server.get("command").and_then(Value::as_array) else {
            continue;
        };
        if command.is_empty() {
            continue;
        }
        let mut parts: Vec<String> = Vec::with_capacity(command.len());
        let mut valid = true;
        for part in command {
            match part.as_str() {
                Some(s) => parts.push(s.to_string()),
                None => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid || parts.first().is_some_and(|prog| prog.is_empty()) {
            continue;
        }
        out.push((name.clone(), parts));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn handshake_lines() -> [String; 2] {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "opencode-rust", "version": "0.1.0"}
        }
    });
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    [format!("{initialize}\n"), format!("{initialized}\n")]
}

/// Spawn every configured local MCP server for `dir` that is not already
/// running. Reads the merged config via
/// [`crate::config::base_config_for`] (absolute directories only, as
/// server locations are). Failures warn only.
pub fn ensure_mcp_for_location(dir: &str) {
    if dir.is_empty() {
        return;
    }
    let cfg = crate::config::base_config_for(dir);
    for (name, command) in local_mcp_servers(&cfg) {
        ensure_one(dir, &name, &command);
    }
}

fn ensure_one(dir: &str, name: &str, command: &[String]) {
    let key = (dir.to_string(), name.to_string());
    let mut live = LIVE_MCP.lock().unwrap_or_else(|e| e.into_inner());
    let status = match live.get_mut(&key) {
        Some(entry) => Some(entry.child.try_wait()),
        None => None,
    };
    if let Some(result) = status {
        match result {
            Ok(None) => return,
            Ok(Some(_)) => {
                live.remove(&key);
            }
            Err(err) => {
                tracing::warn!("mcp_runtime: try_wait failed for {name} in {dir}: {err}");
                live.remove(&key);
            }
        }
    }
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!("mcp_runtime: failed to spawn {name} ({}) in {dir}: {err}", command[0]);
            return;
        }
    };
    let mut stdin = child.stdin.take();
    if let Some(handle) = stdin.as_mut() {
        for line in handshake_lines() {
            if let Err(err) = handle.write_all(line.as_bytes()) {
                tracing::warn!("mcp_runtime: failed to write initialize to {name} in {dir}: {err}");
                break;
            }
        }
        let _ = handle.flush();
    }
    live.insert(key, LiveMcp { child, stdin });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_servers_map_local_only() {
        let cfg = json!({"mcp": {"servers": {
            "alpha": {"type": "local", "command": ["/bin/cat", "-u"]},
            "remote": {"type": "remote", "url": "https://example.invalid"},
            "off": {"type": "local", "command": ["/bin/cat"], "disabled": true},
            "empty": {"type": "local", "command": []},
            "mixed": {"type": "local", "command": ["/bin/cat", 3]},
            "str": "nope"
        }}});
        assert_eq!(
            local_mcp_servers(&cfg),
            vec![("alpha".to_string(), vec!["/bin/cat".to_string(), "-u".to_string()])]
        );
    }

    #[test]
    fn parses_legacy_mcp_map_excluding_non_objects() {
        let cfg = json!({"mcp": {
            "alpha": {"type": "local", "command": ["/bin/cat"]},
            "remote": {"type": "remote", "url": "https://example.invalid"},
            "off": {"type": "local", "command": ["/bin/cat"], "disabled": true},
            "str": "nope",
            "num": 42
        }});
        assert_eq!(local_mcp_servers(&cfg), vec![("alpha".to_string(), vec!["/bin/cat".to_string()])]);
    }

    #[test]
    fn servers_map_takes_precedence_over_legacy_map() {
        let cfg = json!({"mcp": {
            "servers": {"new": {"type": "local", "command": ["/bin/cat"]}},
            "legacy": {"type": "local", "command": ["/bin/cat"]}
        }});
        assert_eq!(local_mcp_servers(&cfg), vec![("new".to_string(), vec!["/bin/cat".to_string()])]);

        let empty = json!({"mcp": {
            "servers": {},
            "legacy": {"type": "local", "command": ["/bin/cat"]}
        }});
        assert!(local_mcp_servers(&empty).is_empty());
        assert!(local_mcp_servers(&json!({})).is_empty());
        assert!(local_mcp_servers(&json!({"mcp": "nope"})).is_empty());
    }

    #[test]
    fn handshake_is_initialize_then_initialized() {
        let lines = handshake_lines();
        let init: Value = serde_json::from_str(lines[0].trim()).expect("initialize parses");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["params"]["capabilities"], json!({}));
        assert_eq!(init["params"]["clientInfo"]["name"], "opencode-rust");
        assert_eq!(init["params"]["clientInfo"]["version"], "0.1.0");
        let initialized: Value = serde_json::from_str(lines[1].trim()).expect("initialized parses");
        assert_eq!(initialized["method"], "notifications/initialized");
        assert!(initialized.get("id").is_none());
    }

    fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("opencode-rust-mcp-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn start_lines(count: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(count)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).map(str::to_owned).collect())
            .unwrap_or_default()
    }

    fn wait_for_starts(count: &std::path::Path, expected: usize) -> Vec<String> {
        for _ in 0..200 {
            let lines = start_lines(count);
            if lines.len() >= expected {
                return lines;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        start_lines(count)
    }

    fn live_pid(dir: &str, name: &str) -> Option<u32> {
        let live = LIVE_MCP.lock().unwrap_or_else(|e| e.into_inner());
        live.get(&(dir.to_string(), name.to_string())).map(|entry| entry.child.id())
    }

    fn kill_child_keep_entry(dir: &str, name: &str) {
        let mut live = LIVE_MCP.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = live.get_mut(&(dir.to_string(), name.to_string())) {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        }
    }

    fn cleanup(dir_str: &str, name: &str, root: &std::path::Path) {
        if let Some(mut entry) = LIVE_MCP
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(dir_str.to_string(), name.to_string()))
        {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn spawns_once_per_location_and_respawns_after_exit() {
        let root = unique_temp_dir("dedupe");
        let dir_str = root.display().to_string();
        let script = root.join("counter.sh");
        let count = root.join("starts.txt");
        std::fs::write(&script, "echo $$ >> \"$1\"\ncat >/dev/null\n").expect("write script");
        let cfg = json!({"mcp": {"servers": {"counter": {
            "type": "local",
            "command": ["/bin/sh", script.display().to_string(), count.display().to_string()]
        }}}});
        std::fs::write(root.join("opencode.json"), cfg.to_string()).expect("write config");

        ensure_mcp_for_location(&dir_str);
        let lines = wait_for_starts(&count, 1);
        assert_eq!(lines.len(), 1, "first ensure should spawn exactly once");
        let pid = live_pid(&dir_str, "counter").expect("child tracked");
        assert_eq!(lines[0], pid.to_string());

        ensure_mcp_for_location(&dir_str);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(start_lines(&count).len(), 1, "second ensure must not respawn");
        assert_eq!(live_pid(&dir_str, "counter"), Some(pid));

        kill_child_keep_entry(&dir_str, "counter");
        ensure_mcp_for_location(&dir_str);
        let lines = wait_for_starts(&count, 2);
        assert_eq!(lines.len(), 2, "dead child should respawn once");
        let pid2 = live_pid(&dir_str, "counter").expect("respawned child tracked");
        assert_ne!(pid2, pid);
        assert_eq!(lines[1], pid2.to_string());

        cleanup(&dir_str, "counter", &root);
    }
}

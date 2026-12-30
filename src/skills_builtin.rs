//! Built-in skills (`opencode`, `report`, `browser`) and virtual skill files,
//! mirroring upstream `core/src/plugin/skill.ts`, `plugin-browser/src/skill.ts`
//! and `core/src/plugin/skill/opencode/api.ts`.

use serde_json::{Value, json};

include!("skills_builtin_files.rs");

const OPENCODE_MD: &str = include_str!("../assets/skills/opencode.md");
const OPENCODE_API_MD: &str = include_str!("../assets/skills/opencode-api.md");
const REPORT_MD: &str = include_str!("../assets/skills/report.md");
const BROWSER_MD: &str = include_str!("../assets/skills/browser.md");

pub(crate) const OPENCODE_DESCRIPTION: &str = "Use this skill for any question about OpenCode itself, including how OpenCode works, using or configuring it, migrating from V1 to V2, troubleshooting it, developing plugins or integrations, using the OpenCode SDK, clients, server, or API, and contributing to the OpenCode codebase. Also use it for OpenCode agents, commands, skills, tools, permissions, MCP servers, providers, models, themes, keybinds, formatters, the CLI, TUI, desktop app, and web app.";
const REPORT_DESCRIPTION: &str = "Use when the user wants to report an opencode issue or bug. Collect standard diagnostics, add user-specific reproduction context, and publish the issue with GitHub CLI.";
const BROWSER_DESCRIPTION: &str = "Use the in-app browser: open and read pages, click and fill forms, take screenshots, check console and network logs, and profile performance and memory. Load it before your first browser tool call.";

fn os_release() -> String {
    std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

fn terminal_line() -> String {
    let parts: Vec<String> = [
        ("TERM_PROGRAM", std::env::var("TERM_PROGRAM").ok()),
        ("TERM", std::env::var("TERM").ok()),
        ("COLORTERM", std::env::var("COLORTERM").ok()),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.filter(|value| !value.is_empty()).map(|value| format!("{key}={value}")))
    .collect();
    if parts.is_empty() {
        "Unavailable: terminal environment variables are not set".to_string()
    } else {
        parts.join(", ")
    }
}

fn shell_line() -> String {
    std::env::var("SHELL")
        .ok()
        .or_else(|| std::env::var("ComSpec").ok())
        .or_else(|| std::env::var("COMSPEC").ok())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Unavailable: shell environment variable is not set".to_string())
}

fn active_plugins_line(directory: &str) -> String {
    let raw = crate::config::load(directory).raw;
    let mut plugins: Vec<String> = raw
        .get("plugins")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Value::String(package) => Some(package.clone()),
            Value::Object(object) => object.get("package").and_then(Value::as_str).map(str::to_string),
            _ => None,
        })
        .collect();
    plugins.sort();
    plugins.dedup();
    if plugins.is_empty() {
        "None found in config".to_string()
    } else {
        plugins.join(", ")
    }
}

fn log_directory() -> String {
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|value| !value.is_empty())
                .map(|home| std::path::PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from(".local/share"));
    base.join("opencode").join("log").display().to_string()
}

fn app_version() -> String {
    crate::types::env_var_compat("OPENCODE_RUST_VERSION")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::UPSTREAM_VERSION.to_string())
}

fn app_channel() -> String {
    crate::types::env_var_compat("OPENCODE_RUST_CHANNEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("RUST_SHIM_CHANNEL").ok().filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| "latest".to_string())
}

fn report_content(directory: &str) -> String {
    let emulated = cfg!(target_os = "windows")
        && std::env::consts::ARCH == "x86_64"
        && std::env::var("PROCESSOR_IDENTIFIER")
            .ok()
            .is_some_and(|value| value.starts_with("ARM"));
    let os = format!(
        "{} {} ({} {}{})",
        if cfg!(target_os = "windows") {
            "Windows_NT"
        } else if cfg!(target_os = "macos") {
            "Darwin"
        } else {
            "Linux"
        },
        os_release(),
        std::env::consts::OS,
        arch_name(),
        if emulated { ", emulated on ARM64" } else { "" }
    );
    format!(
        "{REPORT_MD}\n\n## Runtime Diagnostics Snapshot\n\nThese values were captured when the built-in report skill was registered. Verify them before publishing.\n\n- opencode version: {}\n- install/channel: {}\n- OS: {os}\n- Terminal: {}\n- Shell: {}\n- Active plugins: {}\n- Log directory: {}\n",
        app_version(),
        app_channel(),
        terminal_line(),
        shell_line(),
        active_plugins_line(directory),
        log_directory(),
    )
}

fn api_available(directory: &str) -> bool {
    let docs = crate::config::policy_documents_shared(directory);
    let effect = |action: &str| crate::routes_misc::policy_match_effect_in_documents(&docs, action, "*");
    effect("execute").as_deref() != Some("deny") && effect("opencode_api").as_deref() != Some("deny")
}

pub(crate) fn opencode_skill_content(directory: &str) -> String {
    if api_available(directory) {
        OPENCODE_MD.replace("## [Client]", &format!("{OPENCODE_API_MD}\n## [Client]"))
    } else {
        OPENCODE_MD.to_string()
    }
}

pub(crate) fn builtin_skills(directory: &str) -> Vec<Value> {
    vec![
        json!({
            "id": "opencode",
            "name": "OpenCode",
            "description": OPENCODE_DESCRIPTION,
            "path": "skill://opencode/SKILL.md",
            "content": opencode_skill_content(directory),
        }),
        json!({
            "id": "report",
            "name": "Report",
            "description": REPORT_DESCRIPTION,
            "path": "skill://report/SKILL.md",
            "content": report_content(directory),
        }),
        json!({
            "id": "browser",
            "name": "Browser",
            "description": BROWSER_DESCRIPTION,
            "path": "skill://browser/SKILL.md",
            "content": BROWSER_MD,
        }),
    ]
}

/// Virtual file map for the built-in `opencode` skill (`skill://opencode/...`).
pub(crate) fn builtin_skill_file(skill_id: &str, rel: &str) -> Option<&'static [u8]> {
    if skill_id != "opencode" {
        return None;
    }
    let rel = rel.trim_start_matches('/');
    if rel == "SKILL.md" || rel.is_empty() {
        return Some(OPENCODE_MD.as_bytes());
    }
    opencode_skill_file(rel)
}

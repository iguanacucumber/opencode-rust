//! Project references: upstream `packages/core/src/reference.ts`,
//! `config/plugin/reference.ts`, `repository.ts`, and
//! `reference/instructions.ts`.
//!
//! References come from every normalized config document for a location
//! (`config::config_documents`): local entries and Git entries. Relative
//! local paths resolve against the config document's directory, `~/`
//! expands under the reference home (`OPENCODE_TEST_HOME`, else `$HOME`),
//! and Git entries list their computed cache checkout path under
//! `$XDG_DATA_HOME/opencode/repos` (or `~/.local/share/opencode/repos`).
//!
//! Git checkouts are not cloned or fetched here: listing never blocks on
//! the network, matching the upstream split between the reference list
//! (computed paths) and `Reference.refresh`/`RepositoryCache.ensure`
//! (daily background materialization). Invalid Git entries, unsupported
//! `file:` repositories, invalid branches, and invalid aliases are omitted
//! from the list, exactly as upstream `Reference.list` filters them;
//! [`parse_remote`] and [`validate_branch`] retain the explicit errors.

use serde_json::{Map, Value, json};
use std::fmt;
use std::path::{Component, Path, PathBuf};

const INVALID_REPOSITORY_MESSAGE: &str = "Repository must be a git URL, host/path reference, or GitHub owner/repo shorthand";
const UNSUPPORTED_LOCAL_REPOSITORY_MESSAGE: &str = "Local file repositories are not supported";
const INVALID_BRANCH_MESSAGE: &str =
    "Branch must contain only alphanumeric characters, /, _, ., and -, and cannot start with - or contain ..";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceError {
    InvalidRepository { repository: String, message: &'static str },
    UnsupportedLocalRepository { repository: String, message: &'static str },
    InvalidBranch { branch: String, message: &'static str },
}

impl ReferenceError {
    #[allow(dead_code)]
    pub fn message(&self) -> &'static str {
        match self {
            Self::InvalidRepository { message, .. }
            | Self::UnsupportedLocalRepository { message, .. }
            | Self::InvalidBranch { message, .. } => message,
        }
    }
}

impl fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRepository { repository, message } | Self::UnsupportedLocalRepository { repository, message } => {
                write!(f, "{message}: {repository}")
            }
            Self::InvalidBranch { branch, message } => write!(f, "{message}: {branch}"),
        }
    }
}

impl std::error::Error for ReferenceError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteRepository {
    host: String,
    segments: Vec<String>,
    remote: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Repository {
    Remote(RemoteRepository),
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedSource {
    Local { path: String },
    Git { repository: String, branch: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedReference {
    name: String,
    path: String,
    source: ResolvedSource,
    description: Option<String>,
    hidden: Option<bool>,
}

impl ResolvedReference {
    fn to_public_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("name".to_string(), json!(self.name));
        out.insert("path".to_string(), json!(self.path));
        if let Some(description) = &self.description {
            out.insert("description".to_string(), json!(description));
        }
        if let Some(hidden) = self.hidden {
            out.insert("hidden".to_string(), json!(hidden));
        }
        let source = match &self.source {
            ResolvedSource::Local { path } => json!({"type": "local", "path": path}),
            ResolvedSource::Git { repository, branch } => {
                let mut source = Map::new();
                source.insert("type".to_string(), json!("git"));
                source.insert("repository".to_string(), json!(repository));
                if let Some(branch) = branch {
                    source.insert("branch".to_string(), json!(branch));
                }
                Value::Object(source)
            }
        };
        out.insert("source".to_string(), source);
        Value::Object(out)
    }
}

enum ConfigReference<'a> {
    Local {
        path: &'a str,
        description: Option<&'a str>,
        hidden: Option<bool>,
    },
    Git {
        repository: &'a str,
        branch: Option<&'a str>,
        description: Option<&'a str>,
        hidden: Option<bool>,
    },
}

/// Public `GET /api/reference` entries for `directory` in `Reference.Info`
/// wire shape. Sources omit `description`/`hidden` (they live on the
/// enclosing info object, per the public protocol schema).
pub fn list(directory: &str) -> Vec<Value> {
    resolve_for_directory(directory)
        .iter()
        .map(ResolvedReference::to_public_json)
        .collect()
}

/// `<available_references>` guidance block for the system prompt, or
/// `None` when no reference has a description. Mirrors upstream
/// `ReferenceInstructions.load`: only described references, sorted by
/// name.
pub fn guidance(directory: &str) -> Option<String> {
    let references = resolve_for_directory(directory);
    guidance_from(&references)
}

fn guidance_from(references: &[ResolvedReference]) -> Option<String> {
    let mut available: Vec<&ResolvedReference> = references.iter().filter(|reference| reference.description.is_some()).collect();
    if available.is_empty() {
        return None;
    }
    available.sort_by(|a, b| a.name.cmp(&b.name));
    let mut lines = vec![
        "Project references provide additional directories that can be accessed when relevant.".to_string(),
        "<available_references>".to_string(),
    ];
    for reference in available {
        lines.push("  <reference>".to_string());
        lines.push(format!("    <name>{}</name>", reference.name));
        lines.push(format!("    <path>{}</path>", reference.path));
        if let Some(description) = &reference.description {
            lines.push(format!("    <description>{description}</description>"));
        }
        lines.push("  </reference>".to_string());
    }
    lines.push("</available_references>".to_string());
    Some(lines.join("\n"))
}

fn resolve_for_directory(directory: &str) -> Vec<ResolvedReference> {
    let entries = crate::config::config_documents_shared(directory);
    let home = reference_home();
    let repos = repos_root();
    let github_base = std::env::var("OPENCODE_REPO_CLONE_GITHUB_BASE_URL")
        .ok()
        .filter(|base| !base.is_empty());
    resolve_references_in(entries.as_slice(), directory, &home, &repos, github_base.as_deref())
}

fn resolve_references_in(
    entries: &[Value],
    directory: &str,
    home: &Path,
    repos_root: &Path,
    github_base: Option<&str>,
) -> Vec<ResolvedReference> {
    let mut references: Vec<ResolvedReference> = Vec::new();
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) != Some("document") {
            continue;
        }
        let document_path = entry.get("path").and_then(Value::as_str).filter(|path| !path.is_empty());
        let document_dir = document_path
            .map(Path::new)
            .and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(directory));
        let Some(references_map) = entry.get("info").and_then(|info| info.get("references")).and_then(Value::as_object) else {
            continue;
        };
        for (name, raw) in references_map {
            if !valid_alias(name) {
                continue;
            }
            let Ok(Some(resolved)) = resolve_config_reference(name, raw, document_dir, home, repos_root, github_base) else {
                continue;
            };
            if let Some(existing) = references.iter_mut().find(|existing| existing.name == *name) {
                *existing = resolved;
            } else {
                references.push(resolved);
            }
        }
    }
    references
}

fn resolve_config_reference(
    name: &str,
    raw: &Value,
    document_dir: &Path,
    home: &Path,
    repos_root: &Path,
    github_base: Option<&str>,
) -> Result<Option<ResolvedReference>, ReferenceError> {
    let Some(entry) = config_reference(raw) else {
        return Ok(None);
    };
    match entry {
        ConfigReference::Local { path, description, hidden } => {
            let resolved = resolve_local_path(document_dir, home, path);
            let path = resolved.to_string_lossy().into_owned();
            Ok(Some(ResolvedReference {
                name: name.to_string(),
                path: path.clone(),
                source: ResolvedSource::Local { path },
                description: description.map(ToString::to_string),
                hidden,
            }))
        }
        ConfigReference::Git {
            repository,
            branch,
            description,
            hidden,
        } => {
            let remote = parse_remote(repository, github_base)?;
            if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
                validate_branch(branch)?;
            }
            let cache = cache_path(repos_root, &remote, branch);
            Ok(Some(ResolvedReference {
                name: name.to_string(),
                path: cache.to_string_lossy().into_owned(),
                source: ResolvedSource::Git {
                    repository: repository.to_string(),
                    branch: branch.map(ToString::to_string),
                },
                description: description.map(ToString::to_string),
                hidden,
            }))
        }
    }
}

fn config_reference(raw: &Value) -> Option<ConfigReference<'_>> {
    match raw {
        Value::String(value) => {
            if value.starts_with('.') || value.starts_with('~') || Path::new(value).is_absolute() {
                Some(ConfigReference::Local {
                    path: value,
                    description: None,
                    hidden: None,
                })
            } else {
                Some(ConfigReference::Git {
                    repository: value,
                    branch: None,
                    description: None,
                    hidden: None,
                })
            }
        }
        Value::Object(object) => {
            let description = object.get("description").and_then(Value::as_str);
            let hidden = object.get("hidden").and_then(Value::as_bool);
            if let Some(path) = object.get("path").and_then(Value::as_str) {
                Some(ConfigReference::Local { path, description, hidden })
            } else if let Some(repository) = object.get("repository").and_then(Value::as_str) {
                Some(ConfigReference::Git {
                    repository,
                    branch: object.get("branch").and_then(Value::as_str),
                    description,
                    hidden,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn valid_alias(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|ch| ch == '/' || ch == '`' || ch == ',' || ch.is_whitespace())
}

fn reference_home() -> PathBuf {
    std::env::var_os("OPENCODE_TEST_HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn repos_root() -> PathBuf {
    let data_home = match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        Some(xdg) => PathBuf::from(xdg),
        None => {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(format!("{home}/.local/share"))
        }
    };
    data_home.join("opencode").join("repos")
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return home.join(rest);
    }
    if cfg!(windows)
        && let Some(rest) = value.strip_prefix("~\\")
    {
        return home.join(rest.replace('\\', "/"));
    }
    PathBuf::from(value)
}

fn resolve_local_path(directory: &Path, home: &Path, value: &str) -> PathBuf {
    let expanded = expand_home(value, home);
    if expanded.is_absolute() {
        return normalize_lexical(&expanded);
    }
    normalize_lexical(&directory.join(expanded))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut rooted = false;
    let mut normal: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => match normal.last() {
                Some(last) if last == ".." => {
                    if !rooted {
                        normal.push("..".into());
                    }
                }
                Some(_) => {
                    normal.pop();
                }
                None => {
                    if !rooted {
                        normal.push("..".into());
                    }
                }
            },
            Component::Normal(part) => normal.push(part.to_os_string()),
        }
    }
    if rooted {
        out.push("/");
    }
    for part in normal {
        out.push(part);
    }
    if out.as_os_str().is_empty() { PathBuf::from(".") } else { out }
}

fn normalize_input(input: &str) -> String {
    let trimmed = input.trim();
    let stripped = trimmed.strip_prefix("git+").unwrap_or(trimmed);
    let unfragmented = stripped.split_once('#').map_or(stripped, |(before, _)| before);
    unfragmented.trim_end_matches('/').to_string()
}

fn trim_git_suffix(input: &str) -> &str {
    input.strip_suffix(".git").unwrap_or(input)
}

fn parts(input: &str) -> Vec<String> {
    input
        .split('/')
        .map(|item| trim_git_suffix(item.trim()))
        .filter(|item| !item.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn safe_host(input: &str) -> bool {
    !input.is_empty() && !input.starts_with('-') && input.split(':').all(safe_segment)
}

fn safe_segment(input: &str) -> bool {
    input != "." && input != ".." && !input.contains(':') && !input.chars().any(|ch| ch.is_whitespace() || ch == '/' || ch == '\\')
}

fn host_like(input: &str) -> bool {
    input.contains('.') || input.contains(':') || input == "localhost"
}

fn github_remote(pathname: &str, base: Option<&str>) -> String {
    match base.filter(|base| !base.is_empty()) {
        Some(base) => {
            let with_slash = if base.ends_with('/') {
                base.to_string()
            } else {
                format!("{base}/")
            };
            format!("{with_slash}{pathname}.git")
        }
        None => format!("https://github.com/{pathname}.git"),
    }
}

fn build_remote(host: &str, segments: &[String], remote: Option<String>, github_base: Option<&str>) -> Option<Repository> {
    let segments: Vec<String> = segments
        .iter()
        .map(|segment| trim_git_suffix(segment).to_string())
        .filter(|segment| !segment.is_empty())
        .collect();
    if !safe_host(host) || segments.is_empty() || segments.iter().any(|segment| !safe_segment(segment)) {
        return None;
    }
    let repository_path = segments.join("/");
    let host = host.to_ascii_lowercase();
    let remote = remote.unwrap_or_else(|| {
        if host == "github.com" {
            github_remote(&repository_path, github_base)
        } else {
            format!("https://{host}/{repository_path}.git")
        }
    });
    Some(Repository::Remote(RemoteRepository { host, segments, remote }))
}

fn parse_scp(input: &str) -> Option<(&str, &str)> {
    let after_user = match input.split_once('@') {
        Some((user, rest)) if !user.is_empty() && !user.chars().any(|ch| ch == '/' || ch.is_whitespace()) => rest,
        _ => input,
    };
    let (host, rest) = after_user.split_once(':')?;
    if host.is_empty() || host.chars().any(|ch| ch == '/' || ch.is_whitespace()) || rest.is_empty() {
        return None;
    }
    Some((host, rest))
}

fn parse_url_repository(input: &str, github_base: Option<&str>) -> Option<Repository> {
    let (scheme, rest) = input.split_once("://")?;
    let mut scheme_chars = scheme.chars();
    let first = scheme_chars.next()?;
    if !first.is_ascii_alphabetic() || !scheme_chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let remainder = &rest[authority_end..];
    let path = remainder.split(['?', '#']).next().unwrap_or("");
    if scheme == "file" {
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            return None;
        }
        let normalized = normalize_lexical(Path::new(path));
        if normalized.as_os_str().is_empty()
            || normalized == Path::new(".")
            || !normalized.to_string_lossy().split(['/', '\\']).any(|part| !part.is_empty())
        {
            return None;
        }
        return Some(Repository::File);
    }
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let segments = parts(path);
    let remote = if host.eq_ignore_ascii_case("github.com") {
        github_remote(&segments.join("/"), github_base)
    } else {
        input.to_string()
    };
    build_remote(host, &segments, Some(remote), github_base)
}

fn parse_repository(input: &str, github_base: Option<&str>) -> Option<Repository> {
    let cleaned = normalize_input(input);
    if cleaned.is_empty() {
        return None;
    }
    if let Some(rest) = cleaned.strip_prefix("github:") {
        let segments: Vec<&str> = rest.split('/').collect();
        if segments.len() == 2 && !segments[0].is_empty() && !segments[1].is_empty() && !rest.chars().any(char::is_whitespace) {
            let segments: Vec<String> = segments.into_iter().map(ToString::to_string).collect();
            return build_remote("github.com", &segments, None, github_base);
        }
    }
    if !cleaned.contains("://") {
        if let Some((host, rest)) = parse_scp(&cleaned) {
            let host = host.to_string();
            let segments = parts(rest);
            return build_remote(&host, &segments, Some(cleaned), github_base);
        }
        let direct = parts(&cleaned);
        if direct.len() >= 2 && host_like(&direct[0]) {
            return build_remote(&direct[0], &direct[1..], None, github_base);
        }
        if direct.len() == 2 {
            return build_remote("github.com", &direct, None, github_base);
        }
        return None;
    }
    parse_url_repository(&cleaned, github_base)
}

fn parse_remote(input: &str, github_base: Option<&str>) -> Result<RemoteRepository, ReferenceError> {
    match parse_repository(input, github_base) {
        Some(Repository::Remote(remote)) => Ok(remote),
        Some(Repository::File) => Err(ReferenceError::UnsupportedLocalRepository {
            repository: input.to_string(),
            message: UNSUPPORTED_LOCAL_REPOSITORY_MESSAGE,
        }),
        None => Err(ReferenceError::InvalidRepository {
            repository: input.to_string(),
            message: INVALID_REPOSITORY_MESSAGE,
        }),
    }
}

fn validate_branch(branch: &str) -> Result<(), ReferenceError> {
    let valid = !branch.is_empty()
        && branch
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '_' | '.' | '-'))
        && !branch.starts_with('-')
        && !branch.contains("..");
    if valid {
        Ok(())
    } else {
        Err(ReferenceError::InvalidBranch {
            branch: branch.to_string(),
            message: INVALID_BRANCH_MESSAGE,
        })
    }
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn cache_path(root: &Path, remote: &RemoteRepository, branch: Option<&str>) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in remote.host.split(':') {
        path.push(part);
    }
    for segment in &remote.segments {
        path.push(segment);
    }
    if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_string();
        path.set_file_name(format!("{name}@{}", encode_uri_component(branch)));
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(input: &str) -> RemoteRepository {
        parse_remote(input, None).unwrap_or_else(|error| panic!("parse {input}: {error}"))
    }

    fn config_doc(path: &str, references: Value) -> Value {
        json!({"type": "document", "path": path, "info": {"references": references}})
    }

    #[test]
    fn valid_alias_matches_upstream_character_rules() {
        for valid in ["docs", "my-ref", "sdk.v2", "日本語"] {
            assert!(valid_alias(valid), "should accept {valid:?}");
        }
        for invalid in ["", "a/b", "a b", "a\tb", "a\nb", "a`b", "a,b", " leading", "trailing "] {
            assert!(!valid_alias(invalid), "should reject {invalid:?}");
        }
    }

    #[test]
    fn repository_parse_shapes_and_default_remotes() {
        let parsed = remote("owner/repo");
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.segments, vec!["owner", "repo"]);
        assert_eq!(parsed.remote, "https://github.com/owner/repo.git");

        let parsed = remote("github:owner/repo.git");
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.segments, vec!["owner", "repo"]);
        assert_eq!(parsed.remote, "https://github.com/owner/repo.git");

        let parsed = remote("github.com/owner/repo.git");
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.segments, vec!["owner", "repo"]);
        assert_eq!(parsed.remote, "https://github.com/owner/repo.git");

        let parsed = remote("git@github.com:owner/repo.git");
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.segments, vec!["owner", "repo"]);
        assert_eq!(parsed.remote, "git@github.com:owner/repo.git");

        let parsed = remote("gitlab.example.com/group/sub/repo.git");
        assert_eq!(parsed.host, "gitlab.example.com");
        assert_eq!(parsed.segments, vec!["group", "sub", "repo"]);
        assert_eq!(parsed.remote, "https://gitlab.example.com/group/sub/repo.git");

        let parsed = remote("https://gitlab.example.com/group/sub/repo.git");
        assert_eq!(parsed.host, "gitlab.example.com");
        assert_eq!(parsed.segments, vec!["group", "sub", "repo"]);
        assert_eq!(parsed.remote, "https://gitlab.example.com/group/sub/repo.git");

        let parsed = remote("git+https://github.com/owner/repo.git#feature");
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.segments, vec!["owner", "repo"]);
        assert_eq!(parsed.remote, "https://github.com/owner/repo.git");

        let parsed = remote("localhost/org/repo");
        assert_eq!(parsed.host, "localhost");
        assert_eq!(parsed.segments, vec!["org", "repo"]);
        assert_eq!(parsed.remote, "https://localhost/org/repo.git");
    }

    #[test]
    fn repository_parse_uses_configured_github_base() {
        let parsed = parse_remote("owner/repo", Some("https://mirror.example/github")).expect("mirror");
        assert_eq!(parsed.remote, "https://mirror.example/github/owner/repo.git");
        let parsed = parse_remote("owner/repo", Some("https://mirror.example/github/")).expect("mirror slash");
        assert_eq!(parsed.remote, "https://mirror.example/github/owner/repo.git");
    }

    #[test]
    fn repository_parse_rejects_invalid_and_file_repositories() {
        assert_eq!(parse_repository("", None), None);
        assert_eq!(parse_repository("invalid", None), None);
        assert_eq!(parse_repository("../escape", None), None);
        let error = parse_remote("invalid", None).expect_err("invalid repository");
        assert_eq!(error.message(), INVALID_REPOSITORY_MESSAGE);
        assert!(error.to_string().contains("invalid"));

        assert_eq!(parse_repository("file:///docs", None), Some(Repository::File));
        let error = parse_remote("file:///docs", None).expect_err("file repository");
        assert_eq!(error.message(), UNSUPPORTED_LOCAL_REPOSITORY_MESSAGE);
        assert!(error.to_string().contains("file:///docs"));
    }

    #[test]
    fn branch_validation_matches_upstream_rules() {
        for valid in ["main", "feature/docs", "release_1.2-rc", "a/b_c.d-e"] {
            assert!(validate_branch(valid).is_ok(), "should accept {valid:?}");
        }
        for invalid in ["", "-main", "../escape", "a..b", "bad branch", "branch:name", "tilde~"] {
            let error = validate_branch(invalid).expect_err(invalid);
            assert_eq!(error.message(), INVALID_BRANCH_MESSAGE);
            assert!(error.to_string().contains(invalid));
        }
    }

    #[test]
    fn cache_path_layout_matches_upstream() {
        let root = Path::new("/data/opencode/repos");
        let repo = remote("owner/repo");
        assert_eq!(
            cache_path(root, &repo, Some("feature/docs")),
            PathBuf::from("/data/opencode/repos/github.com/owner/repo@feature%2Fdocs")
        );
        assert_eq!(
            cache_path(root, &repo, Some("main")),
            PathBuf::from("/data/opencode/repos/github.com/owner/repo@main")
        );
        assert_eq!(
            cache_path(root, &repo, None),
            PathBuf::from("/data/opencode/repos/github.com/owner/repo")
        );
        assert_eq!(
            cache_path(root, &repo, Some("")),
            PathBuf::from("/data/opencode/repos/github.com/owner/repo")
        );

        let gitlab = remote("https://gitlab.example.com/group/sub/repo.git");
        assert_eq!(
            cache_path(root, &gitlab, Some("release/1")),
            PathBuf::from("/data/opencode/repos/gitlab.example.com/group/sub/repo@release%2F1")
        );
        let host_port = remote("https://git.example.com:8443/team/repo.git");
        assert_eq!(
            cache_path(root, &host_port, None),
            PathBuf::from("/data/opencode/repos/git.example.com/8443/team/repo")
        );
    }

    #[test]
    fn local_path_resolution_matches_upstream() {
        let directory = Path::new("/config/project");
        let home = Path::new("/home/user");
        assert_eq!(resolve_local_path(directory, home, "./docs"), PathBuf::from("/config/project/docs"));
        assert_eq!(
            resolve_local_path(directory, home, "../shared/docs"),
            PathBuf::from("/config/shared/docs")
        );
        assert_eq!(
            resolve_local_path(directory, home, "a/../b//c/."),
            PathBuf::from("/config/project/b/c")
        );
        assert_eq!(resolve_local_path(directory, home, "/abs/../kept"), PathBuf::from("/kept"));
        assert_eq!(resolve_local_path(directory, home, "~/docs"), PathBuf::from("/home/user/docs"));
        assert_eq!(resolve_local_path(directory, home, "~"), PathBuf::from("/home/user"));
    }

    #[test]
    fn config_reference_shapes_distinguish_local_and_git() {
        assert!(matches!(
            config_reference(&json!("./docs")),
            Some(ConfigReference::Local { path: "./docs", .. })
        ));
        assert!(matches!(
            config_reference(&json!("/docs")),
            Some(ConfigReference::Local { path: "/docs", .. })
        ));
        assert!(matches!(
            config_reference(&json!("~/docs")),
            Some(ConfigReference::Local { path: "~/docs", .. })
        ));
        assert!(matches!(
            config_reference(&json!("owner/repo")),
            Some(ConfigReference::Git {
                repository: "owner/repo",
                branch: None,
                ..
            })
        ));
        assert!(matches!(
            config_reference(&json!({"repository": "owner/repo", "branch": "main", "description": "SDK", "hidden": true})),
            Some(ConfigReference::Git {
                repository: "owner/repo",
                branch: Some("main"),
                description: Some("SDK"),
                hidden: Some(true),
                ..
            })
        ));
        assert!(matches!(
            config_reference(&json!({"path": "../docs", "description": "Docs", "hidden": false})),
            Some(ConfigReference::Local {
                path: "../docs",
                description: Some("Docs"),
                hidden: Some(false),
                ..
            })
        ));
        assert!(config_reference(&json!({"description": "no target"})).is_none());
        assert!(config_reference(&json!(1)).is_none());
    }

    #[test]
    fn resolves_public_entries_and_skips_invalid_sources() {
        let home = Path::new("/home/user");
        let repos = Path::new("/data/opencode/repos");
        let entries = vec![config_doc(
            "/config/second/opencode.json",
            json!({
                "docs": {"path": "../shared/docs", "description": "Use for product documentation", "hidden": true},
                "absolute": "/opt/docs",
                "home": "~/docs",
                "sdk": {"repository": "owner/repo", "branch": "feature/docs", "description": "SDK docs", "hidden": true},
                "mirror": {"repository": "gitlab.example.com/group/sub/repo.git", "branch": "main"},
                "shorthand": {"repository": "github:owner/repo", "hidden": false},
                "file": {"repository": "file:///docs"},
                "invalid": {"repository": "invalid"},
                "bad-branch": {"repository": "owner/repo", "branch": "../escape"},
                "bad/alias": "./docs",
                "bad alias": "./docs",
                "bad,alias": "./docs",
                "bad`alias": "./docs"
            }),
        )];
        let refs = resolve_references_in(&entries, "/config/fallback", home, repos, None);
        let by_name = |name: &str| refs.iter().find(|item| item.name == name);
        assert!(by_name("file").is_none());
        assert!(by_name("invalid").is_none());
        assert!(by_name("bad-branch").is_none());
        for invalid in ["bad/alias", "bad alias", "bad,alias", "bad`alias"] {
            assert!(by_name(invalid).is_none(), "kept invalid alias {invalid:?}");
        }
        assert_eq!(refs.len(), 6, "refs: {refs:?}");

        let docs = by_name("docs").unwrap();
        assert_eq!(docs.path, "/config/shared/docs");
        let json = docs.to_public_json();
        assert_eq!(
            json,
            json!({
                "name": "docs",
                "path": "/config/shared/docs",
                "description": "Use for product documentation",
                "hidden": true,
                "source": {"type": "local", "path": "/config/shared/docs"}
            })
        );

        assert_eq!(by_name("absolute").unwrap().path, "/opt/docs");
        assert_eq!(by_name("home").unwrap().path, "/home/user/docs");

        let sdk = by_name("sdk").unwrap();
        assert_eq!(sdk.path, "/data/opencode/repos/github.com/owner/repo@feature%2Fdocs");
        assert_eq!(
            sdk.to_public_json(),
            json!({
                "name": "sdk",
                "path": "/data/opencode/repos/github.com/owner/repo@feature%2Fdocs",
                "description": "SDK docs",
                "hidden": true,
                "source": {"type": "git", "repository": "owner/repo", "branch": "feature/docs"}
            })
        );

        let mirror = by_name("mirror").unwrap();
        assert_eq!(mirror.path, "/data/opencode/repos/gitlab.example.com/group/sub/repo@main");
        assert_eq!(
            mirror.to_public_json()["source"],
            json!({"type": "git", "repository": "gitlab.example.com/group/sub/repo.git", "branch": "main"})
        );

        let shorthand = by_name("shorthand").unwrap();
        assert_eq!(shorthand.path, "/data/opencode/repos/github.com/owner/repo");
        let shorthand_json = shorthand.to_public_json();
        assert_eq!(
            shorthand_json,
            json!({
                "name": "shorthand",
                "path": "/data/opencode/repos/github.com/owner/repo",
                "hidden": false,
                "source": {"type": "git", "repository": "github:owner/repo"}
            })
        );
        assert!(shorthand_json["source"].get("branch").is_none());
        assert!(shorthand_json["source"].get("hidden").is_none());
        assert!(shorthand_json["source"].get("description").is_none());
    }

    #[test]
    fn document_precedence_replaces_entries_in_place_and_expands_per_document_paths() {
        let home = Path::new("/home/user");
        let repos = Path::new("/data/opencode/repos");
        let entries = vec![
            config_doc("/config/first/opencode.json", json!({"shared": "./shared"})),
            config_doc(
                "/config/second/opencode.json",
                json!({"shared": "./new-shared", "second": "./second"}),
            ),
            json!({"type": "directory", "path": "/config/second"}),
        ];
        let refs = resolve_references_in(&entries, "/config/fallback", home, repos, None);
        assert_eq!(
            refs.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(),
            vec!["shared", "second"]
        );
        assert_eq!(refs[0].path, "/config/second/new-shared");
        assert_eq!(refs[1].path, "/config/second/second");
    }

    #[test]
    fn document_without_path_resolves_against_location_directory() {
        let home = Path::new("/home/user");
        let repos = Path::new("/data/opencode/repos");
        let entries = vec![json!({
            "type": "document",
            "path": "",
            "info": {"references": {"docs": "./docs"}}
        })];
        let refs = resolve_references_in(&entries, "/location/project", home, repos, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, "/location/project/docs");
    }

    #[test]
    fn guidance_lists_only_described_references_sorted_by_name() {
        let refs = vec![
            ResolvedReference {
                name: "zeta".to_string(),
                path: "/zeta".to_string(),
                source: ResolvedSource::Local { path: "/zeta".to_string() },
                description: Some("Zeta docs".to_string()),
                hidden: None,
            },
            ResolvedReference {
                name: "plain".to_string(),
                path: "/plain".to_string(),
                source: ResolvedSource::Local {
                    path: "/plain".to_string(),
                },
                description: None,
                hidden: None,
            },
            ResolvedReference {
                name: "docs".to_string(),
                path: "/docs".to_string(),
                source: ResolvedSource::Local { path: "/docs".to_string() },
                description: Some("Use for product documentation".to_string()),
                hidden: None,
            },
        ];
        assert_eq!(
            guidance_from(&refs),
            Some(
                [
                    "Project references provide additional directories that can be accessed when relevant.",
                    "<available_references>",
                    "  <reference>",
                    "    <name>docs</name>",
                    "    <path>/docs</path>",
                    "    <description>Use for product documentation</description>",
                    "  </reference>",
                    "  <reference>",
                    "    <name>zeta</name>",
                    "    <path>/zeta</path>",
                    "    <description>Zeta docs</description>",
                    "  </reference>",
                    "</available_references>",
                ]
                .join("\n")
            )
        );
        assert_eq!(guidance_from(&[]), None);
        let undescribed = vec![ResolvedReference {
            name: "docs".to_string(),
            path: "/docs".to_string(),
            source: ResolvedSource::Local { path: "/docs".to_string() },
            description: None,
            hidden: None,
        }];
        assert_eq!(guidance_from(&undescribed), None);
    }
}

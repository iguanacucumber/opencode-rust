//! Location-scoped filesystem snapshots backing revert stage/clear and turn
//! diffs (upstream `packages/core/src/snapshot.ts` and `git.ts` tree helpers).
//!
//! Snapshots are content-addressed Git trees stored in a private bare
//! repository under `$GLOBAL_DATA/snapshot/<hash>`. The project worktree is
//! only read during capture and only selected paths are written during
//! restore, so the user's repository and index are never modified.

use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_UNTRACKED_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOTAL_PATCH_BYTES: usize = 10_000_000;

static TEMP_INDEX_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> String {
    let counter = TEMP_INDEX_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{counter}", std::process::id(), crate::types::now_ms())
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn run_command(mut command: Command, stdin: Option<&[u8]>) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    if let Some(input) = stdin {
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        if let Some(mut child_stdin) = child.stdin.take() {
            if !input.is_empty() {
                child_stdin.write_all(input).map_err(|error| format!("write git stdin: {error}"))?;
            }
        }
        let output = child.wait_with_output().map_err(|error| error.to_string())?;
        return Ok((output.status.code().unwrap_or(1), output.stdout, output.stderr));
    }
    let output = command.output().map_err(|error| error.to_string())?;
    Ok((output.status.code().unwrap_or(1), output.stdout, output.stderr))
}

fn git_in(root: &Path, args: &[&str]) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let mut command = Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "core.quotepath=false",
            "-C",
        ])
        .arg(root)
        .args(args);
    run_command(command, None)
}

fn git_in_stdin(root: &Path, args: &[&str], input: &[u8]) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let mut command = Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "core.quotepath=false",
            "-C",
        ])
        .arg(root)
        .args(args);
    run_command(command, Some(input))
}

fn git_store(
    store: &Path,
    worktree: Option<&Path>,
    index: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let mut command = Command::new("git");
    command.arg("--no-optional-locks");
    let mut rest = args;
    if rest.first() == Some(&"--literal-pathspecs") {
        command.arg("--literal-pathspecs");
        rest = &rest[1..];
    }
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.autocrlf=false",
        ])
        .arg("--git-dir")
        .arg(store);
    if let Some(worktree) = worktree {
        command.arg("--work-tree").arg(worktree);
        command.current_dir(worktree);
    }
    command.args(rest);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    run_command(command, stdin)
}

fn has_git_ancestor(root: &Path) -> bool {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
        return true;
    }
    let start = if root.is_absolute() {
        root.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(root),
            Err(_) => return true,
        }
    };
    let mut current = Some(start.as_path());
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return true;
        }
        current = dir.parent();
    }
    false
}

fn worktree_for(directory: &str) -> Option<PathBuf> {
    let root = Path::new(directory);
    if !root.is_dir() {
        return None;
    }
    // Fast negative path: most temp/project directories are not inside a git
    // worktree. Avoid spawning `git rev-parse` on every step snapshot when no
    // ancestor has a `.git` entry (GIT_DIR/GIT_WORK_TREE still use git).
    if !has_git_ancestor(root) {
        return None;
    }
    let (code, out, _) = git_in(root, &["rev-parse", "--show-toplevel"]).ok()?;
    if code != 0 {
        return None;
    }
    let out_text = crate::simd::lossy_utf8(&out);
    let text = out_text.trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(canonical_or_self(&PathBuf::from(text)))
}

fn snapshots_configured(directory: &str) -> bool {
    let raw = crate::config::base_config_for_shared(directory);
    if let Some(value) = raw.get("snapshots").and_then(serde_json::Value::as_bool) {
        return value;
    }
    // The global config directory is also part of upstream's resolved config.
    let global = crate::config::resolved_global_config_dir();
    for name in ["opencode.json", "opencode.jsonc"] {
        let path = global.join(name);
        if let Ok(text) = std::fs::read_to_string(&path) {
            let substituted = crate::config::substitute_config_text(&text, &global);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&crate::config::strip_jsonc(&substituted)) {
                if let Some(flag) = value.get("snapshots").and_then(serde_json::Value::as_bool) {
                    return flag;
                }
            }
        }
    }
    true
}

fn too_broad(worktree: &Path, directory: &str) -> bool {
    let directory = canonical_or_self(Path::new(directory));
    if directory.parent().is_none() {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        if directory == canonical_or_self(Path::new(&home)) {
            return true;
        }
    }
    let data = canonical_or_self(&crate::session::global_data_root());
    directory == data || directory.starts_with(&data) || (worktree != directory && data.starts_with(worktree))
}

fn store_for(worktree: &Path) -> PathBuf {
    let digest = Sha256::digest(worktree.to_string_lossy().as_bytes());
    let mut encoded = String::new();
    for byte in digest {
        encoded.push_str(&format!("{byte:02x}"));
    }
    crate::session::global_data_root().join("snapshot").join(&encoded[..24])
}

fn ensure_store(store: &Path) -> Result<(), String> {
    if store.join("HEAD").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(store).map_err(|error| error.to_string())?;
    let mut command = Command::new("git");
    command
        .args(["init", "--bare", "--quiet"])
        .arg(store)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let (code, _, stderr) = run_command(command, None)?;
    if code != 0 {
        return Err(format!(
            "snapshot repository init failed: {}",
            String::from_utf8_lossy(&stderr).trim()
        ));
    }
    Ok(())
}

fn scope_relative(worktree: &Path, directory: &str) -> Option<String> {
    let directory = canonical_or_self(Path::new(directory));
    let rel = directory.strip_prefix(worktree).ok()?;
    let text = rel.to_string_lossy().replace('\\', "/");
    Some(if text.is_empty() { ".".to_string() } else { text })
}

fn nuls(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
        .map(|item| String::from_utf8_lossy(item).into_owned())
        .collect()
}

/// Resolve the current location to its worktree, scope and snapshot store.
fn snapshot_context(directory: &str) -> Option<(PathBuf, String, PathBuf)> {
    let root = Path::new(directory);
    // Cheap negative path for non-git worktrees: avoid config/global file reads
    // on every step snapshot before discovering there is no repository.
    if !root.is_dir() || !has_git_ancestor(root) || !snapshots_configured(directory) {
        return None;
    }
    let worktree = worktree_for(directory)?;
    if too_broad(&worktree, directory) {
        return None;
    }
    let scope = scope_relative(&worktree, directory)?;
    let store = store_for(&worktree);
    Some((worktree, scope, store))
}

fn ignored_paths(worktree: &Path, paths: &[String]) -> Result<HashSet<String>, String> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let (code, out, _) = git_in_stdin(worktree, &["check-ignore", "--no-index", "--stdin", "-z"], &input)?;
    if code != 0 && code != 1 {
        return Ok(HashSet::new());
    }
    Ok(nuls(&out).into_iter().collect())
}

fn scope_pathspecs(scope: &str) -> Vec<String> {
    if scope == "." || scope.is_empty() {
        Vec::new()
    } else {
        vec![scope.to_string()]
    }
}

/// Capture the current worktree as a content-addressed Git tree.
/// Returns `None` when snapshots are disabled or unavailable.
pub fn capture(directory: &str) -> Option<String> {
    let (worktree, scope, store) = snapshot_context(directory)?;
    capture_in(&worktree, &scope, &store).ok().flatten()
}

fn capture_in(worktree: &Path, scope: &str, store: &Path) -> Result<Option<String>, String> {
    ensure_store(store)?;
    let pathspecs = scope_pathspecs(scope);
    let mut args = vec!["ls-files", "-z", "--cached", "--others", "--exclude-standard"];
    if !pathspecs.is_empty() {
        args.push("--");
        for path in &pathspecs {
            args.push(path);
        }
    }
    let (code, out, stderr) = git_in(worktree, &args)?;
    if code != 0 {
        return Err(String::from_utf8_lossy(&stderr).trim().to_string());
    }
    let tracked = {
        let mut tracked_args = vec!["ls-files", "-z", "--cached"];
        if !pathspecs.is_empty() {
            tracked_args.push("--");
            for path in &pathspecs {
                tracked_args.push(path);
            }
        }
        let (code, out, _) = git_in(worktree, &tracked_args)?;
        if code == 0 {
            nuls(&out).into_iter().collect::<HashSet<_>>()
        } else {
            HashSet::new()
        }
    };
    let mut candidates = nuls(&out)
        .into_iter()
        .map(|path| path.trim_end_matches('/').to_string())
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>();
    candidates.sort();
    candidates.dedup();
    let ignored = ignored_paths(worktree, &candidates)?;
    candidates.retain(|path| !ignored.contains(path));

    let mut accepted: Vec<(String, bool)> = Vec::new();
    for path in candidates {
        let full = worktree.join(&path);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_dir() {
            // Embedded repository (gitlink): capture as a link to the inner HEAD.
            let embedded = full.join(".git").exists();
            if embedded {
                accepted.push((path, true));
            }
            continue;
        }
        if !tracked.contains(&path) && meta.file_type().is_file() && meta.len() > MAX_UNTRACKED_FILE_BYTES {
            continue;
        }
        accepted.push((path, false));
    }

    let index = store.join(format!("index.tmp.{}", unique_suffix()));
    let _cleanup = TempIndexCleanup(index.clone());
    if !accepted.is_empty() {
        let mut input = Vec::new();
        for (path, embedded) in &accepted {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
            if *embedded {
                // update-index drops a tracked file replaced by an embedded
                // repository; the repeated line records its gitlink.
                input.extend_from_slice(path.as_bytes());
                input.push(0);
            }
        }
        let (code, _, stderr) = git_store(
            store,
            Some(worktree),
            Some(&index),
            &["update-index", "--add", "--remove", "--replace", "-z", "--stdin"],
            Some(&input),
        )?;
        if code != 0 {
            return Err(format!("snapshot update-index failed: {}", String::from_utf8_lossy(&stderr).trim()));
        }
    }
    let (code, out, stderr) = git_store(store, Some(worktree), Some(&index), &["write-tree"], None)?;
    if code != 0 {
        return Err(format!("snapshot write-tree failed: {}", String::from_utf8_lossy(&stderr).trim()));
    }
    let out_text = crate::simd::lossy_utf8(&out);
    let tree = out_text.trim().to_string();
    if tree.is_empty() {
        return Err("snapshot write-tree returned no id".to_string());
    }
    Ok(Some(tree))
}

struct TempIndexCleanup(PathBuf);

impl Drop for TempIndexCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut lock = self.0.as_os_str().to_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }
}

/// Project-relative paths changed between two captured trees, excluding
/// paths ignored by the source repository.
pub fn files(directory: &str, from: &str, to: &str) -> Vec<String> {
    if from == to {
        return Vec::new();
    }
    let Some((worktree, _scope, store)) = snapshot_context(directory) else {
        return Vec::new();
    };
    let Ok((code, out, _)) = git_store(&store, None, None, &["diff", "--name-only", "--no-renames", "-z", from, to], None) else {
        return Vec::new();
    };
    if code != 0 {
        return Vec::new();
    }
    let changed = nuls(&out);
    let ignored = ignored_paths(&worktree, &changed).unwrap_or_default();
    changed.into_iter().filter(|path| !ignored.contains(path)).collect()
}

fn empty_patch(file: &str) -> String {
    format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n")
}

fn split_patch_chunks(text: &str) -> Vec<String> {
    let mut starts = Vec::new();
    for (index, _) in text.match_indices("diff --git ") {
        if index == 0 || text.as_bytes().get(index.wrapping_sub(1)) == Some(&b'\n') {
            starts.push(index);
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, start)| text[*start..starts.get(index + 1).copied().unwrap_or(text.len())].to_string())
        .collect()
}

fn patch_path_from_chunk(chunk: &str) -> Option<String> {
    for prefix in ["+++ b/", "--- a/"] {
        for line in chunk.lines() {
            if let Some(value) = line.strip_prefix(prefix) {
                let value = value.trim_end_matches('\t');
                if !value.is_empty() && value != "/dev/null" {
                    return Some(value.trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// Structured per-file diffs between two captured trees.
pub fn diff(
    directory: &str,
    from: &str,
    to: &str,
    paths: Option<&[String]>,
    context: Option<u32>,
) -> Result<Vec<serde_json::Value>, String> {
    if paths.is_some_and(|list| list.is_empty()) {
        return Ok(Vec::new());
    }
    let Some((worktree, _scope, store)) = snapshot_context(directory) else {
        return Ok(Vec::new());
    };
    // `-c core...` / `--literal-pathspecs` already disables pathspec magic;
    // `:(literal)` would be treated as a literal filename prefix.
    let path_args: Vec<String> = paths.unwrap_or(&[]).to_vec();
    let mut names_cmd = vec!["--literal-pathspecs", "diff", "--no-renames", "--name-status", "-z", from, to, "--"]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    names_cmd.extend(path_args.iter().cloned());
    let names_refs = names_cmd.iter().map(String::as_str).collect::<Vec<_>>();
    let (code, names_out, _) = git_store(&store, None, None, &names_refs, None)?;
    if code != 0 {
        return Ok(Vec::new());
    }
    let status_fields = nuls(&names_out);
    let mut entries: Vec<(String, &'static str)> = Vec::new();
    let mut index = 0usize;
    while index + 1 < status_fields.len() {
        let code = &status_fields[index];
        let file = status_fields[index + 1].clone();
        let status = if code.starts_with('A') {
            "added"
        } else if code.starts_with('D') {
            "deleted"
        } else {
            "modified"
        };
        entries.push((file, status));
        index += 2;
    }
    let ignored = ignored_paths(&worktree, &entries.iter().map(|(file, _)| file.clone()).collect::<Vec<_>>())?;
    entries.retain(|(file, _)| !ignored.contains(file));
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let mut numstat_cmd = vec!["--literal-pathspecs", "diff", "--no-renames", "--numstat", "-z", from, to, "--"]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    numstat_cmd.extend(path_args.iter().cloned());
    let numstat_refs = numstat_cmd.iter().map(String::as_str).collect::<Vec<_>>();
    let (_, stats_out, _) = git_store(&store, None, None, &numstat_refs, None)?;
    let mut stats: HashMap<String, (u64, u64, bool)> = HashMap::new();
    for line in nuls(&stats_out) {
        let mut parts = line.splitn(3, '\t');
        let Some(add) = parts.next() else { continue };
        let Some(del) = parts.next() else { continue };
        let path = parts.next().unwrap_or("").trim_end_matches('\n').to_string();
        if path.is_empty() {
            continue;
        }
        if add == "-" || del == "-" {
            stats.insert(path, (0, 0, true));
        } else {
            stats.insert(path, (add.parse().unwrap_or(0), del.parse().unwrap_or(0), false));
        }
    }

    let unified = context.unwrap_or(3);
    let mut patch_cmd = vec![
        "--literal-pathspecs".to_string(),
        "-c".to_string(),
        "core.quotepath=false".to_string(),
        "diff".to_string(),
        "--no-renames".to_string(),
        "--no-ext-diff".to_string(),
        format!("--unified={unified}"),
        from.to_string(),
        to.to_string(),
        "--".to_string(),
    ];
    patch_cmd.extend(path_args);
    let patch_refs = patch_cmd.iter().map(String::as_str).collect::<Vec<_>>();
    let (_, patch_out, _) = git_store(&store, None, None, &patch_refs, None)?;
    let patch_text = crate::simd::lossy_utf8_owned(&patch_out[..patch_out.len().min(MAX_TOTAL_PATCH_BYTES)]);
    let mut patches: HashMap<String, String> = HashMap::new();
    let chunks = split_patch_chunks(&patch_text);
    for (chunk_index, chunk) in chunks.iter().enumerate() {
        let key = patch_path_from_chunk(chunk).or_else(|| entries.get(chunk_index).map(|(file, _)| file.clone()));
        if let Some(key) = key {
            patches.entry(key).or_default().push_str(chunk);
        }
    }

    Ok(entries
        .into_iter()
        .map(|(file, status)| {
            let (additions, deletions, binary) = stats.get(&file).copied().unwrap_or((0, 0, false));
            let patch = if binary {
                String::new()
            } else {
                patches.get(&file).cloned().unwrap_or_else(|| empty_patch(&file))
            };
            serde_json::json!({
                "file": file,
                "patch": patch,
                "additions": additions,
                "deletions": deletions,
                "status": status,
            })
        })
        .collect())
}

fn safe_join(worktree: &Path, file: &str) -> Option<PathBuf> {
    let trimmed = file.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() || candidate.components().any(|part| matches!(part, std::path::Component::ParentDir)) {
        return None;
    }
    let full = worktree.join(candidate);
    Some(full)
}

fn remove_existing(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => std::fs::remove_dir_all(path).map_err(|error| error.to_string()),
        Ok(_) => std::fs::remove_file(path).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[derive(Clone)]
struct TreeEntry {
    mode: String,
    oid: String,
}

fn tree_entry(store: &Path, tree: &str, file: &str) -> Result<Option<TreeEntry>, String> {
    let pathspec = file.to_string();
    let (code, out, _) = git_store(
        store,
        None,
        None,
        &["--literal-pathspecs", "ls-tree", "-z", tree, "--", &pathspec],
        None,
    )?;
    if code != 0 {
        return Err(format!("snapshot ls-tree failed for {file}"));
    }
    let text = crate::simd::lossy_utf8(&out);
    let Some(record) = text.split('\0').find(|item| !item.is_empty()) else {
        return Ok(None);
    };
    let Some((meta, _path)) = record.split_once('\t') else {
        return Ok(None);
    };
    let mut parts = meta.split_whitespace();
    let mode = parts.next().unwrap_or("").to_string();
    let _kind = parts.next();
    let oid = parts.next().unwrap_or("").to_string();
    if oid.is_empty() {
        return Ok(None);
    }
    Ok(Some(TreeEntry { mode, oid }))
}

fn cat_blob(store: &Path, oid: &str) -> Result<Vec<u8>, String> {
    let (code, out, stderr) = git_store(store, None, None, &["cat-file", "blob", oid], None)?;
    if code != 0 {
        return Err(format!("snapshot cat-file failed: {}", String::from_utf8_lossy(&stderr).trim()));
    }
    Ok(out)
}

fn ensure_parent_dirs(worktree: &Path, path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let mut current = worktree.to_path_buf();
    if let Ok(rel) = parent.strip_prefix(worktree) {
        for component in rel.components() {
            current.push(component);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
                    std::fs::remove_file(&current).map_err(|error| error.to_string())?;
                    std::fs::create_dir_all(&current).map_err(|error| error.to_string())?;
                }
                Ok(_) => {}
                Err(_) => {
                    std::fs::create_dir_all(&current).map_err(|error| error.to_string())?;
                }
            }
        }
    }
    Ok(())
}

/// Restore selected project-relative paths from their associated trees.
/// A path absent from its tree is removed; other paths are untouched.
pub fn restore(directory: &str, files: &[(String, String)]) -> Result<(), String> {
    if files.is_empty() {
        return Ok(());
    }
    let Some((worktree, _scope, store)) = snapshot_context(directory) else {
        return Ok(());
    };
    let mut ordered = files.to_vec();
    // Restore deeper paths first so file<->directory transitions at a shared
    // path remove/replace the old shape before the parent entry is written.
    ordered.sort_by(|a, b| b.0.matches('/').count().cmp(&a.0.matches('/').count()).then_with(|| a.0.cmp(&b.0)));
    for (file, tree) in ordered {
        let Some(full) = safe_join(&worktree, &file) else {
            return Err(format!("Path escapes the project: {file}"));
        };
        let entry = tree_entry(&store, &tree, &file)?;
        match entry {
            None => remove_existing(&full)?,
            Some(entry) if entry.mode == "120000" => {
                let target = cat_blob(&store, &entry.oid)?;
                ensure_parent_dirs(&worktree, &full)?;
                remove_existing(&full)?;
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt as _;
                    let target_path = Path::new(std::ffi::OsStr::from_bytes(&target));
                    std::os::unix::fs::symlink(target_path, &full).map_err(|error| error.to_string())?;
                }
            }
            Some(entry) if entry.mode == "40000" => {
                // Directory entry: recursively restore tree contents.
                let (code, out, _) = git_store(&store, None, None, &["ls-tree", "-r", "-z", &entry.oid], None)?;
                if code == 0 {
                    for record in nuls(&out) {
                        if let Some((meta, rel)) = record.split_once('\t') {
                            let mut parts = meta.split_whitespace();
                            let mode = parts.next().unwrap_or("");
                            let _kind = parts.next();
                            let oid = parts.next().unwrap_or("");
                            let child = format!("{file}/{rel}");
                            let child_path = worktree.join(&child);
                            if mode == "120000" {
                                let target = cat_blob(&store, oid)?;
                                ensure_parent_dirs(&worktree, &child_path)?;
                                remove_existing(&child_path)?;
                                #[cfg(unix)]
                                {
                                    use std::os::unix::ffi::OsStrExt as _;
                                    let target_path = Path::new(std::ffi::OsStr::from_bytes(&target));
                                    std::os::unix::fs::symlink(target_path, &child_path).map_err(|error| error.to_string())?;
                                }
                            } else if mode == "160000" {
                                continue;
                            } else {
                                let bytes = cat_blob(&store, oid)?;
                                ensure_parent_dirs(&worktree, &child_path)?;
                                remove_existing(&child_path)?;
                                std::fs::write(&child_path, bytes).map_err(|error| error.to_string())?;
                                #[cfg(unix)]
                                if mode == "100755" {
                                    use std::os::unix::fs::PermissionsExt as _;
                                    let _ = std::fs::set_permissions(&child_path, std::fs::Permissions::from_mode(0o755));
                                }
                            }
                        }
                    }
                }
            }
            Some(entry) if entry.mode == "160000" => {
                // Submodule/gitlink: materialize an empty directory at the path.
                ensure_parent_dirs(&worktree, &full)?;
                remove_existing(&full)?;
                std::fs::create_dir_all(&full).map_err(|error| error.to_string())?;
            }
            Some(entry) => {
                let bytes = cat_blob(&store, &entry.oid)?;
                ensure_parent_dirs(&worktree, &full)?;
                remove_existing(&full)?;
                std::fs::write(&full, bytes).map_err(|error| error.to_string())?;
                #[cfg(unix)]
                if entry.mode == "100755" {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o755));
                }
            }
        }
    }
    Ok(())
}

/// Resolve a revert boundary's changed-file plan: for each assistant step
/// after the boundary, its changed paths map to the step's start snapshot.
pub fn revert_plan(messages: &[serde_json::Value], boundary_index: usize) -> HashMap<String, String> {
    let mut plan = HashMap::new();
    for message in messages.iter().skip(boundary_index + 1) {
        if message.get("type").and_then(serde_json::Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(start) = message
            .pointer("/snapshot/start")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let Some(changed) = message.pointer("/snapshot/files").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for file in changed {
            if let Some(file) = file.as_str().filter(|file| !file.is_empty()) {
                plan.entry(file.to_string()).or_insert_with(|| start.to_string());
            }
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opencode-snapshot-test-{tag}-{}", unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let mut command = Command::new("git");
        command
            .args(["-c", "user.email=t@example.com", "-c", "user.name=T", "-C"])
            .arg(dir)
            .args(args);
        let output = command.output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn capture_diff_and_restore_roundtrip() {
        let root = temp_dir("roundtrip");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        let directory = root.display().to_string();
        let t0 = capture(&directory).expect("initial snapshot");
        std::fs::write(root.join("a.txt"), "a2\n").unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let t1 = capture(&directory).expect("second snapshot");
        let changed = files(&directory, &t0, &t1);
        assert_eq!(changed, vec!["a.txt", "b.txt", "new.txt"]);
        let diffs = diff(&directory, &t0, &t1, None, None).unwrap();
        assert_eq!(diffs.len(), 3);
        restore(
            &directory,
            &[
                ("a.txt".to_string(), t0.clone()),
                ("b.txt".to_string(), t0.clone()),
                ("new.txt".to_string(), t0.clone()),
            ],
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "b\n");
        assert!(!root.join("new.txt").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}

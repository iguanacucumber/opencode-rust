use super::*;

// --- git-backed vcs base/status/branches/diff ---
// Mirrors upstream core/src/plugin/vcs/git.ts (FileDiff.Info / FileStatus /
// Base / BranchList schemas). Commands run at the repo root, so file paths
// are root-relative; `git_raw` always reports status 1 on spawn failure.

pub(crate) fn git_raw(root: &str, args: &[&str]) -> (i32, String) {
    let mut cmd = std::process::Command::new("git");
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.longpaths=true",
        "-c",
        "core.quotepath=false",
        "-C",
        root,
    ])
    .args(args);
    match cmd.output() {
        Ok(out) => (out.status.code().unwrap_or(1), String::from_utf8_lossy(&out.stdout).into_owned()),
        Err(_) => (1, String::new()),
    }
}

pub(crate) fn git_ok_text(root: &str, args: &[&str]) -> Option<String> {
    let (code, text) = git_raw(root, args);
    if code == 0 { Some(text) } else { None }
}

pub(crate) fn git_lines(root: &str, args: &[&str]) -> Vec<String> {
    git_ok_text(root, args)
        .map(|t| t.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// Upstream `kind(code)`: porcelain/name-status code -> FileStatus status.
pub(crate) fn vcs_kind(code: &str) -> &'static str {
    if code == "??" {
        "added"
    } else if code.contains('U') {
        "modified"
    } else if code.contains('A') && !code.contains('D') {
        "added"
    } else if code.contains('D') && !code.contains('A') {
        "deleted"
    } else {
        "modified"
    }
}

pub(crate) fn primary_remote(remotes: &[String]) -> Option<String> {
    if remotes.iter().any(|r| r == "origin") {
        Some("origin".to_string())
    } else if remotes.len() == 1 {
        Some(remotes[0].clone())
    } else if remotes.iter().any(|r| r == "upstream") {
        Some("upstream".to_string())
    } else {
        remotes.first().cloned()
    }
}

/// Pure upstream `defaultBranch` selection: primary remote's HEAD first
/// (`remote_head` is the stripped `refs/remotes/<remote>/<branch>` value,
/// e.g. `origin/main`), then configured `init.defaultBranch` when present
/// locally, then `main`, then `master`. Returns `(name, ref)`.
pub(crate) fn select_default_branch(
    remotes: &[String],
    remote_head: Option<&str>,
    configured: Option<&str>,
    heads: &[String],
) -> Option<(String, String)> {
    if let Some(remote) = primary_remote(remotes) {
        if let Some(head) = remote_head {
            if let Some(name) = head.strip_prefix(&format!("{remote}/")) {
                if !name.is_empty() {
                    return Some((name.to_string(), head.to_string()));
                }
            }
        }
    }
    if let Some(cfg) = configured {
        if heads.iter().any(|h| h == cfg) {
            return Some((cfg.to_string(), cfg.to_string()));
        }
    }
    if heads.iter().any(|h| h == "main") {
        return Some(("main".to_string(), "main".to_string()));
    }
    if heads.iter().any(|h| h == "master") {
        return Some(("master".to_string(), "master".to_string()));
    }
    None
}

/// Pure reflog creation-hint extraction: a rename anywhere in the history
/// disqualifies the creation entry (upstream `base`).
pub(crate) fn creation_hint(history: &[(String, String)]) -> Option<(String, String)> {
    if history.iter().any(|(_, msg)| msg.starts_with("Branch: renamed ")) {
        return None;
    }
    history.iter().find_map(|(commit, msg)| {
        msg.strip_prefix("branch: Created from ")
            .filter(|origin| !origin.is_empty())
            .map(|origin| (commit.clone(), origin.to_string()))
    })
}

/// Creation hints must name a branch, not HEAD or a revision expression.
pub(crate) fn creation_origin_valid(input: &str) -> bool {
    !input.is_empty()
        && input != "HEAD"
        && !input.ends_with("/HEAD")
        && !input
            .chars()
            .any(|c| matches!(c, '~' | '^' | ':' | '@' | '{' | '}') || c.is_whitespace())
}

/// Branch name from a full ref (`refs/heads/x` / `refs/remotes/<remote>/x`).
pub(crate) fn branch_name_from_full_ref(full: &str) -> Option<String> {
    if full.ends_with("/HEAD") {
        return None;
    }
    if let Some(rest) = full.strip_prefix("refs/heads/") {
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    if let Some(rest) = full.strip_prefix("refs/remotes/") {
        if let Some((_, tail)) = rest.split_once('/') {
            if !tail.is_empty() {
                return Some(tail.to_string());
            }
        }
    }
    None
}

pub(crate) fn is_hex_commit(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(crate) fn parse_count(s: &str) -> u64 {
    if s == "-" || s.is_empty() {
        0
    } else {
        s.trim().parse::<u64>().unwrap_or(0)
    }
}

#[derive(Clone)]
pub(crate) struct VcsItem {
    file: String,
    code: String,
    status: String,
}

pub(crate) fn parse_status_z(text: &str) -> Vec<VcsItem> {
    text.split('\0')
        .filter(|item| item.len() >= 3)
        .filter_map(|item| {
            let file = &item[3..];
            if file.is_empty() {
                return None;
            }
            let code = &item[..2];
            Some(VcsItem {
                file: file.to_string(),
                code: code.to_string(),
                status: vcs_kind(code).to_string(),
            })
        })
        .collect()
}

pub(crate) fn parse_name_status_z(text: &str) -> Vec<VcsItem> {
    let fields: Vec<&str> = text.split('\0').filter(|f| !f.is_empty()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < fields.len() {
        let (code, file) = (fields[i], fields[i + 1]);
        if !code.is_empty() && !file.is_empty() {
            out.push(VcsItem {
                file: file.to_string(),
                code: code.to_string(),
                status: vcs_kind(code).to_string(),
            });
        }
        i += 2;
    }
    out
}

pub(crate) fn parse_numstat_z(text: &str) -> Vec<(String, u64, u64)> {
    text.split('\0')
        .filter_map(|item| {
            let mut parts = item.splitn(3, '\t');
            let add = parts.next()?;
            let del = parts.next()?;
            let file = parts.next()?;
            if file.is_empty() {
                return None;
            }
            Some((file.to_string(), parse_count(add), parse_count(del)))
        })
        .collect()
}

pub(crate) fn parse_branch_refs(lines: &[String], search: Option<&str>, limit: usize) -> Vec<String> {
    let needle = search.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    for line in lines {
        let Some(sep) = line.find('\0') else { continue };
        let name = &line[..sep];
        if name.is_empty() || !line[sep + 1..].is_empty() {
            continue;
        }
        if let Some(n) = &needle {
            if !name.to_lowercase().contains(n.as_str()) {
                continue;
            }
        }
        out.push(name.to_string());
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub(crate) fn git_has_head(root: &str) -> bool {
    git_raw(root, &["rev-parse", "--verify", "HEAD"]).0 == 0
}

pub(crate) fn git_current_branch(root: &str) -> Option<String> {
    let text = git_ok_text(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let name = text.trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

pub(crate) fn git_resolve(root: &str, reference: &str) -> Option<String> {
    let expr = format!("{reference}^{{commit}}");
    let text = git_ok_text(root, &["rev-parse", "--verify", "--end-of-options", &expr])?;
    let sha = text.trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

pub(crate) fn git_is_ancestor(root: &str, commit: &str, reference: &str) -> bool {
    is_hex_commit(commit) && git_raw(root, &["merge-base", "--is-ancestor", commit, reference]).0 == 0
}

/// Resolve a creation/default hint to `(branch name, full ref)`, requiring
/// a heads/remotes ref (never `/HEAD`) with a resolvable commit.
pub(crate) fn git_named_ref(root: &str, input: &str) -> Option<(String, String)> {
    if !creation_origin_valid(input) {
        return None;
    }
    let full = git_ok_text(root, &["rev-parse", "--symbolic-full-name", "--verify", "--end-of-options", input])?;
    let full = full.trim().to_string();
    if full.ends_with("/HEAD") || git_resolve(root, &full).is_none() {
        return None;
    }
    branch_name_from_full_ref(&full).map(|name| (name, full))
}

pub(crate) fn git_default_branch(root: &str) -> Option<(String, String)> {
    let remotes = git_lines(root, &["remote"]);
    let remote_head = primary_remote(&remotes).and_then(|remote| {
        let r = format!("refs/remotes/{remote}/HEAD");
        let text = git_ok_text(root, &["symbolic-ref", &r])?;
        text.trim().strip_prefix("refs/remotes/").map(str::to_owned)
    });
    let configured = git_ok_text(root, &["config", "init.defaultBranch"])
        .map(|t| t.trim().to_string())
        .filter(|s| !s.is_empty());
    let heads = git_lines(root, &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"]);
    select_default_branch(&remotes, remote_head.as_deref(), configured.as_deref(), &heads)
}

/// Upstream `base()`: reflog creation branch wins; otherwise the default
/// branch only when currently on it. `Ok(None)` = no HEAD yet (data:null);
/// `Err(message)` = DiffError text (-> 503, service "vcs").
pub(crate) fn git_review_base(root: &str) -> Result<Option<Value>, String> {
    if !git_has_head(root) {
        return Ok(None);
    }
    let Some(current) = git_current_branch(root) else {
        return Err("Choose a review base".to_string());
    };
    let history: Vec<(String, String)> = git_lines(
        root,
        &[
            "reflog",
            "show",
            "--max-count=256",
            "--format=%H%x00%gs",
            &format!("refs/heads/{current}"),
        ],
    )
    .iter()
    .filter_map(|line| {
        let (commit, msg) = line.split_once('\0')?;
        if commit.bytes().all(|b| b.is_ascii_hexdigit()) && !commit.is_empty() && !msg.is_empty() {
            Some((commit.to_string(), msg.to_string()))
        } else {
            None
        }
    })
    .collect();
    if let Some((commit, origin)) = creation_hint(&history) {
        if creation_origin_valid(&origin) {
            if let Some((name, full)) = git_named_ref(root, &origin) {
                if name != current && git_is_ancestor(root, &commit, "HEAD") && git_is_ancestor(root, &commit, &full) {
                    return Ok(Some(json!({"name": name, "ref": full, "source": "reflog"})));
                }
            }
        }
    }
    let Some((default_name, default_ref)) = git_default_branch(root) else {
        return Err("Choose a review base".to_string());
    };
    if current != default_name {
        return Err("Choose a review base".to_string());
    }
    let Some((_, full)) = git_named_ref(root, &default_ref) else {
        return Err("The default review base is unavailable".to_string());
    };
    Ok(Some(json!({"name": default_name, "ref": full, "source": "default"})))
}

pub(crate) fn git_status_items(root: &str) -> Vec<VcsItem> {
    let (_, text) = git_raw(
        root,
        &["status", "--porcelain=v1", "--untracked-files=all", "--no-renames", "-z", "--", "."],
    );
    parse_status_z(&text)
}

pub(crate) fn git_diff_items_against(root: &str, reference: &str, target: Option<&str>) -> Vec<VcsItem> {
    let mut args: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-renames", "--name-status", "-z", reference];
    if let Some(t) = target {
        args.push(t);
    }
    args.extend(["--", "."]);
    let (code, text) = git_raw(root, &args);
    if code != 0 {
        return Vec::new();
    }
    parse_name_status_z(&text)
}

pub(crate) fn git_diff_items_cached(root: &str, head: bool) -> Vec<VcsItem> {
    let mut args: Vec<&str> = vec!["diff", "--cached", "--no-ext-diff", "--no-renames", "--name-status", "-z"];
    if head {
        args.push("HEAD");
    }
    args.extend(["--", "."]);
    let (code, text) = git_raw(root, &args);
    if code != 0 {
        return Vec::new();
    }
    parse_name_status_z(&text)
}

pub(crate) fn git_stats_against(root: &str, reference: &str, target: Option<&str>) -> HashMap<String, (u64, u64)> {
    let mut args: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-renames", "--numstat", "-z", reference];
    if let Some(t) = target {
        args.push(t);
    }
    args.extend(["--", "."]);
    let (_, text) = git_raw(root, &args);
    parse_numstat_z(&text).into_iter().map(|(f, a, d)| (f, (a, d))).collect()
}

pub(crate) fn git_stats_cached(root: &str, head: bool) -> HashMap<String, (u64, u64)> {
    let mut args: Vec<&str> = vec!["diff", "--cached", "--no-ext-diff", "--no-renames", "--numstat", "-z"];
    if head {
        args.push("HEAD");
    }
    args.extend(["--", "."]);
    let (_, text) = git_raw(root, &args);
    parse_numstat_z(&text).into_iter().map(|(f, a, d)| (f, (a, d))).collect()
}

pub(crate) fn git_patch_against(root: &str, reference: &str, target: Option<&str>, file: &str, context: u64) -> String {
    let unified = format!("--unified={context}");
    let mut args: Vec<&str> = vec![
        "diff",
        "--patch",
        "--no-ext-diff",
        "--no-renames",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &unified,
        reference,
    ];
    if let Some(t) = target {
        args.push(t);
    }
    args.extend(["--", file]);
    git_raw(root, &args).1
}

pub(crate) fn git_patch_cached(root: &str, head: bool, file: &str, context: u64) -> String {
    let unified = format!("--unified={context}");
    let mut args: Vec<&str> = vec![
        "diff",
        "--cached",
        "--patch",
        "--no-ext-diff",
        "--no-renames",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &unified,
    ];
    if head {
        args.push("HEAD");
    }
    args.extend(["--", file]);
    git_raw(root, &args).1
}

pub(crate) fn git_patch_untracked(root: &str, file: &str, context: u64) -> String {
    // A folder entry (untracked directory) has no patch of its own.
    if file.ends_with('/') {
        return String::new();
    }
    let unified = format!("--unified={context}");
    // `git diff --no-index` exits 1 when files differ; the patch is stdout.
    git_raw(
        root,
        &[
            "diff",
            "--no-index",
            "--patch",
            "--no-ext-diff",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &unified,
            "--",
            "/dev/null",
            file,
        ],
    )
    .1
}

pub(crate) fn git_untracked_stat(root: &str, file: &str) -> (u64, u64) {
    let (_, text) = git_raw(root, &["diff", "--no-index", "--numstat", "--", "/dev/null", file]);
    let mut parts = text.trim().split('\t');
    (parse_count(parts.next().unwrap_or("")), parse_count(parts.next().unwrap_or("")))
}

pub(crate) fn fill_untracked_stats(root: &str, items: &[VcsItem], stats: &mut HashMap<String, (u64, u64)>) {
    for item in items {
        if item.status == "added" && !stats.contains_key(&item.file) && !item.file.ends_with('/') {
            let stat = git_untracked_stat(root, &item.file);
            stats.insert(item.file.clone(), stat);
        }
    }
}

pub(crate) fn merge_items(primary: Vec<VcsItem>, extra: Vec<VcsItem>) -> Vec<VcsItem> {
    let mut out: Vec<VcsItem> = Vec::new();
    for item in primary.into_iter().chain(extra) {
        if !out.iter().any(|i| i.file == item.file) {
            out.push(item);
        }
    }
    out
}

pub(crate) fn vcs_empty_patch(file: &str) -> String {
    format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n")
}

/// Sorted, de-duplicated FileDiff.Info rows for `items`.
pub(crate) fn build_vcs_entries(
    mut items: Vec<VcsItem>,
    stats: &HashMap<String, (u64, u64)>,
    patch_for: &dyn Fn(&VcsItem) -> String,
) -> Vec<Value> {
    items.sort_by(|a, b| a.file.cmp(&b.file));
    items.dedup_by(|a, b| a.file == b.file);
    items
        .iter()
        .map(|item| {
            let (additions, deletions) = stats.get(&item.file).copied().unwrap_or((0, 0));
            let patch = patch_for(item);
            json!({
                "file": item.file,
                "patch": if patch.is_empty() { vcs_empty_patch(&item.file) } else { patch },
                "additions": additions,
                "deletions": deletions,
                "status": item.status,
            })
        })
        .collect()
}

pub(crate) fn vcs_working_entries(root: &str, context: u64) -> Vec<Value> {
    if git_has_head(root) {
        let untracked: Vec<VcsItem> = git_status_items(root).into_iter().filter(|i| i.code == "??").collect();
        let items = merge_items(git_diff_items_against(root, "HEAD", None), untracked);
        let mut stats = git_stats_against(root, "HEAD", None);
        fill_untracked_stats(root, &items, &mut stats);
        let patch_for = |item: &VcsItem| {
            if item.code == "??" {
                git_patch_untracked(root, &item.file, context)
            } else {
                git_patch_against(root, "HEAD", None, &item.file, context)
            }
        };
        build_vcs_entries(items, &stats, &patch_for)
    } else {
        let items = git_status_items(root);
        let mut stats = HashMap::new();
        fill_untracked_stats(root, &items, &mut stats);
        let patch_for = |item: &VcsItem| git_patch_untracked(root, &item.file, context);
        build_vcs_entries(items, &stats, &patch_for)
    }
}

pub(crate) fn vcs_unavailable(message: &str) -> axum::response::Response {
    err_status(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::types::err_body("ServiceUnavailableError", message, vec![("service", json!("vcs"))]),
    )
}

pub(crate) async fn vcs_status(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if s.workerd.is_some() {
        // Workerd profile degrade (workerd.test.ts W9): the bare
        // environment has no VCS, so reads answer as an empty repo
        // instead of the former typed 503.
        return Json(located(&dir, json!([]))).into_response();
    }
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, json!([]))).into_response();
    };
    let mut items = git_status_items(&root);
    let mut stats = if git_has_head(&root) {
        git_stats_against(&root, "HEAD", None)
    } else {
        HashMap::new()
    };
    fill_untracked_stats(&root, &items, &mut stats);
    items.sort_by(|a, b| a.file.cmp(&b.file));
    let data: Vec<Value> = items
        .iter()
        .map(|item| {
            let (additions, deletions) = stats.get(&item.file).copied().unwrap_or((0, 0));
            json!({"file": item.file, "additions": additions, "deletions": deletions, "status": item.status})
        })
        .collect();
    Json(located(&dir, json!(data))).into_response()
}

pub(crate) async fn vcs_branches(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if s.workerd.is_some() {
        // Workerd profile degrade (workerd.test.ts W9): the bare
        // environment has no VCS, so reads answer as an empty repo
        // instead of the former typed 503.
        return Json(located(&dir, json!([]))).into_response();
    }
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, json!([]))).into_response();
    };
    let limit = crate::query_one(&pairs, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(100))
        .unwrap_or(50);
    let search = crate::query_one(&pairs, "search");
    let lines = git_lines(
        &root,
        &[
            "for-each-ref",
            "--sort=refname",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=2)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    );
    Json(located(&dir, json!(parse_branch_refs(&lines, search.as_deref(), limit)))).into_response()
}

pub(crate) async fn vcs_diff(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if s.workerd.is_some() {
        // Workerd profile degrade (workerd.test.ts W9): the bare
        // environment has no VCS, so reads answer as an empty repo
        // instead of the former typed 503.
        return Json(located(&dir, json!([]))).into_response();
    }
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, json!([]))).into_response();
    };
    let mode = crate::query_one(&pairs, "mode").unwrap_or_else(|| "working".to_string());
    let context = crate::query_one(&pairs, "context").and_then(|v| v.parse::<u64>().ok()).unwrap_or(3);
    let entries: Vec<Value> = if mode == "staged" {
        // Legacy r12 mode (not in upstream Mode): index vs HEAD.
        let head = git_has_head(&root);
        let items = git_diff_items_cached(&root, head);
        let stats = git_stats_cached(&root, head);
        let patch_for = |item: &VcsItem| git_patch_cached(&root, head, &item.file, context);
        build_vcs_entries(items, &stats, &patch_for)
    } else if mode == "committed" || mode == "branch" {
        if !git_has_head(&root) {
            if mode == "committed" {
                Vec::new()
            } else {
                vcs_working_entries(&root, context)
            }
        } else {
            let base_ref = crate::query_one(&pairs, "base")
                .filter(|b| !b.is_empty())
                .or_else(|| git_default_branch(&root).map(|(_, r)| r));
            let merge_commit = base_ref.as_ref().and_then(|b| git_resolve(&root, b)).and_then(|resolved| {
                git_ok_text(&root, &["merge-base", &resolved, "HEAD"])
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
            });
            let Some(merge_commit) = merge_commit else {
                let message = match &base_ref {
                    Some(b) => format!("No merge base available for {b}"),
                    None => "No review base available".to_string(),
                };
                return vcs_unavailable(&message);
            };
            if mode == "committed" {
                let items = git_diff_items_against(&root, &merge_commit, Some("HEAD"));
                let stats = git_stats_against(&root, &merge_commit, Some("HEAD"));
                let patch_for = |item: &VcsItem| git_patch_against(&root, &merge_commit, Some("HEAD"), &item.file, context);
                build_vcs_entries(items, &stats, &patch_for)
            } else {
                let untracked: Vec<VcsItem> = git_status_items(&root).into_iter().filter(|i| i.code == "??").collect();
                let items = merge_items(git_diff_items_against(&root, &merge_commit, None), untracked);
                let mut stats = git_stats_against(&root, &merge_commit, None);
                fill_untracked_stats(&root, &items, &mut stats);
                let patch_for = |item: &VcsItem| {
                    if item.code == "??" {
                        git_patch_untracked(&root, &item.file, context)
                    } else {
                        git_patch_against(&root, &merge_commit, None, &item.file, context)
                    }
                };
                build_vcs_entries(items, &stats, &patch_for)
            }
        }
    } else {
        vcs_working_entries(&root, context)
    };
    Json(located(&dir, json!(entries))).into_response()
}

pub(crate) async fn vcs_base(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if s.workerd.is_some() {
        // Workerd profile degrade (W9): base reads as null.
        return Json(located(&dir, Value::Null)).into_response();
    }
    // Injected SdkPlugins provider seam (`vcs.test.ts`): per-request
    // base() outcome reported by the shim; Rust owns bare-{data} success
    // and the 503 failure shape.
    if let Some(over) = crate::routes_misc::take_vcs_override() {
        if over.get("mode").and_then(Value::as_str) == Some("base") {
            if over.get("ok").and_then(Value::as_bool) == Some(true) {
                let data = over.get("data").cloned().unwrap_or(Value::Null);
                return Json(json!({"data": data})).into_response();
            }
            return vcs_unavailable("VCS provider could not resolve a review base");
        }
    }
    let Some(root) = git_toplevel(&dir) else {
        return Json(located(&dir, Value::Null)).into_response();
    };
    match git_review_base(&root) {
        Ok(base) => Json(located(&dir, base.unwrap_or(Value::Null))).into_response(),
        Err(message) => vcs_unavailable(&message),
    }
}

#[cfg(test)]
mod vcs_tests {
    use super::*;

    #[test]
    fn kind_mapping() {
        assert_eq!(vcs_kind("??"), "added");
        assert_eq!(vcs_kind("A "), "added");
        assert_eq!(vcs_kind("AM"), "added");
        assert_eq!(vcs_kind(" D"), "deleted");
        assert_eq!(vcs_kind("AD"), "modified");
        assert_eq!(vcs_kind(" M"), "modified");
        assert_eq!(vcs_kind("UU"), "modified");
    }

    #[test]
    fn default_branch_remote_head_wins() {
        let remotes = vec!["origin".to_string()];
        let heads = vec!["main".to_string(), "feature".to_string()];
        assert_eq!(
            select_default_branch(&remotes, Some("origin/develop"), Some("main"), &heads),
            Some(("develop".to_string(), "origin/develop".to_string()))
        );
    }

    #[test]
    fn default_branch_fallbacks() {
        let none: Vec<String> = Vec::new();
        let heads = vec!["main".to_string(), "master".to_string()];
        assert_eq!(
            select_default_branch(&none, None, None, &heads),
            Some(("main".into(), "main".into()))
        );
        let heads = vec!["feature".to_string(), "master".to_string()];
        assert_eq!(
            select_default_branch(&none, None, None, &heads),
            Some(("master".into(), "master".into()))
        );
        assert_eq!(select_default_branch(&none, None, None, &["feature".to_string()]), None);
        // Configured default beats main/master when it exists locally.
        let heads = vec!["trunk".to_string(), "main".to_string()];
        assert_eq!(
            select_default_branch(&none, None, Some("trunk"), &heads),
            Some(("trunk".into(), "trunk".into()))
        );
        // Configured name absent locally falls through to main.
        assert_eq!(
            select_default_branch(&none, None, Some("missing"), &heads),
            Some(("main".into(), "main".into()))
        );
    }

    #[test]
    fn default_branch_primary_remote() {
        assert_eq!(primary_remote(&["upstream".into(), "origin".into()]), Some("origin".into()));
        assert_eq!(primary_remote(&["fork".into()]), Some("fork".into()));
        assert_eq!(primary_remote(&["fork".into(), "upstream".into()]), Some("upstream".into()));
        assert_eq!(primary_remote(&[]), None);
        // Single non-origin remote HEAD.
        let remotes = vec!["fork".to_string()];
        assert_eq!(
            select_default_branch(&remotes, Some("fork/dev"), None, &[]),
            Some(("dev".to_string(), "fork/dev".to_string()))
        );
        // Remote HEAD naming a different remote is ignored.
        assert_eq!(
            select_default_branch(&remotes, Some("other/dev"), None, &["main".to_string()]),
            Some(("main".into(), "main".into()))
        );
    }

    #[test]
    fn creation_hint_rules() {
        let created = vec![
            ("abc123".to_string(), "commit: feature".to_string()),
            ("def456".to_string(), "branch: Created from main".to_string()),
        ];
        assert_eq!(creation_hint(&created), Some(("def456".into(), "main".into())));
        let renamed = vec![
            (
                "abc123".to_string(),
                "Branch: renamed refs/heads/feature to refs/heads/ambiguous".to_string(),
            ),
            ("def456".to_string(), "branch: Created from main".to_string()),
        ];
        assert_eq!(creation_hint(&renamed), None);
        assert_eq!(creation_hint(&[]), None);
    }

    #[test]
    fn origin_and_ref_name_rules() {
        assert!(creation_origin_valid("main"));
        assert!(creation_origin_valid("refs/heads/main"));
        assert!(creation_origin_valid("origin/main"));
        assert!(!creation_origin_valid("HEAD"));
        assert!(!creation_origin_valid("origin/HEAD"));
        assert!(!creation_origin_valid("main~1"));
        assert!(!creation_origin_valid("a b"));
        assert!(!creation_origin_valid(""));
        assert_eq!(branch_name_from_full_ref("refs/heads/main"), Some("main".into()));
        assert_eq!(branch_name_from_full_ref("refs/heads/feature/x"), Some("feature/x".into()));
        assert_eq!(branch_name_from_full_ref("refs/remotes/origin/main"), Some("main".into()));
        assert_eq!(branch_name_from_full_ref("refs/remotes/origin/HEAD"), None);
        assert_eq!(branch_name_from_full_ref("refs/tags/v1"), None);
    }

    #[test]
    fn parse_status_and_name_status() {
        let items = parse_status_z(" M file.txt\0?? new.txt\0A  staged.txt\0");
        assert_eq!(items.len(), 3);
        assert_eq!((items[0].file.as_str(), items[0].status.as_str()), ("file.txt", "modified"));
        assert_eq!((items[1].file.as_str(), items[1].status.as_str()), ("new.txt", "added"));
        assert_eq!((items[2].file.as_str(), items[2].status.as_str()), ("staged.txt", "added"));
        let items = parse_name_status_z("M\0file.txt\0A\0new.txt\0");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].status, "added");
    }

    #[test]
    fn parse_numstat() {
        assert_eq!(
            parse_numstat_z("1\t2\tfile.txt\0-\t-\tbin.dat\0"),
            vec![("file.txt".to_string(), 1, 2), ("bin.dat".to_string(), 0, 0)]
        );
    }

    #[test]
    fn parse_branches_filters_symref_and_limits() {
        let lines = vec![
            "feature\0".to_string(),
            "main\0".to_string(),
            "origin\0refs/remotes/origin/main".to_string(),
            "origin/main\0".to_string(),
        ];
        assert_eq!(parse_branch_refs(&lines, None, 50), vec!["feature", "main", "origin/main"]);
        assert_eq!(parse_branch_refs(&lines, Some("MAIN"), 50), vec!["main", "origin/main"]);
        assert_eq!(parse_branch_refs(&lines, None, 2), vec!["feature", "main"]);
    }
}
pub(crate) async fn config_shell(_s: State<crate::AppState>) -> Json<Value> {
    let mut shells: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/etc/shells") {
        for line in text.lines() {
            let line = line.trim();
            if !line.is_empty() && !line.starts_with('#') && !shells.iter().any(|item| item == line) {
                shells.push(line.to_string());
            }
        }
    }
    if shells.is_empty() {
        shells = vec!["/bin/bash".to_string(), "/bin/zsh".to_string(), "/bin/sh".to_string()];
    }
    let mut data = Vec::new();
    for shell in shells {
        let shell_path = std::path::Path::new(&shell);
        if !shell_path.is_file() {
            continue;
        }
        let base = shell_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&shell)
            .to_ascii_lowercase();
        let acceptable = base != "fish" && base != "nu";
        let name = if base != "fish" && base != "nu" { base } else { shell.clone() };
        data.push(json!({
            "path": shell,
            "name": name,
            "acceptable": acceptable,
        }));
    }
    Json(Value::Array(data))
}

pub(crate) async fn accept_list(State(s): State<crate::AppState>) -> Json<Value> {
    Json(located(&s.directory, json!([])))
}
pub(crate) async fn mcp_resource_catalog(
    State(s): State<crate::AppState>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let dir = crate::request_dir(&s, &pairs, &headers);
    if let Some(g) = crate::loc_gate(&dir) {
        return g;
    }
    let dir_for_catalog = dir.clone();
    let catalog = tokio::task::spawn_blocking(move || {
        crate::mcp_runtime::ensure_mcp_for_location(&dir_for_catalog);
        crate::mcp_runtime::await_local_mcp_startup(&dir_for_catalog, crate::mcp_runtime::DEFAULT_STARTUP_GRACE);
        crate::mcp_runtime::local_mcp_resource_catalog(&dir_for_catalog)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!("MCP resource catalog task failed: {error}");
        json!({"resources": [], "templates": []})
    });
    Json(located(&dir, catalog)).into_response()
}

/// Built-in Rust-alone browser RPC id (upstream
/// `Browser.Definition`, `plugin-browser/src/rpc.ts:750-751`).
pub(crate) const BROWSER_RPC_ID: &str = "experimental.browser";

/// Browser methods (`Browser.Definition` methods,
/// `rpc.ts:753-778`), in definition order.
pub(crate) const BROWSER_RPC_METHODS: &[&str] = &[
    "attach",
    "state",
    "command",
    "result",
    "tunnel.ticket",
    "tunnel.grant",
    "tunnel.open",
    "tunnel.read",
    "tunnel.write",
    "tunnel.close",
];

/// One RPC definition known to dispatch before any plugin
/// registry exists (upstream `Rpc.Definition {id, methods}`,
/// `schema/src/rpc.ts`). Phase-0 lookup table
/// (`docs/r47-rpc-slice.md` §2/§4): the future per-location
/// registry plugs into `rpc_lookup` below; today the only
/// entry is the built-in browser one.
pub(crate) struct RpcDefinition {
    id: &'static str,
    methods: &'static [&'static str],
}

pub(crate) const RPC_DEFINITIONS: &[RpcDefinition] = &[RpcDefinition {
    id: BROWSER_RPC_ID,
    methods: BROWSER_RPC_METHODS,
}];

/// Dispatch lookup outcome, in upstream order
/// (`core/src/rpc.ts:111-114`): id-miss before method-miss.
pub(crate) enum RpcLookup {
    UnknownId,
    UnknownMethod,
    Known(&'static RpcDefinition),
}

/// Resolve `(rpc_id, method)` against the built-in definitions. The
/// browser definition is location-independent (its executor below
/// keeps its existing per-method location resolution); non-browser
/// ids return `UnknownId` here and `rpc_call` routes them to the
/// per-location plugin registry (`crate::plugin_rpc`), which keys
/// its lookup by the same resolved location (spec §4/§6.2).
pub(crate) fn rpc_lookup(_location_directory: &str, rpc_id: &str, method: &str) -> RpcLookup {
    let Some(definition) = RPC_DEFINITIONS.iter().find(|definition| definition.id == rpc_id) else {
        return RpcLookup::UnknownId;
    };
    if definition.methods.contains(&method) {
        RpcLookup::Known(definition)
    } else {
        RpcLookup::UnknownMethod
    }
}

/// Declared browser-method error (`connection.ts` `call.error(
/// "unavailable", msg, {})`): HTTP 400 `RpcError` with `data: {}`
/// (the encoded `errors.unavailable` struct, `rpc.ts:732`;
/// `handlers/rpc.ts:17-21` includes `data` when set).
pub(crate) fn rpc_declared_unavailable(message: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "unavailable", "message": message, "data": {}})),
    )
        .into_response()
}

/// Input-schema failure (core `rpc.ts:117-119`
/// `failure("rpc.invalid_input", …)`; no `data`, so
/// `handlers/rpc.ts:20` omits it).
pub(crate) fn rpc_invalid_input(message: String) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.invalid_input", "message": message})),
    )
        .into_response()
}

/// Unknown/closed rpcID (core `rpc.ts:109-112` `rpc.unavailable`;
/// `handlers/rpc.ts:14-21` maps it to RpcError 400).
pub(crate) fn rpc_unavailable(rpc_id: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.unavailable", "message": format!("RPC is unavailable: {rpc_id}")})),
    )
        .into_response()
}

/// Known rpcID, unknown method (core `rpc.ts:113-114`
/// `rpc.method_not_found`; same RpcError 400 mapping).
pub(crate) fn rpc_method_not_found(rpc_id: &str, method: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "RpcError", "type": "rpc.method_not_found", "message": format!("Unknown RPC method: {rpc_id}.{method}")})),
    )
        .into_response()
}

/// Plugin handler defect (core `rpc.ts:127-131` `catchDefect` +
/// `handlers/rpc.ts:24-28` outer catch): HTTP 500 with the fixed
/// `rpc.internal` body. The defect text is logged server-side by the
/// caller and never reaches this body (§2.1 of the slice spec).
pub(crate) fn rpc_internal_error() -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"_tag": "RpcInternalError", "type": "rpc.internal", "message": "RPC call failed"})),
    )
        .into_response()
}

/// Output encode failure (core `rpc.ts:139-141`
/// `rpc.invalid_output`; `handlers/rpc.ts:14-15` keeps the
/// RpcInternalError 500 mapping but preserves the type).
pub(crate) fn rpc_invalid_output(message: String) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"_tag": "RpcInternalError", "type": "rpc.invalid_output", "message": message})),
    )
        .into_response()
}

/// Declared plugin error (`handlers/rpc.ts:17-21`: RpcError 400 with
/// `data` included only when defined).
pub(crate) fn rpc_declared_error(error_type: String, message: String, data: Option<Value>) -> axum::response::Response {
    let mut body = json!({"_tag": "RpcError", "type": error_type, "message": message});
    if let Some(data) = data {
        body.as_object_mut()
            .expect("rpc declared error body is an object")
            .insert("data".to_string(), data);
    }
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// Drain queued plugin RPC events for `location` and publish each onto the
/// host event bus. Upstream `rpc.ts:90-104` publishes ephemeral
/// `rpc.{id}.{name}` events through `Bus.publish` with
/// `{location: ref}` (`core/src/rpc.ts:286`, `bus.ts:520-541`); V2Event.rpc
/// requires top-level `location: Location.PublicRef` (`{directory}` only),
/// which `EventBus::envelope` has no parameter for, so insert it after
/// building the envelope (same pattern as `browser_control_envelope`).
pub(crate) fn drain_and_publish_plugin_rpc_events(bus: &crate::events::EventBus, location: &str) {
    for crate::plugin_rpc::PluginEvent {
        event_type,
        location: event_location,
        data,
        ..
    } in crate::plugin_rpc::drain_events(location)
    {
        let mut envelope = bus.envelope(&event_type, None, data);
        if let Some(object) = envelope.as_object_mut() {
            object.insert("location".to_string(), json!({"directory": event_location}));
        }
        bus.publish(envelope);
    }
}

/// Non-browser dispatch: the per-location plugin registry
/// (`crate::plugin_rpc`, docs/r47-rpc-slice.md §6) owns lookup,
/// body parse, and execution on its JS thread; this layer only maps
/// the outcome to the §2.1 wire shapes above. Runs on
/// `spawn_blocking` because the channel wait blocks.
/// Queued `registration.events.emit` events are drained and published
/// after every dispatch outcome (including setup-time events during
/// first load, unknown id/method, invalid input, and join errors).
pub(crate) async fn rpc_plugin_dispatch(
    bus: &crate::events::EventBus,
    location_directory: String,
    rpc_id: String,
    method: String,
    body: axum::body::Bytes,
) -> axum::response::Response {
    if rpc_id == crate::goal::PLUGIN_ID {
        if method != "get" {
            return rpc_method_not_found(&rpc_id, &method);
        }
        let payload: Value = if body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&body) {
                Ok(value) => value,
                Err(error) => return rpc_invalid_input(format!("Invalid RPC input: {error}")),
            }
        };
        let input = payload.get("input").cloned().unwrap_or(Value::Null);
        let Some(state) = crate::app_state_for_location(&location_directory) else {
            return rpc_internal_error();
        };
        return match crate::goal::rpc_get(&state.engine, &input) {
            Ok(value) => Json(json!({"output": value})).into_response(),
            Err(crate::goal::RpcGoalError::InvalidInput(message)) => rpc_invalid_input(message),
        };
    }
    // In-memory SdkPlugins registration seam (`rpc-handler-errors.test.ts`):
    // the shim captured `ctx.rpc.register` handlers in its own process and
    // reported this request's execution outcome; Rust maps it to the wire
    // shapes (defect detail logged only, never echoed).
    if let Some(over) = crate::routes_misc::rpc_override() {
        let seam_rpc = over.get("rpcID").and_then(Value::as_str).unwrap_or("");
        let seam_method = over.get("method").and_then(Value::as_str).unwrap_or("");
        let seam_dir = over.get("directory").and_then(Value::as_str).unwrap_or("");
        if seam_rpc == rpc_id && seam_method == method && (seam_dir.is_empty() || seam_dir == location_directory) {
            crate::routes_misc::clear_rpc_override();
            let outcome = over.get("outcome").cloned().unwrap_or(Value::Null);
            return match outcome.get("kind").and_then(Value::as_str) {
                Some("ok") => match outcome.get("output").cloned() {
                    Some(value) if !value.is_null() => Json(json!({"output": value})).into_response(),
                    _ => Json(json!({})).into_response(),
                },
                Some("invalid_input") => rpc_invalid_input(
                    outcome
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Invalid RPC input")
                        .to_string(),
                ),
                Some("invalid_output") => rpc_invalid_output(
                    outcome
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Invalid RPC output")
                        .to_string(),
                ),
                Some("declared_error") => rpc_declared_error(
                    outcome.get("type").and_then(Value::as_str).unwrap_or("rpc.error").to_string(),
                    outcome
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("RPC call failed")
                        .to_string(),
                    outcome.get("data").cloned(),
                ),
                _ => {
                    let detail = outcome.get("detail").and_then(Value::as_str).unwrap_or("handler defect");
                    tracing::error!(target: "plugin_rpc", rpcID = %rpc_id, method = %method, defect = %detail, "rpc handler failed (shim seam)");
                    rpc_internal_error()
                }
            };
        }
    }
    let loc = location_directory.clone();
    let (id, meth) = (rpc_id.clone(), method.clone());
    let joined = tokio::task::spawn_blocking(move || crate::plugin_rpc::dispatch(&loc, &id, &meth, &body)).await;
    drain_and_publish_plugin_rpc_events(bus, &location_directory);
    let dispatch = match joined {
        Ok(dispatch) => dispatch,
        Err(error) => {
            tracing::error!(target: "plugin_rpc", rpcID = %rpc_id, method = %method, error = %error, "rpc handler failed");
            return rpc_internal_error();
        }
    };
    match dispatch {
        crate::plugin_rpc::PluginDispatch::UnknownId => rpc_unavailable(&rpc_id),
        crate::plugin_rpc::PluginDispatch::UnknownMethod => rpc_method_not_found(&rpc_id, &method),
        crate::plugin_rpc::PluginDispatch::InvalidInput(message) => rpc_invalid_input(message),
        crate::plugin_rpc::PluginDispatch::Outcome(outcome) => match outcome {
            crate::plugin_rpc::PluginOutcome::Ok(Some(value)) => Json(json!({"output": value})).into_response(),
            crate::plugin_rpc::PluginOutcome::Ok(None) => Json(json!({})).into_response(),
            crate::plugin_rpc::PluginOutcome::DeclaredError { error_type, message, data } => rpc_declared_error(error_type, message, data),
            crate::plugin_rpc::PluginOutcome::InvalidInput(message) => rpc_invalid_input(message),
            crate::plugin_rpc::PluginOutcome::InvalidOutput(message) => rpc_invalid_output(message),
            crate::plugin_rpc::PluginOutcome::Defect(detail) => {
                tracing::error!(target: "plugin_rpc", rpcID = %rpc_id, method = %method, defect = %detail, "rpc handler failed");
                rpc_internal_error()
            }
        },
    }
}

/// `(sessionID, connectionID)` from a browser RPC `input`
/// (`attachment` schema, `rpc.ts:713`): both required strings.
pub(crate) fn browser_rpc_attachment(input: &Value) -> Result<(String, String), String> {
    let field = |name: &str| {
        input
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("Invalid RPC input: {name} is required and must be a non-empty string."))
    };
    Ok((field("sessionID")?, field("connectionID")?))
}

/// `TunnelTarget {host, port}` (`rpc.ts:715-718`): host 1..=253
/// chars matching `^[a-zA-Z0-9._:%-]+$`, port 1..=65535.
pub(crate) fn browser_rpc_target(input: &Value) -> Result<(String, u16), String> {
    let target = input
        .get("target")
        .ok_or_else(|| "Invalid RPC input: target is required.".to_owned())?;
    let host = target
        .get("host")
        .and_then(Value::as_str)
        .filter(|host| {
            !host.is_empty()
                && host.len() <= 253
                && host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'%' | b'-'))
        })
        .ok_or_else(|| "Invalid RPC input: target.host is invalid.".to_owned())?
        .to_owned();
    let port = browser_rpc_port(target.get("port"), "target.port")?;
    Ok((host, port))
}

pub(crate) fn browser_rpc_port(value: Option<&Value>, name: &str) -> Result<u16, String> {
    match value.and_then(Value::as_u64) {
        Some(port) if (1..=65535).contains(&port) => Ok(port as u16),
        _ => Err(format!("Invalid RPC input: {name} must be an integer between 1 and 65535.")),
    }
}

/// `requestID` (`request` schema, `rpc.ts:714`): required string.
pub(crate) fn browser_rpc_request_id(input: &Value) -> Result<String, String> {
    input
        .get("requestID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "Invalid RPC input: requestID is required and must be a non-empty string.".to_owned())
}

/// Location directory for a browser control envelope: the
/// attachment binding's location, falling back to the server
/// directory when the binding carries none (ticket-bindings minted
/// in-crate/test seams may leave it `None`).
pub(crate) fn browser_attachment_location<'a>(s: &'a crate::AppState, attachment: &'a crate::tunnel_ws::BrowserAttachment) -> &'a str {
    attachment
        .binding()
        .location_directory
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(&s.directory)
}

/// Build a `rpc.experimental.browser.control` envelope carrying the
/// top-level `location:{directory}` the TS `V2Event.rpc` schema
/// requires (`protocol/groups/event.ts:13-20`; upstream emit
/// `core/src/rpc.ts:286`). `bus.envelope` has no location parameter,
/// so insert it post-envelope at the publish sites.
pub(crate) fn browser_control_envelope(s: &crate::AppState, location_directory: &str, data: Value) -> Value {
    let mut envelope = s.bus.envelope(crate::tunnel_ws::BROWSER_CONTROL_EVENT_TYPE, None, data);
    if let Some(object) = envelope.as_object_mut() {
        object.insert("location".to_string(), json!({"directory": location_directory}));
    }
    envelope
}

/// Publish a browser `command` control (`Control` union member,
/// `rpc.ts:740-744`): the desktop fetches the parked command via
/// the `command` RPC. Emission lives here (bus owner), next to
/// `publish_browser_attached_control`'s pattern.
pub(crate) fn publish_browser_command_control(s: &crate::AppState, connection_id: &str, request_id: &str, location_directory: &str) {
    s.bus.publish(browser_control_envelope(
        s,
        location_directory,
        json!({"type": "command", "connectionID": connection_id, "requestID": request_id}),
    ));
}

/// Drain the registry's pre-attachment command queue for
/// `(session, connection)` into `attachment`, emitting a
/// `command` control per delivered command (`dispatch-command`,
/// `connection.ts:194-200`). Returns nothing; callers run this
/// right after a registration (attach or ticket fallback).
pub(crate) fn deliver_parked_browser_commands(
    s: &crate::AppState,
    attachment: &crate::tunnel_ws::BrowserAttachment,
    session_id: &str,
    connection_id: &str,
) {
    let drained = crate::tunnel_ws::browser_attachment_registry().drain_parked_commands(session_id, connection_id);
    for (request_id, command) in drained {
        if attachment.park_command(&request_id, command) {
            publish_browser_command_control(s, connection_id, &request_id, browser_attachment_location(s, attachment));
        }
    }
}

/// `tunnelID` (`tunnel` schema, `rpc.ts:720`: `short`, ≤2048 chars).
pub(crate) fn browser_rpc_tunnel_id(input: &Value) -> Result<String, String> {
    input
        .get("tunnelID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 2048)
        .map(str::to_owned)
        .ok_or_else(|| "Invalid RPC input: tunnelID is required and must be a string of at most 2048 characters.".to_owned())
}

/// Resolve `experimental.browser_stream_tunnel` for `directory`
/// (upstream `flags.enabled("browser_stream_tunnel")`,
/// `internal.ts:303`): `OPENCODE_FLAGS` explicit/`all` first, then
/// config `experimental.browser_stream_tunnel` (find-last), then
/// `experimental.all_flags` (find-last), then the build-channel
/// default (on for local/dev — the key is neither opt-in-only nor
/// local-only, `schema/config/flag.ts:40-59`; `config.rs`
/// `resolve_feature_flags` precedence, narrowed to this key).
pub(crate) fn browser_stream_tunnel_enabled(directory: &str) -> bool {
    if let Ok(flags) = std::env::var("OPENCODE_FLAGS") {
        let mut explicit: Option<bool> = None;
        let mut wildcard = false;
        for part in flags.split(',') {
            match part.trim() {
                "browser_stream_tunnel" => explicit = Some(true),
                "-browser_stream_tunnel" => explicit = Some(false),
                "all" => wildcard = true,
                "-all" => wildcard = false,
                _ => {}
            }
        }
        if let Some(value) = explicit {
            return value;
        }
        if wildcard {
            return true;
        }
    }
    let docs = crate::config::config_documents(directory);
    fn experimental_of<'a>(entry: &'a Value) -> Option<&'a Value> {
        if entry.get("type").and_then(Value::as_str) == Some("document") {
            entry.pointer("/info/experimental")
        } else {
            None
        }
    }
    let experimental = experimental_of;
    if let Some(value) = docs.iter().rev().find_map(|entry| {
        experimental(entry)
            .and_then(|exp| exp.get("browser_stream_tunnel"))
            .and_then(Value::as_bool)
    }) {
        return value;
    }
    if docs
        .iter()
        .rev()
        .find_map(|entry| experimental(entry).and_then(|exp| exp.get("all_flags")).and_then(Value::as_bool))
        .unwrap_or(false)
    {
        return true;
    }
    let channel = crate::types::env_var_compat("OPENCODE_RUST_CHANNEL")
        .ok()
        .or_else(|| std::env::var("RUST_SHIM_CHANNEL").ok())
        .unwrap_or_else(|| "dev".to_owned());
    channel == "dev" || channel == "local"
}

pub(crate) async fn rpc_call(
    State(s): State<crate::AppState>,
    axum::extract::Path((rpc_id, method)): axum::extract::Path<(String, String)>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    body: axum::body::Bytes,
) -> impl axum::response::IntoResponse {
    // Phase-0 dispatch (docs/r47-rpc-slice.md §2; upstream
    // `core/src/rpc.ts:109-114`): resolve the location, then look
    // the id up before the method, and both before the body
    // parse — an unknown id keeps the empty-registry reply
    // `rpc.unavailable` even with a malformed body, while a
    // known id with an unknown method is `rpc.method_not_found`.
    // `rpc_lookup` knows only the built-in browser definition
    // (`RPC_DEFINITIONS`); non-browser ids go to the per-location
    // Promise-plugin registry (`crate::plugin_rpc`), where a JS
    // plugin registers the id/method and handler/schema defects
    // occur in-process (rpc-handler-errors.test.ts:41-50).
    // Implemented browser methods are the exact
    // `Browser.Definition` ids (`rpc.ts:753-778`): `attach` /
    // `state` / `command` / `result` / `tunnel.ticket` /
    // `tunnel.grant` / `tunnel.open` / `tunnel.read` /
    // `tunnel.write` / `tunnel.close`.
    // Divergences from upstream dispatch, by design for the
    // Rust-alone slice (no JS execution):
    // - `attach` registers + parks here (upstream
    //   `connection.ts:268-327`) but emits `attached` immediately:
    //   upstream waits for the permission grant sync
    //   (`syncPermissions`, `machine.ts:295-308` →
    //   `connection.ts:222-248`, session.update with the browser
    //   ACCESS rules) — Rust has no plugin-host permission sync
    //   to wait on, so emission is at registration, exactly once
    //   via `take_attached_emission`.
    // - `tunnel.ticket` with a live attachment only mints, bound
    //   to that attachment's generation (upstream
    //   `connection.ts:357-410`); with **no** attachment it keeps
    //   the r36 fallback of registering one here (mint + parked
    //   `attached` emission), since pre-r37 black-box callers
    //   drive ticket-first.
    // - A dropped `attach` HTTP future cannot be observed through
    //   the consumed `Bytes` body, so — unlike upstream
    //   (`connection.ts:317-325`, detach unless a WS mux owns
    //   liveness) — a parked attachment lives until replaced,
    //   unregistered, or its mux ends naturally.
    // - `command` accepts an optional `command` payload simulating
    //   the in-process tool-origin `request.started`
    //   (`connection.ts:494-533`, `machine.ts:344-359`), which has
    //   no Rust counterpart: payload present = park (+ emit the
    //   `command` control, or queue pre-attachment for delivery
    //   at registration); absent = fetch the parked `Command`
    //   (`selectPendingCommand`, `connection.ts:339-350`).
    let pairs = crate::parse_raw_query(raw_query.as_deref().unwrap_or(""));
    let location_directory = crate::config::resolve_location_dir(&s.directory, &pairs);
    match rpc_lookup(&location_directory, &rpc_id, &method) {
        // Non-browser ids fall through to the per-location plugin
        // registry (`crate::plugin_rpc`), which repeats the same
        // id-then-method lookup against its meta mirror before any
        // body parse (docs/r47-rpc-slice.md §2/§6.2).
        RpcLookup::UnknownId => return rpc_plugin_dispatch(&s.bus, location_directory, rpc_id, method, body).await,
        RpcLookup::UnknownMethod => return rpc_method_not_found(&rpc_id, &method),
        RpcLookup::Known(_) => {}
    }
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value,
            Err(error) => return rpc_invalid_input(format!("Invalid RPC input: {error}")),
        }
    };
    let input = payload.get("input").cloned().unwrap_or(Value::Null);
    const NO_ATTACHMENT: &str = "Browser attachment is unavailable; its network connections were closed.";
    match method.as_str() {
        "attach" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            // `version: Literal(4)` (`rpc.ts:754`).
            if input.get("version").and_then(Value::as_u64) != Some(4) {
                return rpc_invalid_input("Invalid RPC input: version must be 4.".to_owned());
            }
            // Session gate (`connection.ts:270-274`): unknown
            // session, or one belonging to another location.
            let Some(info) = session_info(&s, &session_id) else {
                return rpc_declared_unavailable("Session not found.");
            };
            let pairs = crate::parse_raw_query(raw_query.as_deref().unwrap_or(""));
            let location_directory = crate::query_one(&pairs, "location[directory]")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| s.directory.clone());
            if let Some(session_directory) = session_directory(&info)
                && session_directory != location_directory
            {
                return rpc_declared_unavailable("Session belongs to another location.");
            }
            // Snapshot stream enablement at attach
            // (`connection.ts:277-292`); park per-session
            // (replacement resolves any prior attach parked).
            let stream_enabled = browser_stream_tunnel_enabled(&s.directory);
            let generation = crate::tunnel_ws::next_browser_generation(&session_id, &connection_id);
            let binding = crate::tunnel_ws::BrowserTicketBinding {
                session_id: Some(session_id.clone()),
                connection_id: Some(connection_id.clone()),
                location_directory: Some(location_directory),
                generation,
                protocol: Some(crate::tunnel_ws::BROWSER_TUNNEL_PROTOCOL_VERSION),
            };
            let Some(attachment) = crate::tunnel_ws::browser_attachment_registry().park_attachment(binding, stream_enabled) else {
                return rpc_declared_unavailable("Browser is unavailable.");
            };
            // Permission-sync point: upstream emits `attached`
            // only after `syncPermissions` grants the session's
            // browser rules (`machine.ts:295-308`). Rust has no
            // plugin-host sync to wait on — emit now, exactly once
            // (`take_attached_emission` inside the publisher).
            publish_browser_attached_control(&s, &attachment);
            deliver_parked_browser_commands(&s, &attachment, &session_id, &connection_id);
            // Park until closed/replaced (`connection.ts:313-316`):
            // resolves `closed` on detach/mux-end, `replaced` when
            // a newer attach supersedes this session's attachment.
            let outcome = attachment.wait_attach_closed().await;
            Json(json!({"output": outcome})).into_response()
        }
        "state" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(state) = input.get("state").filter(|value| value.is_object()) else {
                return rpc_invalid_input("Invalid RPC input: state is required and must be an object.".to_owned());
            };
            // `isAttachedConnection` gate (`connection.ts:328-338`).
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable("Browser is unavailable.");
            };
            attachment.set_browser_state(state.clone());
            Json(json!({})).into_response()
        }
        "command" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let request_id = match browser_rpc_request_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            if let Some(command) = input.get("command") {
                // Park simulation of the internal `request.started`
                // dispatch (see rpc_call docs): validate the
                // `Command` envelope shape lightly (`rpc.ts:694-700`:
                // action + files required), park, emit control.
                if !command.is_object()
                    || command.get("action").is_none_or(|action| !action.is_object())
                    || command.get("files").is_none_or(|files| !files.is_array())
                {
                    return rpc_invalid_input("Invalid RPC input: command must be an object with action and files.".to_owned());
                }
                match crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) {
                    Some(attachment) => {
                        if !attachment.park_command(&request_id, command.clone()) {
                            return rpc_declared_unavailable("Browser request is no longer available.");
                        }
                        publish_browser_command_control(&s, &connection_id, &request_id, browser_attachment_location(&s, &attachment));
                        Json(json!({})).into_response()
                    }
                    None => {
                        // No attachment yet: queue for delivery at
                        // registration (attach drains + emits).
                        if !crate::tunnel_ws::browser_attachment_registry().park_command(
                            &session_id,
                            &connection_id,
                            &request_id,
                            command.clone(),
                        ) {
                            return rpc_declared_unavailable("Browser request is no longer available.");
                        }
                        Json(json!({})).into_response()
                    }
                }
            } else {
                // Fetch (`connection.ts:339-350`): peek the parked
                // command; absent (or no attachment) is unavailable.
                let pending = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id)
                    .and_then(|attachment| attachment.pending_command(&request_id));
                match pending {
                    Some(command) => Json(json!({"output": command})).into_response(),
                    None => rpc_declared_unavailable("Browser request is no longer available."),
                }
            }
        }
        "result" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let request_id = match browser_rpc_request_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let outcome = input
                .get("outcome")
                .filter(|value| value.is_object() && matches!(value.get("type").and_then(Value::as_str), Some("success" | "failure")));
            let Some(outcome) = outcome else {
                return rpc_invalid_input("Invalid RPC input: outcome is required and must be a success/failure object.".to_owned());
            };
            // `isAttachedConnection` gate (`connection.ts:351-356`);
            // settling an unknown requestID is an upstream no-op
            // success (`machine.ts:361-374`).
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable("Browser is unavailable.");
            };
            attachment.settle_command(&request_id, outcome.clone());
            Json(json!({})).into_response()
        }
        "tunnel.ticket" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            if let Some(protocol) = input.get("protocol")
                && protocol.as_u64() != Some(1)
            {
                return rpc_invalid_input("Invalid RPC input: protocol must be 1.".to_owned());
            }
            // Live attachment (registered by `attach`, or an
            // earlier ticket fallback): mint only, bound to its
            // generation — no re-registration, no re-emission of
            // `attached` (upstream `connection.ts:357-410`;
            // disabled snapshot -> unavailable `:363-365`).
            if let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) {
                if !attachment.stream_enabled() {
                    return rpc_declared_unavailable("Browser stream tunnel is disabled.");
                }
                let Some(ticket) = crate::tunnel_ws::browser_ticket_store().mint(attachment.binding().clone()) else {
                    return rpc_declared_unavailable("Too many pending browser tunnel upgrade tickets.");
                };
                return Json(json!({
                    "output": {
                        "ticket": ticket,
                        "expiresIn": crate::tunnel_ws::BROWSER_TUNNEL_TICKET_TTL_SECS,
                        "protocol": 1,
                        "path": crate::tunnel_ws::BROWSER_TUNNEL_PATH,
                    }
                }))
                .into_response();
            }
            if !browser_stream_tunnel_enabled(&s.directory) {
                return rpc_declared_unavailable("Browser stream tunnel is disabled.");
            }
            let pairs = crate::parse_raw_query(raw_query.as_deref().unwrap_or(""));
            let location_directory = crate::query_one(&pairs, "location[directory]")
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    input
                        .pointer("/location/directory")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| s.directory.clone());
            let generation = crate::tunnel_ws::next_browser_generation(&session_id, &connection_id);
            let binding = crate::tunnel_ws::BrowserTicketBinding {
                session_id: Some(session_id),
                connection_id: Some(connection_id),
                location_directory: Some(location_directory),
                generation,
                protocol: Some(crate::tunnel_ws::BROWSER_TUNNEL_PROTOCOL_VERSION),
            };
            let Some(ticket) = crate::tunnel_ws::register_attachment_with_options(binding.clone(), true) else {
                return rpc_declared_unavailable("Too many pending browser tunnel upgrade tickets.");
            };
            // Attached control emission lives HERE, at ticket
            // registration (moved off the WS bind path): upstream
            // emits post-permission-sync from `attach`
            // (`connection.ts:181-193`); exactly once per
            // registration via `take_attached_emission`.
            if let Some(attachment) = crate::tunnel_ws::attachment_for_binding(&binding) {
                publish_browser_attached_control(&s, &attachment);
                if let (Some(session), Some(connection)) = (binding.session_id.as_deref(), binding.connection_id.as_deref()) {
                    deliver_parked_browser_commands(&s, &attachment, session, connection);
                }
            }
            Json(json!({
                "output": {
                    "ticket": ticket,
                    "expiresIn": crate::tunnel_ws::BROWSER_TUNNEL_TICKET_TTL_SECS,
                    "protocol": 1,
                    "path": crate::tunnel_ws::BROWSER_TUNNEL_PATH,
                }
            }))
            .into_response()
        }
        "tunnel.grant" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let (host, port) = match browser_rpc_target(&input) {
                Ok(target) => target,
                Err(message) => return rpc_invalid_input(message),
            };
            let mut ports: Vec<u16> = Vec::new();
            if let Some(list) = input.get("ports") {
                let Some(items) = list.as_array() else {
                    return rpc_invalid_input("Invalid RPC input: ports must be an array.".to_owned());
                };
                for item in items {
                    match browser_rpc_port(Some(item), "ports") {
                        Ok(port) => ports.push(port),
                        Err(message) => return rpc_invalid_input(message),
                    }
                }
            }
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            if !attachment.stream_enabled() {
                return rpc_declared_unavailable("Browser stream tunnel is disabled.");
            }
            match attachment.grant(&host, port, &ports) {
                Ok(()) => Json(json!({})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.open" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let (host, port) = match browser_rpc_target(&input) {
                Ok(target) => target,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            match attachment.open_legacy_tunnel(&host, port).await {
                Ok(tunnel_id) => Json(json!({"output": tunnel_id})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.read" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let tunnel_id = match browser_rpc_tunnel_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            match attachment.read_legacy_tunnel(&tunnel_id).await {
                Ok((data, eof)) => Json(json!({"output": {"data": base64_encode(&data), "eof": eof}})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.write" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let tunnel_id = match browser_rpc_tunnel_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let data_text = input.get("data").and_then(Value::as_str).unwrap_or("");
            let Some(data) = crate::pty_ws::base64_decode(data_text) else {
                return rpc_invalid_input("Invalid RPC input: data must be base64.".to_owned());
            };
            if data.len() > crate::tunnel_mux::MAX_FRAME_PAYLOAD_BYTES {
                return rpc_invalid_input("Invalid RPC input: data exceeds the 64 KiB tunnel chunk limit.".to_owned());
            }
            let end = match input.get("end") {
                None | Some(Value::Null) => false,
                Some(&Value::Bool(value)) => value,
                Some(_) => return rpc_invalid_input("Invalid RPC input: end must be a boolean.".to_owned()),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            match attachment.write_legacy_tunnel(&tunnel_id, &data, end).await {
                Ok(()) => Json(json!({})).into_response(),
                Err(message) => rpc_declared_unavailable(&message),
            }
        }
        "tunnel.close" => {
            let (session_id, connection_id) = match browser_rpc_attachment(&input) {
                Ok(pair) => pair,
                Err(message) => return rpc_invalid_input(message),
            };
            let tunnel_id = match browser_rpc_tunnel_id(&input) {
                Ok(id) => id,
                Err(message) => return rpc_invalid_input(message),
            };
            let Some(attachment) = crate::tunnel_ws::attachment_for_session_connection(&session_id, &connection_id) else {
                return rpc_declared_unavailable(NO_ATTACHMENT);
            };
            attachment.close_legacy_tunnel(&tunnel_id);
            Json(json!({})).into_response()
        }
        _ => unreachable!("rpc_lookup Known gate above"),
    }
}

pub fn purge_session_interactions(session_id: &str) {
    // Settle prompt-loop permission waiters for the session as rejects
    // (upstream settles pending asks on session delete) so a blocked
    // prompt loop cannot hang on a purged request.
    let waiter_keys: Vec<(String, String)> = lock_permission_waiters()
        .keys()
        .filter(|(session, _)| session == session_id)
        .cloned()
        .collect();
    for (session, request_id) in waiter_keys {
        wake_permission_waiter(
            &session,
            &request_id,
            PermissionReply {
                decision: "reject".to_string(),
                message: None,
            },
        );
    }
    lock_permission_requests().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_forms().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_session_env().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    lock_instruction_entries().retain(|r| r.get("sessionID").and_then(|v| v.as_str()) != Some(session_id));
    RUNNING_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|r| r != session_id);
}

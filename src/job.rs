//! Process-local background job registry backing the experimental job API.
//!
//! Upstream persists background jobs in a `job` SQLite table keyed by
//! `notification_id` (`packages/core/src/job/sql.ts`): `id`, `session_id`,
//! `child_session_id`, `kind`, `title`, `status`, `output`, `error`,
//! `recovery`, timestamps. Here jobs carry live cancellation closures and
//! interrupt handles (tokio tasks / child pids), and the server has no
//! restart recovery for them, so this store is deliberately in-memory.
//! Terminal jobs are retained in a bounded ring of the most recent
//! [`COMPLETED_RETENTION`] entries; running jobs are never evicted.
//!
//! The wire shape mirrors `Job.Info` in `docs/spec/openapi.json`
//! (`packages/schema/src/job.ts`): common `kind`/`id`/`sessionID`/`status`/
//! optional `title`/`time{started,completed?}` plus kind-specific fields.

use serde_json::{Map, Value, json};
use std::sync::Mutex;

/// Terminal jobs kept after they finish. Matches upstream's
/// `COMPLETED_LIMIT = 25` (`packages/core/src/job.ts`).
pub const COMPLETED_RETENTION: usize = 25;

/// Session ID used by background jobs that are not owned by a real
/// session (for example a location-scoped video generation request).
pub const GLOBAL_SESSION_ID: &str = "ses_global";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Shell,
    Subagent,
    Image,
    Video,
    CodeMode,
}

impl JobKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "shell" => Some(Self::Shell),
            "subagent" => Some(Self::Subagent),
            "image" => Some(Self::Image),
            "video" => Some(Self::Video),
            "codemode" => Some(Self::CodeMode),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Subagent => "subagent",
            Self::Image => "image",
            Self::Video => "video",
            Self::CodeMode => "codemode",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl JobStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "error" => Some(Self::Error),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Kind-specific data required by the `Job.Info` union variants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobSpec {
    Shell {
        shell_id: String,
        command: String,
    },
    Subagent {
        child_session_id: String,
        agent: String,
        description: String,
    },
    Image {
        path: String,
        model: String,
    },
    Video {
        path: String,
    },
    CodeMode,
}

impl JobSpec {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Shell { .. } => JobKind::Shell,
            Self::Subagent { .. } => JobKind::Subagent,
            Self::Image { .. } => JobKind::Image,
            Self::Video { .. } => JobKind::Video,
            Self::CodeMode => JobKind::CodeMode,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobInfo {
    pub id: String,
    pub session_id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub title: Option<String>,
    pub started: i64,
    pub completed: Option<i64>,
    pub spec: JobSpec,
}

impl JobInfo {
    /// `Job.Info` wire JSON (`additionalProperties: false` per variant).
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("kind".into(), json!(self.kind.as_str()));
        out.insert("id".into(), json!(self.id));
        out.insert("sessionID".into(), json!(self.session_id));
        out.insert("status".into(), json!(self.status.as_str()));
        if let Some(title) = &self.title {
            out.insert("title".into(), json!(title));
        }
        let mut time = Map::new();
        time.insert("started".into(), json!(self.started));
        if let Some(completed) = self.completed {
            time.insert("completed".into(), json!(completed));
        }
        out.insert("time".into(), Value::Object(time));
        match &self.spec {
            JobSpec::Shell { shell_id, command } => {
                out.insert("shellID".into(), json!(shell_id));
                out.insert("command".into(), json!(command));
            }
            JobSpec::Subagent {
                child_session_id,
                agent,
                description,
            } => {
                out.insert("childSessionID".into(), json!(child_session_id));
                out.insert("agent".into(), json!(agent));
                out.insert("description".into(), json!(description));
            }
            JobSpec::Image { path, model } => {
                out.insert("path".into(), json!(path));
                out.insert("model".into(), json!(model));
            }
            JobSpec::Video { path } => {
                out.insert("path".into(), json!(path));
            }
            JobSpec::CodeMode => {}
        }
        Value::Object(out)
    }
}

impl JobInfo {
    /// Inverse of [`JobInfo::to_json`] for seam snapshots reported by the
    /// upstream shim (injected TS `Job.Service.backgroundJobs` outcomes).
    /// Returns `None` on any missing/invalid required field.
    pub fn from_json(value: &Value) -> Option<Self> {
        let kind = JobKind::parse(value.get("kind")?.as_str()?)?;
        let status = JobStatus::parse(value.get("status")?.as_str()?)?;
        let spec = match kind {
            JobKind::Shell => JobSpec::Shell {
                shell_id: value.get("shellID")?.as_str()?.to_string(),
                command: value.get("command")?.as_str()?.to_string(),
            },
            JobKind::Subagent => JobSpec::Subagent {
                child_session_id: value.get("childSessionID")?.as_str()?.to_string(),
                agent: value.get("agent")?.as_str()?.to_string(),
                description: value.get("description")?.as_str()?.to_string(),
            },
            JobKind::Image => JobSpec::Image {
                path: value.get("path")?.as_str()?.to_string(),
                model: value.get("model")?.as_str()?.to_string(),
            },
            JobKind::Video => JobSpec::Video {
                path: value.get("path")?.as_str()?.to_string(),
            },
            JobKind::CodeMode => JobSpec::CodeMode,
        };
        Some(Self {
            id: value.get("id")?.as_str()?.to_string(),
            session_id: value.get("sessionID")?.as_str()?.to_string(),
            kind,
            status,
            title: value.get("title").and_then(Value::as_str).map(str::to_string),
            started: value.pointer("/time/started")?.as_i64()?,
            completed: value.pointer("/time/completed").and_then(Value::as_i64),
            spec,
        })
    }
}

pub type JobCancel = Box<dyn FnOnce() + Send + 'static>;

pub struct JobStart {
    pub id: String,
    pub session_id: String,
    pub title: Option<String>,
    pub spec: JobSpec,
    /// Whether the job is immediately visible in list output. Foreground work
    /// stays hidden until moved to the background (`session.background`).
    pub background: bool,
    pub cancel: Option<JobCancel>,
}

#[derive(Clone, Debug, Default)]
pub struct JobFilter {
    pub session_id: Option<String>,
    pub kind: Option<JobKind>,
    pub status: Option<JobStatus>,
    pub descendants: bool,
}

struct JobEntry {
    info: JobInfo,
    backgrounded: bool,
    cancel: Option<JobCancel>,
}

struct StoreInner {
    entries: Vec<JobEntry>,
    completed_retention: usize,
}

pub struct JobStore {
    inner: Mutex<StoreInner>,
}

impl Default for JobStore {
    fn default() -> Self {
        Self::new()
    }
}

impl JobStore {
    pub fn new() -> Self {
        Self::with_completed_retention(COMPLETED_RETENTION)
    }

    pub fn with_completed_retention(completed_retention: usize) -> Self {
        Self {
            inner: Mutex::new(StoreInner {
                entries: Vec::new(),
                completed_retention,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StoreInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start a job, returning its initial info. A still-running job with the
    /// same id is returned unchanged (upstream `Job.start` dedupe); a finished
    /// entry with that id is replaced.
    pub fn start(&self, input: JobStart) -> JobInfo {
        let now = crate::types::now_ms();
        let kind = input.spec.kind();
        let mut inner = self.lock();
        if let Some(index) = inner.entries.iter().position(|entry| entry.info.id == input.id) {
            if inner.entries[index].info.status == JobStatus::Running {
                return inner.entries[index].info.clone();
            }
            inner.entries.remove(index);
        }
        let info = JobInfo {
            id: input.id,
            session_id: input.session_id,
            kind,
            status: JobStatus::Running,
            title: input.title,
            started: now,
            completed: None,
            spec: input.spec,
        };
        inner.entries.push(JobEntry {
            info: info.clone(),
            backgrounded: input.background,
            cancel: input.cancel,
        });
        trim_locked(&mut inner);
        info
    }

    pub fn get(&self, id: &str) -> Option<JobInfo> {
        self.lock()
            .entries
            .iter()
            .find(|entry| entry.info.id == id)
            .map(|entry| entry.info.clone())
    }

    /// Mark a running job as finished. Returns the updated info only when the
    /// job was running; already-terminal/unknown jobs are a no-op.
    pub fn finish(&self, id: &str, status: JobStatus) -> Option<JobInfo> {
        if !status.is_terminal() {
            return None;
        }
        let mut inner = self.lock();
        let now = crate::types::now_ms();
        let updated = {
            let entry = inner.entries.iter_mut().find(|entry| entry.info.id == id)?;
            if entry.info.status != JobStatus::Running {
                return None;
            }
            entry.info.status = status;
            entry.info.completed = Some(now);
            entry.cancel = None;
            entry.info.clone()
        };
        trim_locked(&mut inner);
        Some(updated)
    }

    /// Finish a running job only if it has the expected kind and is visible.
    pub fn finish_kind(&self, id: &str, kind: JobKind, status: JobStatus) -> Option<JobInfo> {
        if !status.is_terminal() {
            return None;
        }
        let mut inner = self.lock();
        let now = crate::types::now_ms();
        let updated = {
            let entry = inner
                .entries
                .iter_mut()
                .find(|entry| entry.info.id == id && entry.info.kind == kind)?;
            if entry.info.status != JobStatus::Running {
                return None;
            }
            entry.info.status = status;
            entry.info.completed = Some(now);
            entry.cancel = None;
            entry.info.clone()
        };
        trim_locked(&mut inner);
        Some(updated)
    }

    /// Cancel a running job, invoking its cancel hook outside the lock.
    /// Finished or unknown ids return `None` (upstream `jobs.cancel` no-op).
    pub fn cancel(&self, id: &str) -> Option<JobInfo> {
        self.cancel_with_options(id, false)
    }

    /// Cancel a running job. With `quiet`, the entry is removed immediately
    /// (as if acknowledged) and no cancellation notice is emitted, matching
    /// upstream `jobs.cancel(id, { quiet: true })`.
    pub fn cancel_with_options(&self, id: &str, quiet: bool) -> Option<JobInfo> {
        let mut inner = self.lock();
        let now = crate::types::now_ms();
        let (updated, hook) = {
            let index = inner.entries.iter().position(|entry| entry.info.id == id)?;
            if inner.entries[index].info.status != JobStatus::Running {
                return None;
            }
            let entry = &mut inner.entries[index];
            entry.info.status = JobStatus::Cancelled;
            entry.info.completed = Some(now);
            let updated = entry.info.clone();
            let hook = entry.cancel.take();
            if quiet {
                inner.entries.remove(index);
            }
            (updated, hook)
        };
        if !quiet {
            trim_locked(&mut inner);
        }
        drop(inner);
        if let Some(hook) = hook {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook));
        }
        Some(updated)
    }

    /// Quiet cancellation (remove from list/get, suppress notices).
    pub fn cancel_quiet(&self, id: &str) -> Option<JobInfo> {
        self.cancel_with_options(id, true)
    }

    /// Cancel every running job owned by (or attached as a subagent child of)
    /// the session, returning the cancelled infos.
    pub fn cancel_session(&self, session_id: &str) -> Vec<JobInfo> {
        self.cancel_session_with_options(session_id, false)
    }

    /// Teardown cancel: stop the session's jobs without emitting notices or
    /// leaving entries behind (upstream `jobs.cancelSession(id, { quiet: true })`).
    pub fn cancel_session_quiet(&self, session_id: &str) -> Vec<JobInfo> {
        self.cancel_session_with_options(session_id, true)
    }

    fn cancel_session_with_options(&self, session_id: &str, quiet: bool) -> Vec<JobInfo> {
        let ids: Vec<String> = {
            let inner = self.lock();
            inner
                .entries
                .iter()
                .filter(|entry| entry.info.status == JobStatus::Running && matches_session(&entry.info, session_id))
                .map(|entry| entry.info.id.clone())
                .collect()
        };
        ids.into_iter().filter_map(|id| self.cancel_with_options(&id, quiet)).collect()
    }

    /// Mark one running job as backgrounded (visible in list output and able
    /// to notify its session). Returns the updated info when found running.
    pub fn background_job(&self, id: &str) -> Option<JobInfo> {
        let mut inner = self.lock();
        let entry = inner
            .entries
            .iter_mut()
            .find(|entry| entry.info.id == id && entry.info.status == JobStatus::Running)?;
        entry.backgrounded = true;
        Some(entry.info.clone())
    }

    /// Mark running foreground jobs for the session as backgrounded, returning
    /// the newly moved infos (upstream `jobs.backgroundAll({ sessionID })`).
    pub fn background_session(&self, session_id: &str) -> Vec<JobInfo> {
        let mut inner = self.lock();
        let mut moved = Vec::new();
        for entry in inner.entries.iter_mut() {
            if entry.info.status == JobStatus::Running && !entry.backgrounded && matches_session(&entry.info, session_id) {
                entry.backgrounded = true;
                moved.push(entry.info.clone());
            }
        }
        moved
    }

    /// Active and unconsumed background jobs matching the filter. Foreground
    /// jobs remain hidden until backgrounded. `parent_of` resolves a session's
    /// parent for the `descendants` filter; cycle-safe.
    pub fn list(&self, filter: &JobFilter, parent_of: &impl Fn(&str) -> Option<String>) -> Vec<JobInfo> {
        let entries: Vec<JobInfo> = {
            let inner = self.lock();
            inner
                .entries
                .iter()
                .filter(|entry| entry.backgrounded)
                .map(|entry| entry.info.clone())
                .collect()
        };
        filter_jobs(entries, filter, parent_of)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().entries.len()
    }
}

/// Filter snapshot/native job infos by kind/status/session (+descendants),
/// preserving input order. Shared by [`JobStore::list`] and the env-gated
/// job seam snapshot path.
pub fn filter_jobs(entries: Vec<JobInfo>, filter: &JobFilter, parent_of: &impl Fn(&str) -> Option<String>) -> Vec<JobInfo> {
    entries
        .into_iter()
        .filter(|info| {
            if filter.kind.is_some_and(|kind| info.kind != kind) {
                return false;
            }
            if filter.status.is_some_and(|status| info.status != status) {
                return false;
            }
            let Some(session_id) = filter.session_id.as_deref() else {
                return true;
            };
            if filter.descendants {
                descends(info.session_id.as_str(), session_id, parent_of)
            } else {
                info.session_id == session_id
            }
        })
        .collect()
}

fn matches_session(info: &JobInfo, session_id: &str) -> bool {
    if info.session_id == session_id {
        return true;
    }
    matches!(
        &info.spec,
        JobSpec::Subagent {
            child_session_id,
            ..
        } if child_session_id == session_id
    )
}

fn descends(from: &str, ancestor: &str, parent_of: &impl Fn(&str) -> Option<String>) -> bool {
    let mut current = Some(from.to_owned());
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = current {
        if id == ancestor {
            return true;
        }
        if !seen.insert(id.clone()) {
            return false;
        }
        current = parent_of(&id);
    }
    false
}

fn trim_locked(inner: &mut StoreInner) {
    let terminal = inner.entries.iter().filter(|entry| entry.info.status.is_terminal()).count();
    let mut excess = terminal.saturating_sub(inner.completed_retention);
    if excess == 0 {
        return;
    }
    inner.entries.retain(|entry| {
        if excess > 0 && entry.info.status.is_terminal() {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

/// Register the background job for a child session created with a `parentID`.
/// The job id is the child session id, matching upstream `SubagentJob.start`.
pub fn start_subagent(
    engine: &std::sync::Arc<crate::session::Engine>,
    jobs: &JobStore,
    bus: &crate::events::EventBus,
    parent_id: &str,
    child: &Value,
) -> Option<JobInfo> {
    let child_id = child.get("id").and_then(Value::as_str)?.to_owned();
    let agent = child
        .get("agent")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("subagent")
        .to_owned();
    let description = child
        .get("title")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("Subagent")
        .to_owned();
    Some(start_subagent_job(engine, jobs, bus, parent_id, &child_id, &agent, &description))
}

pub fn start_subagent_job(
    engine: &std::sync::Arc<crate::session::Engine>,
    jobs: &JobStore,
    bus: &crate::events::EventBus,
    parent_id: &str,
    child_id: &str,
    agent: &str,
    description: &str,
) -> JobInfo {
    let cancel_engine = engine.clone();
    let cancel_child = child_id.to_string();
    let info = jobs.start(JobStart {
        id: child_id.to_string(),
        session_id: parent_id.to_owned(),
        title: Some(description.to_owned()),
        spec: JobSpec::Subagent {
            child_session_id: child_id.to_string(),
            agent: agent.to_owned(),
            description: description.to_owned(),
        },
        background: true,
        cancel: Some(Box::new(move || {
            crate::session::lock_unpoisoned(&cancel_engine.cancelled).insert(cancel_child);
        })),
    });
    publish_updated(bus, &info);
    info
}

/// Run a subagent child to idle on a detached task, draining any steered
/// follow-up user inbox items, then settle its job and deliver the
/// `<background-result kind="subagent">` notice to the parent.
pub fn spawn_subagent_runner(engine: std::sync::Arc<crate::session::Engine>, jobs: std::sync::Arc<JobStore>, child_id: String) {
    tokio::spawn(async move {
        let mut last_error: Option<String> = None;
        loop {
            if crate::session::lock_unpoisoned(&engine.cancelled).contains(&child_id) {
                finish_subagent_result(&engine, &jobs, &engine.bus, &child_id, true, last_error.as_deref());
                break;
            }
            let result = engine.run_prompt_supervised(&child_id, String::new(), Vec::new(), Vec::new()).await;
            match &result {
                Ok(_) => last_error = None,
                Err(error) => {
                    let message = error.to_string();
                    last_error = Some(message);
                }
            }
            if engine.has_pending_user_inbox(&child_id) {
                continue;
            }
            finish_subagent_result(&engine, &jobs, &engine.bus, &child_id, result.is_ok(), last_error.as_deref());
            break;
        }
    });
}

/// Settle a child session's subagent job when its prompt run ends.
pub fn finish_subagent(
    engine: &std::sync::Arc<crate::session::Engine>,
    jobs: &JobStore,
    bus: &crate::events::EventBus,
    child_id: &str,
    ok: bool,
) -> Option<JobInfo> {
    finish_subagent_result(engine, jobs, bus, child_id, ok, None)
}

pub fn finish_subagent_result(
    engine: &std::sync::Arc<crate::session::Engine>,
    jobs: &JobStore,
    bus: &crate::events::EventBus,
    child_id: &str,
    ok: bool,
    error_detail: Option<&str>,
) -> Option<JobInfo> {
    let status = if !ok {
        JobStatus::Error
    } else if crate::session::lock_unpoisoned(&engine.cancelled).contains(child_id) {
        JobStatus::Cancelled
    } else {
        JobStatus::Completed
    };
    let state = status.as_str();
    if let Some(info) = jobs.finish_kind(child_id, JobKind::Subagent, status) {
        publish_updated(bus, &info);
        if let Some((parent_id, parent_revert)) = engine.deliver_subagent_result_since(child_id, state, error_detail, Some(info.started)) {
            if !parent_revert {
                spawn_subagent_parent_wake(engine, parent_id);
            }
        }
        return Some(info);
    }
    // A subagent job row recovered at boot lives only in SQLite (our live job
    // store is in-memory). Settle the durable row and notify the parent.
    if let Some((parent_id, parent_revert)) = engine.complete_recovered_subagent(child_id, state, error_detail) {
        if !parent_revert {
            spawn_subagent_parent_wake(engine, parent_id);
        }
    }
    None
}

fn spawn_subagent_parent_wake(engine: &std::sync::Arc<crate::session::Engine>, parent_id: String) {
    let engine_wake = engine.clone();
    tokio::spawn(async move {
        // A parent mid-turn cannot be woken concurrently; wait for its
        // current execution to settle, then consume the notice.
        engine_wake.wait_until_idle(&parent_id).await;
        if !engine_wake.exists(&parent_id)
            || !engine_wake
                .list_inbox(&parent_id)
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("synthetic"))
        {
            return;
        }
        if engine_wake.run_prompt_wake_supervised(&parent_id).await.is_err() {
            return;
        }
    });
}

fn clean_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Best-effort SIGTERM to a spawned child process (matching `shell_delete`).
pub fn terminate_pid(pid: u32) {
    let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
}

/// Publish the experimental `experimental.job.updated` event
/// (`{info: Job.Info}`, `packages/schema/src/job.ts`).
pub fn publish_updated(bus: &crate::events::EventBus, info: &JobInfo) {
    bus.publish(bus.envelope("experimental.job.updated", None, json!({"info": info.to_json()})));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn shell_start(id: &str, session: &str, background: bool) -> JobStart {
        JobStart {
            id: id.into(),
            session_id: session.into(),
            title: Some(format!("cmd {id}")),
            spec: JobSpec::Shell {
                shell_id: id.into(),
                command: "echo hi".into(),
            },
            background,
            cancel: None,
        }
    }

    fn no_parent(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn lifecycle_transitions_and_wire_shapes() {
        let store = JobStore::new();
        let started = store.start(JobStart {
            id: "sh_1".into(),
            session_id: "ses_root".into(),
            title: Some("echo hi".into()),
            spec: JobSpec::Shell {
                shell_id: "sh_1".into(),
                command: "echo hi".into(),
            },
            background: true,
            cancel: None,
        });
        assert_eq!(started.status, JobStatus::Running);
        let wire = started.to_json();
        assert_eq!(wire["kind"], json!("shell"));
        assert_eq!(wire["id"], json!("sh_1"));
        assert_eq!(wire["sessionID"], json!("ses_root"));
        assert_eq!(wire["shellID"], json!("sh_1"));
        assert_eq!(wire["command"], json!("echo hi"));
        assert_eq!(wire["time"]["started"], json!(started.started));
        assert!(wire["time"].get("completed").is_none());

        let done = store.finish("sh_1", JobStatus::Completed).expect("running job finishes");
        assert_eq!(done.status, JobStatus::Completed);
        assert!(done.completed.is_some());
        let wire = done.to_json();
        assert_eq!(wire["status"], json!("completed"));
        assert_eq!(wire["time"]["completed"], json!(done.completed.unwrap()));
        assert!(store.finish("sh_1", JobStatus::Error).is_none(), "terminal job is immutable");
    }

    #[test]
    fn all_kind_specs_serialize_required_fields() {
        let store = JobStore::new();
        store.start(JobStart {
            id: "ses_child".into(),
            session_id: "ses_root".into(),
            title: Some("audit".into()),
            spec: JobSpec::Subagent {
                child_session_id: "ses_child".into(),
                agent: "explore".into(),
                description: "audit".into(),
            },
            background: true,
            cancel: None,
        });
        store.start(JobStart {
            id: "img_1".into(),
            session_id: "ses_root".into(),
            title: None,
            spec: JobSpec::Image {
                path: "/tmp/a.png".into(),
                model: "openai/gpt-image-1".into(),
            },
            background: true,
            cancel: None,
        });
        store.start(JobStart {
            id: "video_1".into(),
            session_id: "ses_root".into(),
            title: None,
            spec: JobSpec::Video { path: "/tmp/a.mp4".into() },
            background: true,
            cancel: None,
        });
        store.start(JobStart {
            id: "cm_1".into(),
            session_id: "ses_root".into(),
            title: Some("script".into()),
            spec: JobSpec::CodeMode,
            background: true,
            cancel: None,
        });
        let items = store.list(&JobFilter::default(), &no_parent);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].to_json()["childSessionID"], json!("ses_child"));
        assert_eq!(items[0].to_json()["agent"], json!("explore"));
        assert_eq!(items[0].to_json()["description"], json!("audit"));
        assert_eq!(items[1].to_json()["path"], json!("/tmp/a.png"));
        assert_eq!(items[1].to_json()["model"], json!("openai/gpt-image-1"));
        assert_eq!(items[2].to_json()["path"], json!("/tmp/a.mp4"));
        assert!(items[2].to_json().get("title").is_none());
        assert_eq!(items[3].to_json()["kind"], json!("codemode"));
    }

    #[test]
    fn cancel_runs_hook_once_and_finished_unknown_are_noops() {
        let store = JobStore::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = calls.clone();
        store.start(JobStart {
            cancel: Some(Box::new(move || {
                hook_calls.fetch_add(1, Ordering::SeqCst);
            })),
            ..shell_start("sh_cancel", "ses_1", true)
        });
        let cancelled = store.cancel("sh_cancel").expect("running job cancels");
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(cancelled.completed.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(store.cancel("sh_cancel").is_none(), "second cancel no-op");
        assert!(store.cancel("missing").is_none(), "unknown id no-op");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        store.start(shell_start("sh_done", "ses_1", true));
        store.finish("sh_done", JobStatus::Completed);
        assert!(store.cancel("sh_done").is_none(), "finished job no-op");
        assert_eq!(store.get("sh_done").unwrap().status, JobStatus::Completed);
    }

    #[test]
    fn foreground_hidden_until_backgrounded() {
        let store = JobStore::new();
        store.start(shell_start("sh_fg", "ses_a", false));
        assert!(store.list(&JobFilter::default(), &no_parent).is_empty());
        let moved = store.background_session("ses_a");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, "sh_fg");
        assert_eq!(store.list(&JobFilter::default(), &no_parent).len(), 1);
        assert!(store.background_session("ses_a").is_empty(), "already backgrounded");
    }

    #[test]
    fn filters_kind_status_and_descendants() {
        let store = JobStore::new();
        store.start(shell_start("sh_root", "ses_root", true));
        store.start(shell_start("sh_child", "ses_child", true));
        store.start(shell_start("sh_grand", "ses_grand", true));
        store.start(shell_start("sh_other", "ses_other", true));
        store.finish("sh_child", JobStatus::Completed);
        let parents = |id: &str| match id {
            "ses_child" => Some("ses_root".to_string()),
            "ses_grand" => Some("ses_child".to_string()),
            _ => None,
        };
        let direct = store.list(
            &JobFilter {
                session_id: Some("ses_root".into()),
                ..JobFilter::default()
            },
            &parents,
        );
        assert_eq!(direct.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["sh_root"]);

        let descendants = store.list(
            &JobFilter {
                session_id: Some("ses_root".into()),
                descendants: true,
                ..JobFilter::default()
            },
            &parents,
        );
        assert_eq!(
            descendants.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
            ["sh_root", "sh_child", "sh_grand"]
        );

        let completed = store.list(
            &JobFilter {
                status: Some(JobStatus::Completed),
                ..JobFilter::default()
            },
            &parents,
        );
        assert_eq!(completed.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["sh_child"]);

        let kinds = store.list(
            &JobFilter {
                kind: Some(JobKind::Shell),
                session_id: Some("ses_other".into()),
                ..JobFilter::default()
            },
            &parents,
        );
        assert_eq!(kinds.len(), 1);
        assert_eq!(kinds[0].id, "sh_other");
    }

    #[test]
    fn descendant_filter_cycles_terminate() {
        let store = JobStore::new();
        store.start(shell_start("sh_loop", "ses_a", true));
        let parents = |id: &str| match id {
            "ses_a" => Some("ses_b".into()),
            "ses_b" => Some("ses_a".into()),
            _ => None,
        };
        let items = store.list(
            &JobFilter {
                session_id: Some("ses_root".into()),
                descendants: true,
                ..JobFilter::default()
            },
            &parents,
        );
        assert!(items.is_empty());
    }

    #[test]
    fn completed_retention_is_bounded() {
        let store = JobStore::with_completed_retention(3);
        for i in 0..5 {
            let id = format!("sh_{i}");
            store.start(shell_start(&id, "ses_1", true));
            store.finish(&id, JobStatus::Completed);
        }
        assert_eq!(store.len(), 3);
        let ids: Vec<String> = store.list(&JobFilter::default(), &no_parent).into_iter().map(|j| j.id).collect();
        assert_eq!(ids, ["sh_2", "sh_3", "sh_4"]);
        // Running jobs survive retention pressure.
        store.start(shell_start("sh_run", "ses_1", true));
        store.start(shell_start("sh_new", "ses_1", true));
        store.finish("sh_new", JobStatus::Error);
        assert!(store.get("sh_run").is_some());
        assert_eq!(store.len(), 4);
    }

    #[test]
    fn cancel_session_matches_owner_and_child_session() {
        let store = JobStore::new();
        store.start(shell_start("sh_root", "ses_root", true));
        store.start(JobStart {
            id: "ses_child".into(),
            session_id: "ses_root".into(),
            title: None,
            spec: JobSpec::Subagent {
                child_session_id: "ses_child".into(),
                agent: "explore".into(),
                description: "audit".into(),
            },
            background: true,
            cancel: None,
        });
        store.start(shell_start("sh_child", "ses_child", true));
        store.start(shell_start("sh_other", "ses_other", true));
        let cancelled = store.cancel_session("ses_child");
        let mut ids: Vec<&str> = cancelled.iter().map(|j| j.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["ses_child", "sh_child"]);
        assert_eq!(store.get("sh_root").unwrap().status, JobStatus::Running);
        assert_eq!(store.get("sh_other").unwrap().status, JobStatus::Running);
    }
}

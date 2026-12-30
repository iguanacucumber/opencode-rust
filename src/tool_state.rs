//! Per-session tool baseline tracking for mid-conversation tool updates,
//! ported from upstream `packages/core/src/session/tool-state.ts`.

use crate::providers::tool_updates::{ToolChanges, marker_message};
use crate::storage::Db;
use crate::types::{ChatMessage, ToolDef};
use serde_json::{Value, json};
use std::collections::HashMap;

pub struct Anchors {
    /// Stored message seq -> last request-message index produced by it.
    pub positions: HashMap<i64, usize>,
    pub first: i64,
    pub last: i64,
}

type Entry = (String, String);

#[derive(Clone, Default)]
struct Change {
    after: i64,
    add: Vec<Entry>,
    remove: Vec<String>,
}

struct StoredState {
    model: String,
    epoch_start: i64,
    baseline: Vec<Entry>,
    changes: Vec<Change>,
}

pub struct Applied {
    pub tools: Vec<ToolDef>,
    pub messages: Vec<ChatMessage>,
    pub replayed: bool,
}

fn canonical_tool(tool: &ToolDef) -> Result<(Entry, String), anyhow::Error> {
    let value = serde_json::to_value(tool)?;
    let encoded = serde_json::to_string(&value)?;
    let hash = crate::storage::sha256_hex(encoded.as_bytes());
    Ok(((tool.name.clone(), hash), encoded))
}

fn parse_entries(value: &Value) -> Vec<Entry> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    Some((pair.first()?.as_str()?.to_string(), pair.get(1)?.as_str()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_changes(value: &Value) -> Vec<Change> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let object = item.as_object()?;
                    Some(Change {
                        after: object.get("after")?.as_i64()?,
                        add: parse_entries(object.get("add").unwrap_or(&Value::Null)),
                        remove: object
                            .get("remove")
                            .and_then(Value::as_array)
                            .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn changes_json(changes: &[Change]) -> Value {
    Value::Array(
        changes
            .iter()
            .map(|change| {
                json!({
                    "after": change.after,
                    "add": change.add,
                    "remove": change.remove,
                })
            })
            .collect(),
    )
}

fn baseline_json(baseline: &[Entry]) -> Value {
    json!(baseline)
}

fn load_stored(db: &Db, session_id: &str) -> Result<Option<StoredState>, anyhow::Error> {
    let Some((model, epoch_start, baseline, changes)) = db.load_tool_state(session_id)? else {
        return Ok(None);
    };
    let baseline_value: Value = serde_json::from_str(&baseline)?;
    let changes_value: Value = serde_json::from_str(&changes)?;
    Ok(Some(StoredState {
        model,
        epoch_start,
        baseline: parse_entries(&baseline_value),
        changes: parse_changes(&changes_value),
    }))
}

/// Ordered map helper preserving baseline order then newly added names.
fn fold(baseline: &[Entry], changes: &[Change]) -> Vec<Entry> {
    let mut state: Vec<Entry> = baseline.to_vec();
    for change in changes {
        state.retain(|(name, _)| !change.remove.iter().any(|removed| removed == name));
        for (name, hash) in &change.add {
            if let Some(existing) = state.iter_mut().find(|(candidate, _)| candidate == name) {
                existing.1 = hash.clone();
            } else {
                state.push((name.clone(), hash.clone()));
            }
        }
    }
    state
}

fn diff(previous: &[Entry], current: &[Entry]) -> (Vec<Entry>, Vec<String>) {
    let mut add = Vec::new();
    for entry in current {
        if previous
            .iter()
            .find(|(name, _)| name == &entry.0)
            .is_none_or(|(_, hash)| hash != &entry.1)
        {
            add.push(entry.clone());
        }
    }
    let remove: Vec<String> = previous
        .iter()
        .filter(|(name, _)| !current.iter().any(|(candidate, _)| candidate == name))
        .map(|(name, _)| name.clone())
        .collect();
    (add, remove)
}

fn append_change(baseline: &[Entry], active: &[Change], anchor: i64, current: &[Entry], delta: (Vec<Entry>, Vec<String>)) -> Vec<Change> {
    if active.last().map(|change| change.after) != Some(anchor) {
        let mut next = active.to_vec();
        next.push(Change {
            after: anchor,
            add: delta.0,
            remove: delta.1,
        });
        return next;
    }
    let prior = &active[..active.len() - 1];
    let merged = diff(&fold(baseline, prior), current);
    if merged.0.is_empty() && merged.1.is_empty() {
        return prior.to_vec();
    }
    let mut next = prior.to_vec();
    next.push(Change {
        after: anchor,
        add: merged.0,
        remove: merged.1,
    });
    next
}

fn load_tools(db: &Db, hashes: &[String], known: &HashMap<String, String>) -> Result<Option<HashMap<String, String>>, anyhow::Error> {
    let mut blobs = known.clone();
    let missing: Vec<String> = hashes
        .iter()
        .filter(|hash| !blobs.contains_key(*hash))
        .cloned()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if !missing.is_empty() {
        blobs.extend(db.load_tool_blobs(&missing)?);
    }
    Ok(missing.iter().all(|hash| blobs.contains_key(hash)).then_some(blobs))
}

fn tool_from_blob(value: &str) -> Option<ToolDef> {
    serde_json::from_str::<ToolDef>(value).ok()
}

/// Apply tool-state tracking to one primary request.
pub fn apply(
    db: &Db,
    session_id: &str,
    model: &str,
    tools: &[ToolDef],
    messages: &[ChatMessage],
    anchors: &Anchors,
) -> Result<Applied, anyhow::Error> {
    let mut current_blobs: HashMap<String, String> = HashMap::new();
    let mut current: Vec<Entry> = Vec::with_capacity(tools.len());
    for tool in tools {
        let (entry, encoded) = canonical_tool(tool)?;
        current_blobs.insert(entry.1.clone(), encoded);
        current.push(entry);
    }

    let reset = |db: &Db| -> Result<Applied, anyhow::Error> {
        let blobs: Vec<(String, String)> = current_blobs.iter().map(|(hash, value)| (hash.clone(), value.clone())).collect();
        db.save_tool_state(
            session_id,
            model,
            anchors.first,
            &baseline_json(&current).to_string(),
            &changes_json(&[]).to_string(),
            &blobs,
        )?;
        Ok(Applied {
            tools: tools.to_vec(),
            messages: messages.to_vec(),
            replayed: false,
        })
    };

    let Some(stored) = load_stored(db, session_id)? else {
        return reset(db);
    };
    let active: Vec<Change> = stored
        .changes
        .iter()
        .filter(|change| change.after <= anchors.last)
        .cloned()
        .collect();
    let has_tail = active.len() < stored.changes.len();
    if stored.model != model || stored.epoch_start != anchors.first {
        if has_tail && anchors.first >= stored.epoch_start {
            return Ok(Applied {
                tools: tools.to_vec(),
                messages: messages.to_vec(),
                replayed: false,
            });
        }
        return reset(db);
    }
    if active.iter().any(|change| !anchors.positions.contains_key(&change.after)) {
        if has_tail {
            return Ok(Applied {
                tools: tools.to_vec(),
                messages: messages.to_vec(),
                replayed: false,
            });
        }
        return reset(db);
    }
    let delta = diff(&fold(&stored.baseline, &active), &current);
    let changed = !delta.0.is_empty() || !delta.1.is_empty();
    let next_changes = if changed {
        append_change(&stored.baseline, &active, anchors.last, &current, delta)
    } else {
        active.clone()
    };
    let mut needed: Vec<String> = stored.baseline.iter().map(|(_, hash)| hash.clone()).collect();
    for change in &next_changes {
        needed.extend(change.add.iter().map(|(_, hash)| hash.clone()));
    }
    let Some(blobs) = load_tools(db, &needed, &current_blobs)? else {
        if has_tail {
            return Ok(Applied {
                tools: tools.to_vec(),
                messages: messages.to_vec(),
                replayed: false,
            });
        }
        return reset(db);
    };
    if changed && !has_tail {
        let mut new_blobs: Vec<(String, String)> = Vec::new();
        if let Some(tail) = next_changes.last().filter(|change| change.after == anchors.last) {
            for (_, hash) in &tail.add {
                if let Some(value) = current_blobs.get(hash) {
                    new_blobs.push((hash.clone(), value.clone()));
                }
            }
        }
        db.save_tool_state(
            session_id,
            model,
            stored.epoch_start,
            &baseline_json(&stored.baseline).to_string(),
            &changes_json(&next_changes).to_string(),
            &new_blobs,
        )?;
    }
    let baseline_tools: Vec<ToolDef> = stored
        .baseline
        .iter()
        .filter_map(|(_, hash)| blobs.get(hash).and_then(|value| tool_from_blob(value)))
        .collect();
    if next_changes.is_empty() {
        return Ok(Applied {
            tools: baseline_tools,
            messages: messages.to_vec(),
            replayed: true,
        });
    }
    let mut markers: HashMap<usize, Vec<ToolChanges>> = HashMap::new();
    for change in &next_changes {
        let Some(&index) = anchors.positions.get(&change.after) else {
            continue;
        };
        let add: Vec<ToolDef> = change
            .add
            .iter()
            .filter_map(|(_, hash)| blobs.get(hash).and_then(|value| tool_from_blob(value)))
            .collect();
        markers.entry(index).or_default().push(ToolChanges {
            add,
            remove: change.remove.clone(),
        });
    }
    let mut out = Vec::with_capacity(messages.len() + markers.len());
    for (index, message) in messages.iter().enumerate() {
        out.push(message.clone());
        if let Some(list) = markers.remove(&index) {
            for changes in list {
                out.push(marker_message(changes.add, changes.remove));
            }
        }
    }
    Ok(Applied {
        tools: baseline_tools,
        messages: out,
        replayed: true,
    })
}

pub fn clear(db: &Db, session_id: &str) {
    if let Err(error) = db.delete_tool_state(session_id) {
        tracing::error!(session = session_id, %error, "failed to clear tool state");
    }
}

pub fn clear_if_model_changed(db: &Db, session_id: &str, model: &str) {
    if let Err(error) = db.clear_tool_state_if_model_changed(session_id, model) {
        tracing::error!(session = session_id, %error, "failed to clear tool state on model change");
    }
}

pub fn rewind(db: &Db, session_id: &str, boundary: i64) {
    let stored = match load_stored(db, session_id) {
        Ok(Some(stored)) => stored,
        Ok(None) => return,
        Err(error) => {
            tracing::error!(session = session_id, %error, "failed to load tool state for rewind");
            return;
        }
    };
    if boundary <= stored.epoch_start {
        clear(db, session_id);
        return;
    }
    let changes: Vec<Change> = stored.changes.into_iter().filter(|change| change.after < boundary).collect();
    if let Err(error) = db.update_tool_state_changes(session_id, &changes_json(&changes).to_string()) {
        tracing::error!(session = session_id, %error, "failed to rewind tool state");
    }
}

pub fn fork(db: &Db, parent_id: &str, session_id: &str, copied_seq: i64) {
    let stored = match load_stored(db, parent_id) {
        Ok(Some(stored)) => stored,
        Ok(None) => return,
        Err(error) => {
            tracing::error!(session = parent_id, %error, "failed to load parent tool state for fork");
            return;
        }
    };
    if copied_seq < stored.epoch_start {
        return;
    }
    if matches!(db.load_tool_state(session_id), Ok(Some(_))) {
        return;
    }
    let changes: Vec<Change> = stored.changes.into_iter().filter(|change| change.after <= copied_seq).collect();
    if let Err(error) = db.save_tool_state(
        session_id,
        &stored.model,
        stored.epoch_start,
        &baseline_json(&stored.baseline).to_string(),
        &changes_json(&changes).to_string(),
        &[],
    ) {
        tracing::error!(session = session_id, %error, "failed to fork tool state");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, description: &str) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: description.into(),
            parameters: json!({"type": "object", "properties": {}}),
            freeform: None,
        }
    }

    fn anchors(first: i64, last: i64, positions: &[(i64, usize)]) -> Anchors {
        Anchors {
            positions: positions.iter().copied().collect(),
            first,
            last,
        }
    }

    fn marker_names(messages: &[ChatMessage]) -> Vec<(Vec<String>, Vec<String>)> {
        messages
            .iter()
            .filter_map(crate::providers::tool_updates::parse_marker)
            .map(|changes| (changes.add.into_iter().map(|tool| tool.name).collect(), changes.remove))
            .collect()
    }

    #[test]
    fn apply_records_markers_and_replays_baseline() {
        let db = Db::in_memory().unwrap();
        let read = tool("read", "read tool");
        let edit = tool("edit", "edit tool");
        let write = tool("write", "write tool");
        let messages = vec![
            ChatMessage::text("system", "sys"),
            ChatMessage::text("user", "One."),
            ChatMessage::text("assistant", "Done."),
            ChatMessage::text("user", "Two."),
        ];
        let positions = anchors(1, 4, &[(1, 1), (2, 2), (4, 3)]);
        let first = apply(&db, "ses_1", "p/m", &[read.clone(), edit.clone()], &messages, &positions).unwrap();
        assert!(!first.replayed);
        assert_eq!(first.tools.len(), 2);

        let injected = apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone(), write.clone()],
            &messages,
            &positions,
        )
        .unwrap();
        assert!(injected.replayed);
        assert_eq!(injected.messages.len(), messages.len() + 1);
        assert_eq!(injected.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["read", "edit"]);
        assert_eq!(marker_names(&injected.messages), vec![(vec!["write".into()], vec![])]);

        // Next request with the current tool list replays the recorded marker.
        let replay = apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone(), write.clone()],
            &messages,
            &positions,
        )
        .unwrap();
        assert!(replay.replayed);
        assert_eq!(marker_names(&replay.messages), vec![(vec!["write".into()], vec![])]);
    }

    #[test]
    fn retries_at_same_anchor_merge_and_drop_noops() {
        let db = Db::in_memory().unwrap();
        let read = tool("read", "read");
        let edit = tool("edit", "edit");
        let write = tool("write", "write");
        let messages = vec![ChatMessage::text("user", "One."), ChatMessage::text("assistant", "Done.")];
        let first = apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone()],
            &messages,
            &anchors(10, 12, &[(10, 0), (12, 1)]),
        )
        .unwrap();
        assert!(!first.replayed);
        let changed = apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone(), write.clone()],
            &messages,
            &anchors(10, 12, &[(10, 0), (12, 1)]),
        )
        .unwrap();
        assert_eq!(marker_names(&changed.messages), vec![(vec!["write".into()], vec![])]);
        let retry = apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone(), write.clone()],
            &messages,
            &anchors(10, 12, &[(10, 0), (12, 1)]),
        )
        .unwrap();
        assert_eq!(marker_names(&retry.messages), vec![(vec!["write".into()], vec![])]);
        let noop = apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone()],
            &messages,
            &anchors(10, 12, &[(10, 0), (12, 1)]),
        )
        .unwrap();
        assert!(marker_names(&noop.messages).is_empty());
        assert_eq!(noop.messages.len(), messages.len());
        let (_, _, _, changes) = db.load_tool_state("ses_1").unwrap().unwrap();
        assert_eq!(changes, "[]");
    }

    #[test]
    fn clear_model_change_rewind_and_fork() {
        let db = Db::in_memory().unwrap();
        let read = tool("read", "read");
        let edit = tool("edit", "edit");
        let write = tool("write", "write");
        let messages = vec![
            ChatMessage::text("user", "One."),
            ChatMessage::text("assistant", "A."),
            ChatMessage::text("user", "Two."),
            ChatMessage::text("assistant", "B."),
        ];
        let positions = anchors(1, 4, &[(1, 0), (2, 1), (3, 2), (4, 3)]);
        apply(&db, "ses_1", "p/m", &[read.clone(), edit.clone()], &messages, &positions).unwrap();
        apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone(), write.clone()],
            &messages,
            &positions,
        )
        .unwrap();
        clear_if_model_changed(&db, "ses_1", "p/m");
        assert!(db.load_tool_state("ses_1").unwrap().is_some());
        fork(&db, "ses_1", "ses_2", 4);
        assert!(db.load_tool_state("ses_2").unwrap().is_some());
        fork(&db, "ses_1", "ses_3", 0);
        assert!(db.load_tool_state("ses_3").unwrap().is_none());
        rewind(&db, "ses_1", 1);
        assert!(db.load_tool_state("ses_1").unwrap().is_none());
        apply(&db, "ses_1", "p/m", &[read.clone(), edit.clone()], &messages, &positions).unwrap();
        apply(
            &db,
            "ses_1",
            "p/m",
            &[read.clone(), edit.clone(), write.clone()],
            &messages,
            &positions,
        )
        .unwrap();
        rewind(&db, "ses_1", 4);
        assert!(db.load_tool_state("ses_1").unwrap().is_some());
        clear_if_model_changed(&db, "ses_1", "p/other");
        assert!(db.load_tool_state("ses_1").unwrap().is_none());
    }
}

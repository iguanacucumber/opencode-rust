use super::*;

/// Upstream `message.test.ts` fixture, in import (durable) order.
/// Timestamps and ids are deliberately non-monotonic vs insertion.
fn fixture_messages() -> Vec<Value> {
    serde_json::json!([
            {"id":"msg_z","type":"user","text":"First request","time":{"created":300}},
            {"id":"msg_assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"First answer"}],"finish":"stop","time":{"created":400,"completed":500}},
            {"id":"msg_b","type":"user","text":"Second request","time":{"created":100}},
            {"id":"msg_synthetic","type":"synthetic","text":"Background completion","time":{"created":200}},
            {"id":"msg_compaction","type":"compaction","status":"completed","reason":"manual","summary":"Conversation summary","time":{"created":700}},
            {"id":"msg_x","type":"user","text":"Third request","time":{"created":600}},
            {"id":"msg_system","type":"system","text":"Updated instructions","time":{"created":800}},
            {"id":"msg_a","type":"user","text":"Fourth request","time":{"created":500}},
            {"id":"msg_idle","type":"idle","outcome":"succeeded","time":{"created":900}}
        ])
        .as_array()
        .unwrap()
        .clone()
}

/// Engine whose session `ses_test` exists only in the DB (as after an
/// import), messages inserted in fixture order.
fn engine_with_fixture() -> Engine {
    let db = Arc::new(Db::in_memory().unwrap());
    db.upsert_session(&serde_json::json!({"id":"ses_test","time":{"created":1,"updated":1}}))
        .unwrap();
    for m in fixture_messages() {
        db.insert_message("ses_test", &m).unwrap();
    }
    Engine::new(
        Arc::new(Registry {
            providers: Vec::new(),
            infos: Vec::new(),
            models: std::sync::RwLock::new(Vec::new()),
        }),
        EventBus::new(),
        db,
        ".".to_string(),
    )
}

fn ids(page: &[Value]) -> Vec<String> {
    page.iter()
        .map(|m| m.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string())
        .collect()
}

/// Stored-message decode failure (`db_messages_with_rowids`) keeps
/// the pre-existing `Value::Null` fallback — now additionally logged
/// via `log_message_decode_failure` — and valid rows / the success
/// path are unaffected.
#[test]
fn corrupt_stored_message_falls_back_to_null() {
    let engine = engine_with_fixture();
    {
        let conn = engine.db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (id, session_id, data_json) VALUES (?1, ?2, ?3)",
            rusqlite::params!["msg_corrupt", "ses_test", "{not json"],
        )
        .unwrap();
    }
    let (page, _, _) = engine.list_messages_page("ses_test", None, 50, None).unwrap();
    assert_eq!(page.iter().filter(|m| m.is_null()).count(), 1);
    let present: Vec<&str> = page.iter().filter_map(|m| m.get("id").and_then(|v| v.as_str())).collect();
    assert_eq!(present.len(), fixture_messages().len());
    assert!(present.contains(&"msg_z"));
}

/// Upstream: omission retains the full transcript in durable sequence
/// reversed (default `desc`); type filter applies before pagination in
/// either direction, with `previous`/`next` round-trips.
#[test]
fn filters_types_before_paginating_in_both_directions() {
    let engine = engine_with_fixture();
    let (all, _, _) = engine.list_messages_page("ses_test", None, 50, None).unwrap();
    let expected: Vec<String> = fixture_messages()
        .iter()
        .rev()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids(&all), expected);

    for (order, expected_ids) in [
        (MessageOrder::Asc, vec!["msg_z", "msg_b", "msg_x", "msg_a"]),
        (MessageOrder::Desc, vec!["msg_a", "msg_x", "msg_b", "msg_z"]),
    ] {
        let (first, _prev, next) = engine
            .list_messages_page_ordered("ses_test", Some("user".to_string()), 2, Some(order), None)
            .unwrap();
        assert_eq!(ids(&first), expected_ids[..2]);
        let next = next.expect("first page must have a next cursor");
        let (second, prev, next) = engine
            .list_messages_page("ses_test", Some("user".to_string()), 2, Some(next))
            .unwrap();
        assert_eq!(ids(&second), expected_ids[2..]);
        let prev = prev.expect("second page must have a previous cursor");
        let (again, _, _) = engine
            .list_messages_page("ses_test", Some("user".to_string()), 2, Some(prev))
            .unwrap();
        assert_eq!(again, first);
        let end = next.expect("second page must have a next cursor");
        let (empty, prev, next) = engine
            .list_messages_page("ses_test", Some("user".to_string()), 2, Some(end))
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!((prev, next), (None, None));
    }
}

#[test]
fn single_type_filters_match_upstream() {
    let engine = engine_with_fixture();
    // DB-only session (memory untouched by the fixture helper).
    assert!(engine.exists("ses_test"));
    assert!(!engine.exists("ses_nope"));
    for (ty, expected) in [
        ("compaction", vec!["msg_compaction"]),
        ("idle", vec!["msg_idle"]),
        ("synthetic", vec!["msg_synthetic"]),
        ("system", vec!["msg_system"]),
        ("shell", Vec::new()),
    ] {
        let (page, _, _) = engine.list_messages_page("ses_test", Some(ty.to_string()), 50, None).unwrap();
        assert_eq!(ids(&page), expected, "type={ty}");
    }
    let messages = fixture_messages();
    let (page, _, _) = engine
        .list_messages_page("ses_test", Some("assistant".to_string()), 1, None)
        .unwrap();
    assert_eq!(page, vec![messages[1].clone()]);
}

#[test]
fn unknown_types_are_rejected() {
    let engine = engine_with_fixture();
    for ty in ["unknown", "tool", "User", ""] {
        let err = engine.list_messages_page("ses_test", Some(ty.to_string()), 50, None).unwrap_err();
        assert_eq!(err, MessageListError::InvalidType(ty.to_string()));
    }
    for ty in VALID_MESSAGE_TYPES {
        assert!(engine.list_messages_page("ses_test", Some(ty.to_string()), 50, None).is_ok());
    }
}

#[test]
fn bad_cursors_and_cursor_plus_order_are_rejected() {
    let engine = engine_with_fixture();
    for cursor in [
        String::new(),
        "!!!not-base64url!!!".to_string(),
        base64url_encode(br#"{"id":"msg_a","order":"sideways","direction":"next"}"#),
        base64url_encode(br#"{"id":"ses_1","order":"asc","direction":"next"}"#),
        base64url_encode(br#"{"id":"msg_a","order":"asc"}"#),
        base64url_encode(b"not json"),
    ] {
        let err = engine.list_messages_page("ses_test", None, 2, Some(cursor.clone())).unwrap_err();
        assert!(matches!(err, MessageListError::InvalidCursor(_)), "cursor={cursor:?} err={err:?}");
    }
    let token = encode_message_cursor("msg_a", MessageOrder::Asc, CursorDirection::Next);
    let err = engine
        .list_messages_page_ordered("ses_test", None, 2, Some(MessageOrder::Asc), Some(token))
        .unwrap_err();
    assert!(matches!(err, MessageListError::InvalidCursor(_)));
    // Unknown anchor id: empty page, no cursors (upstream `[]`).
    let token = encode_message_cursor("msg_nope", MessageOrder::Desc, CursorDirection::Next);
    let (page, prev, next) = engine.list_messages_page("ses_test", None, 2, Some(token)).unwrap();
    assert!(page.is_empty());
    assert_eq!((prev, next), (None, None));
}

#[test]
fn cursor_token_matches_upstream_bytes() {
    // Node: Buffer.from(JSON.stringify({id:"msg_a",order:"asc",direction:"next"})).toString("base64url")
    let token = encode_message_cursor("msg_a", MessageOrder::Asc, CursorDirection::Next);
    assert_eq!(token, "eyJpZCI6Im1zZ19hIiwib3JkZXIiOiJhc2MiLCJkaXJlY3Rpb24iOiJuZXh0In0");
    let decoded = decode_message_cursor(&token).unwrap();
    assert_eq!(decoded.id, "msg_a");
    assert_eq!(decoded.order, MessageOrder::Asc);
    assert_eq!(decoded.direction, CursorDirection::Next);
}

#[test]
fn order_parsing_is_exact() {
    assert_eq!(MessageOrder::from_query("asc"), Ok(MessageOrder::Asc));
    assert_eq!(MessageOrder::from_query("desc"), Ok(MessageOrder::Desc));
    assert_eq!(
        MessageOrder::from_query("ASC"),
        Err(MessageListError::InvalidOrder("ASC".to_string()))
    );
}

/// Upstream locates the cursor anchor in the full sequence (no type
/// condition): a synthetic anchor pages `user` rows on either side.
#[test]
fn cursor_anchor_may_be_filtered_out_by_type() {
    let engine = engine_with_fixture();
    let next = encode_message_cursor("msg_synthetic", MessageOrder::Asc, CursorDirection::Next);
    let (page, _, _) = engine
        .list_messages_page("ses_test", Some("user".to_string()), 2, Some(next))
        .unwrap();
    assert_eq!(ids(&page), vec!["msg_x", "msg_a"]);
    let next = encode_message_cursor("msg_synthetic", MessageOrder::Desc, CursorDirection::Next);
    let (page, _, _) = engine
        .list_messages_page("ses_test", Some("user".to_string()), 2, Some(next))
        .unwrap();
    assert_eq!(ids(&page), vec!["msg_b", "msg_z"]);
}

/// A `previous` cursor at the first row in the requested order yields
/// an empty page with no cursors, in either order.
#[test]
fn previous_cursor_at_boundary_is_empty() {
    let engine = engine_with_fixture();
    for (anchor, order) in [("msg_z", MessageOrder::Asc), ("msg_a", MessageOrder::Desc)] {
        let prev = encode_message_cursor(anchor, order, CursorDirection::Previous);
        let (page, previous, next) = engine
            .list_messages_page("ses_test", Some("user".to_string()), 2, Some(prev))
            .unwrap();
        assert!(page.is_empty(), "anchor={anchor} order={order:?}");
        assert_eq!((previous, next), (None, None));
    }
}

fn engine_at(directory: &str) -> Engine {
    Engine::new(
        Arc::new(Registry {
            providers: Vec::new(),
            infos: Vec::new(),
            models: std::sync::RwLock::new(Vec::new()),
        }),
        EventBus::new(),
        Arc::new(Db::in_memory().unwrap()),
        directory.to_string(),
    )
}

fn move_temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-rust-session-move-{tag}-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn location_of(engine: &Engine, id: &str) -> String {
    engine
        .get(id)
        .and_then(|info| session_location_directory(&info))
        .unwrap_or_default()
}

/// Upstream `FileAccess.resolvePath`: trim, `~`/`~/` expansion,
/// relative join onto the session directory, lexical normalization.
#[test]
fn move_destination_resolution_matches_upstream() {
    let home = "/home/tester";
    assert_eq!(resolve_move_destination("/tmp/base", "~", home), PathBuf::from("/home/tester"));
    assert_eq!(
        resolve_move_destination("/tmp/base", "~/sub/dir", home),
        PathBuf::from("/home/tester/sub/dir")
    );
    assert_eq!(
        resolve_move_destination("/tmp/base", "  rel/dir  ", home),
        PathBuf::from("/tmp/base/rel/dir")
    );
    assert_eq!(
        resolve_move_destination("/tmp/base", "./a/../b", home),
        PathBuf::from("/tmp/base/b")
    );
    assert_eq!(resolve_move_destination("/tmp/base", "/abs/../x", home), PathBuf::from("/x"));
    assert_eq!(resolve_move_destination("/tmp/base", "", home), PathBuf::from("/tmp/base"));
    assert_eq!(
        resolve_move_destination("/tmp/base", "~other", home),
        PathBuf::from("/tmp/base/~other")
    );
}

#[test]
fn move_session_updates_location_and_persists() {
    let root = move_temp_root("persist");
    let source = root.join("source");
    let dest = root.join("dest");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    let source_str = source.display().to_string();
    let dest_str = dest.display().to_string();
    let engine = engine_at(&source_str);
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": source_str})),
            title: Some("Move me".to_string()),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    let moved = engine.move_session(&id, dest_str.clone()).unwrap();
    assert_eq!(
        moved.pointer("/location/directory").and_then(|v| v.as_str()),
        Some(dest_str.as_str())
    );
    assert_eq!(moved["directory"].as_str(), Some(dest_str.as_str()));
    assert_eq!(location_of(&engine, &id), dest_str);
    let persisted = engine.db.get_session(&id).unwrap().unwrap();
    assert_eq!(session_location_directory(&persisted).as_deref(), Some(dest_str.as_str()));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn move_session_rejects_missing_and_file_destinations() {
    let root = move_temp_root("reject");
    let source = root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    let file = root.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let source_str = source.display().to_string();
    let engine = engine_at(&source_str);
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": source_str})),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();

    let missing = root.join("missing").display().to_string();
    let err = engine.move_session(&id, missing.clone()).unwrap_err();
    assert!(matches!(&err, SessionError::DirMissing(abs) if abs == &missing), "err={err:?}");

    let file_str = file.display().to_string();
    let err = engine.move_session(&id, file_str.clone()).unwrap_err();
    assert!(matches!(&err, SessionError::NotDir(abs) if abs == &file_str), "err={err:?}");
    assert_eq!(location_of(&engine, &id), source_str);
    std::fs::remove_dir_all(&root).ok();
}

/// Session existence is checked before the destination (upstream
/// `SessionMove.get` runs before `resolveDestination`).
#[test]
fn move_session_missing_session_wins_over_bad_destination() {
    let root = move_temp_root("order");
    let source = root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    let engine = engine_at(&source.display().to_string());
    let missing_dest = root.join("missing").display().to_string();
    let err = engine.move_session("ses_nope", missing_dest).unwrap_err();
    assert!(matches!(&err, SessionError::NotFound(id) if id == "ses_nope"), "err={err:?}");
    std::fs::remove_dir_all(&root).ok();
}

/// Children in the same location directory move recursively
/// (grandchildren included); a child in another directory stays put.
#[test]
fn move_session_recurses_same_dir_children_only() {
    let root = move_temp_root("recurse");
    let source = root.join("source");
    let dest = root.join("dest");
    let other = root.join("other");
    for dir in [&source, &dest, &other] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let source_str = source.display().to_string();
    let dest_str = dest.display().to_string();
    let other_str = other.display().to_string();
    let engine = engine_at(&source_str);
    let parent = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": source_str})),
            ..Default::default()
        })
        .unwrap();
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let child = engine
        .create_session_with(CreateSessionInput {
            parent_id: Some(parent_id.clone()),
            ..Default::default()
        })
        .unwrap();
    let child_id = child["id"].as_str().unwrap().to_string();
    let grandchild = engine
        .create_session_with(CreateSessionInput {
            parent_id: Some(child_id.clone()),
            ..Default::default()
        })
        .unwrap();
    let grandchild_id = grandchild["id"].as_str().unwrap().to_string();
    let outsider = engine
        .create_session_with(CreateSessionInput {
            parent_id: Some(parent_id.clone()),
            ..Default::default()
        })
        .unwrap();
    let outsider_id = outsider["id"].as_str().unwrap().to_string();
    {
        let mut guard = engine.sessions.lock().unwrap();
        let state = guard.get_mut(&outsider_id).unwrap();
        state.info["location"] = serde_json::json!({"directory": other_str});
        state.info["directory"] = serde_json::json!(other_str);
    }

    engine.move_session(&parent_id, dest_str.clone()).unwrap();
    assert_eq!(location_of(&engine, &parent_id), dest_str);
    assert_eq!(location_of(&engine, &child_id), dest_str);
    assert_eq!(location_of(&engine, &grandchild_id), dest_str);
    assert_eq!(location_of(&engine, &outsider_id), other_str);
    std::fs::remove_dir_all(&root).ok();
}

/// Upstream `session-admit-location.test.ts`: synthetic admission and
/// compaction succeed for a session whose location directory was
/// deleted after creation — neither path boots or resolves the
/// location (no stat of `location.directory`) — while a missing
/// session still fails. The HTTP routes are thin wrappers over
/// these two methods (`add_synthetic` / `compact`).
#[test]
fn synthetic_and_compact_admit_on_deleted_location() {
    let root = move_temp_root("admit-deleted");
    let deleted = root.join("deleted");
    std::fs::create_dir_all(&deleted).unwrap();
    let deleted_str = deleted.display().to_string();
    let engine = engine_at(&deleted_str);
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": deleted_str})),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    std::fs::remove_dir_all(&deleted).unwrap();
    assert!(!deleted.exists());

    let synthetic = engine.add_synthetic(&id, "note on deleted worktree".to_string()).unwrap();
    assert_eq!(synthetic["type"], serde_json::json!("synthetic"));
    assert_eq!(synthetic["sessionID"], serde_json::json!(id));
    assert!(synthetic["id"].as_str().unwrap().starts_with("msg_"));

    let compacted = engine.compact(&id).unwrap();
    assert_eq!(compacted["type"], serde_json::json!("compaction"));
    assert_eq!(compacted["status"], serde_json::json!("completed"));

    let types: Vec<Value> = engine.messages(&id).iter().filter_map(|m| m.get("type").cloned()).collect();
    assert!(types.contains(&serde_json::json!("synthetic")), "types={types:?}");
    assert!(types.contains(&serde_json::json!("compaction")), "types={types:?}");
    for ty in ["synthetic", "compaction"] {
        let (page, _, _) = engine.list_messages_page(&id, Some(ty.to_string()), 50, None).unwrap();
        assert_eq!(page.len(), 1, "type={ty}");
    }

    // `compact` also admits a pending compaction inbox item
    // (upstream payload `{}`, delivery `steer`); a second compact
    // while one is pending does not enqueue a duplicate.
    let inbox = engine.list_inbox(&id);
    assert_eq!(inbox.len(), 1, "inbox={inbox:?}");
    assert_eq!(inbox[0]["type"], serde_json::json!("compaction"));
    assert_eq!(inbox[0]["payload"], serde_json::json!({}));
    assert_eq!(inbox[0]["delivery"], serde_json::json!("steer"));
    engine.compact(&id).unwrap();
    assert_eq!(engine.list_inbox(&id).len(), 1);

    // Admission still requires the session itself to exist.
    assert!(engine.add_synthetic("ses_nope", "x".to_string()).is_err());
    let err = engine.compact("ses_nope").unwrap_err();
    assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
    std::fs::remove_dir_all(&root).ok();
}

/// Same admission for a DB-only session (evicted from memory, as
/// after a restart): `compact` resolves via the DB row and
/// `add_synthetic` reloads via `list_sessions`, neither touching
/// the deleted location directory.
#[test]
fn synthetic_and_compact_admit_db_only_deleted_location() {
    let root = move_temp_root("admit-db-only");
    let deleted = root.join("gone");
    std::fs::create_dir_all(&deleted).unwrap();
    let deleted_str = deleted.display().to_string();
    let engine = engine_at(&deleted_str);
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": deleted_str})),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    engine.sessions.lock().unwrap().remove(&id);
    assert!(engine.get(&id).is_none());
    std::fs::remove_dir_all(&deleted).unwrap();

    // Compact first: resolved purely from the DB row.
    let compacted = engine.compact(&id).unwrap();
    assert_eq!(compacted["type"], serde_json::json!("compaction"));
    // Evict again so synthetic admission takes the DB reload path too.
    engine.sessions.lock().unwrap().remove(&id);
    let synthetic = engine.add_synthetic(&id, "db only note".to_string()).unwrap();
    assert_eq!(synthetic["type"], serde_json::json!("synthetic"));

    let messages = engine.messages(&id);
    assert_eq!(messages.len(), 2);
    assert!(messages.iter().any(|m| m["type"] == serde_json::json!("compaction")));
    assert!(messages.iter().any(|m| m["type"] == serde_json::json!("synthetic")));
    std::fs::remove_dir_all(&root).ok();
}

/// Moving a session (and its same-directory children) drops pending
/// inbox items admitted against the source location; a child in
/// another directory keeps its queue, and a failed move clears
/// nothing. Form/permission stores live in the route layer and are
/// purged by the same code path (`purge_session_interactions`).
#[test]
fn move_session_clears_source_inbox_only_on_success() {
    let root = move_temp_root("clear-inbox");
    let source = root.join("source");
    let dest = root.join("dest");
    let other = root.join("other");
    for dir in [&source, &dest, &other] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let source_str = source.display().to_string();
    let dest_str = dest.display().to_string();
    let other_str = other.display().to_string();
    let engine = engine_at(&source_str);
    let parent = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": source_str})),
            ..Default::default()
        })
        .unwrap();
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let child = engine
        .create_session_with(CreateSessionInput {
            parent_id: Some(parent_id.clone()),
            ..Default::default()
        })
        .unwrap();
    let child_id = child["id"].as_str().unwrap().to_string();
    let outsider = engine
        .create_session_with(CreateSessionInput {
            parent_id: Some(parent_id.clone()),
            ..Default::default()
        })
        .unwrap();
    let outsider_id = outsider["id"].as_str().unwrap().to_string();
    {
        let mut guard = engine.sessions.lock().unwrap();
        let state = guard.get_mut(&outsider_id).unwrap();
        state.info["location"] = serde_json::json!({"directory": other_str});
        state.info["directory"] = serde_json::json!(other_str);
    }

    let outsider_item = engine.enqueue(&outsider_id, "user", serde_json::json!({"text": "stay"}), "queue");
    for kind in ["user", "synthetic", "compaction", "move"] {
        engine.enqueue(&parent_id, kind, serde_json::json!({"text": "pending"}), "queue");
    }
    engine.enqueue(&child_id, "synthetic", serde_json::json!({"text": "child pending"}), "steer");
    assert_eq!(engine.list_inbox(&parent_id).len(), 4);
    assert_eq!(engine.list_inbox(&child_id).len(), 1);

    // Failed move (missing destination): error, queues intact.
    let missing = root.join("missing").display().to_string();
    let err = engine.move_session(&parent_id, missing).unwrap_err();
    assert!(matches!(&err, SessionError::DirMissing(_)), "err={err:?}");
    assert_eq!(engine.list_inbox(&parent_id).len(), 4);
    assert_eq!(location_of(&engine, &parent_id), source_str);

    engine.move_session(&parent_id, dest_str.clone()).unwrap();
    assert!(engine.list_inbox(&parent_id).is_empty());
    assert!(engine.list_inbox(&child_id).is_empty());
    assert_eq!(engine.get_inbox(&outsider_id, &outsider_item.id), Some(outsider_item));
    assert_eq!(location_of(&engine, &parent_id), dest_str);
    assert_eq!(location_of(&engine, &child_id), dest_str);
    assert_eq!(location_of(&engine, &outsider_id), other_str);
    std::fs::remove_dir_all(&root).ok();
}

/// Store a message in both the DB and the in-memory session (which
/// must already exist in memory, e.g. via `create_session`).
fn push_stored(engine: &Engine, id: &str, msg: Value) {
    engine.db.insert_message(id, &msg).unwrap();
    engine.sessions.lock().unwrap().get_mut(id).unwrap().messages.push(msg);
}

fn created_id(engine: &Engine) -> String {
    let info = engine
        .create_session_with(CreateSessionInput {
            title: Some("usage test".to_string()),
            ..Default::default()
        })
        .expect("test session create (no parent, uncapped DB)");
    info["id"].as_str().unwrap().to_string()
}

/// Cap the in-memory DB at its current page count (upstream
/// defect-response leg-1 trick): writes needing growth then fail
/// with `SQLITE_FULL`. Callers use oversized values so the write
/// really needs new overflow pages.
fn cap_db_at_current_size(engine: &Engine) {
    let conn = engine.db.conn.lock().unwrap();
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
    conn.execute_batch(&format!("PRAGMA max_page_count = {pages}")).unwrap();
}

#[test]
fn storage_permanent_error_maps_only_permanent() {
    // Permanent texts (r43 set incl. the r28-2 FULL leg).
    for text in [
        "database or disk is full",
        "attempt to write a readonly database",
        "database disk image is malformed",
        "file is not a database",
        "unable to open database file",
    ] {
        assert!(
            matches!(
                storage_permanent_error(&anyhow::anyhow!("persist session: {text}")),
                Some(SessionError::Storage(_))
            ),
            "{text}"
        );
    }
    // Transient + other texts never propagate from sync sites.
    for text in [
        "database is locked",
        "database table is locked",
        "disk I/O error",
        "session not found",
    ] {
        assert!(storage_permanent_error(&anyhow::anyhow!("{text}")).is_none(), "{text}");
    }
    // Real SQLITE_READONLY (8) via query_only: typed walk, and
    // the mapped HTTP body is the upstream storage message.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t (x TEXT); PRAGMA query_only = ON;").unwrap();
    let err = anyhow::Error::new(conn.execute("INSERT INTO t VALUES ('x')", []).unwrap_err());
    let mapped = storage_permanent_error(&err).unwrap();
    match &mapped {
        SessionError::Storage(m) => {
            assert_eq!(crate::types::db_error_body(m)["message"], "Storage is read-only", "{m}");
        }
        other => panic!("expected Storage, got {other:?}"),
    }
}

/// r43: synchronous create under a *permanent* non-FULL failure
/// (SQLITE_READONLY via `query_only`) propagates `Storage`
/// exactly like the r28-2 FULL leg, leaving no RAM session.
#[test]
fn storage_readonly_create_propagates() {
    let engine = engine_at(".");
    engine.db.conn.lock().unwrap().execute_batch("PRAGMA query_only = ON;").unwrap();
    let err = engine
        .create_session_with(CreateSessionInput {
            title: Some("readonly create".to_string()),
            ..Default::default()
        })
        .unwrap_err();
    match &err {
        SessionError::Storage(m) => {
            assert_eq!(crate::types::db_error_body(m)["message"], "Storage is read-only", "{m}");
        }
        other => panic!("expected Storage, got {other:?}"),
    }
    assert!(engine.list().is_empty());
}

/// r43 pin (r28-2/r33 decision): `record_event` never
/// propagates — under a capped (FULL) DB it returns normally
/// and persists no event row, so callers that already committed
/// their primary write are never 500'd by the auxiliary
/// projection. The failure line is built by
/// `format_record_event_failure` (code/class/message-class,
/// no payload by construction: the formatter never sees `data`).
#[test]
fn record_event_failure_never_propagates() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    cap_db_at_current_size(&engine);
    // Must return normally (no Result to unwrap; a panic or
    // propagation would fail this test) despite the FULL cap.
    // Oversized payload, matching the other r28-2 FULL tests,
    // so the insert genuinely needs new pages and fails.
    engine.record_event(
        &id,
        "session.record_event_pin",
        &serde_json::json!({"secret": format!("hunter2-payload-{}", "x".repeat(200_000))}),
    );
    let conn = engine.db.conn.lock().unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM events WHERE type = 'session.record_event_pin'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "capped insert_event must persist nothing");
    drop(conn);

    // Formatter pin: code/class/message-class present, and the
    // signature itself carries no payload slot to leak.
    let line = format_record_event_failure("session.record_event_pin", &id, Some(13));
    assert!(line.contains("storage_code=Some(13)"), "{line}");
    assert!(line.contains("class=permanent"), "{line}");
    assert!(line.contains("storage_message=Storage is full"), "{line}");
    assert!(line.contains(&id), "{line}");
    assert!(!line.contains("hunter2"), "{line}");
    let transient = format_record_event_failure("session.x", "ses_1", Some(5));
    assert!(transient.contains("class=transient"), "{transient}");
    assert!(
        transient.contains("storage_message=Storage is in use by another process"),
        "{transient}"
    );
    let other = format_record_event_failure("session.x", "ses_1", None);
    assert!(other.contains("class=other"), "{other}");
}

/// r43: the supervised detached-prompt wrapper passes
/// non-panic results through (here: the missing-session error)
/// and always clears `running`; the panic log line carries the
/// session id only. (The panic leg itself needs a panicking
/// provider seam to trigger end-to-end; it is the same
/// `catch_unwind` pattern `main`'s defect middleware pins.)
#[tokio::test]
async fn run_prompt_supervised_passthrough_clears_running() {
    let engine = engine_at(".");
    engine.record_event("ses_missing", "session.x", &serde_json::json!({}));
    let err = engine
        .run_prompt_supervised("ses_missing", "hi".to_string(), Vec::new(), Vec::new())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("session not found"), "{err:#}");
    assert!(!engine.is_running("ses_missing"));
    let line = format_run_prompt_panic_log_line("ses_1");
    assert_eq!(line, "run_prompt panicked session=ses_1");
}

/// Mutex-poison sweep (r33 §1.2): a panic while holding
/// `sessions` must not cascade — `lock_unpoisoned` recovers the
/// guard and engine reads keep working afterwards.
#[test]
fn lock_unpoisoned_recovers_poisoned_sessions_mutex() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = engine.sessions.lock().unwrap();
        panic!("poison the sessions mutex on purpose");
    }));
    assert!(lock_unpoisoned(&engine.sessions).contains_key(&id));
    assert!(engine.get(&id).is_some(), "engine reads survive a poisoned sessions mutex");
}

/// r28-2: synchronous create under SQLITE_FULL propagates
/// `SessionError::Storage` (handler maps it via `db_error_body`
/// to the 500 `UnknownError`/"Storage is full" shape) and leaves
/// no session in RAM or DB.
#[test]
fn storage_full_create_propagates() {
    let engine = engine_at(".");
    cap_db_at_current_size(&engine);
    let err = engine
        .create_session_with(CreateSessionInput {
            title: Some("x".repeat(200_000)),
            ..Default::default()
        })
        .unwrap_err();
    match &err {
        SessionError::Storage(m) => {
            assert!(m.contains("database or disk is full"), "{m}");
            let body = crate::types::db_error_body(m);
            assert_eq!(body["_tag"], "UnknownError");
            assert_eq!(body["message"], "Storage is full");
            let r = body["ref"].as_str().unwrap();
            assert_eq!(r.len(), 12, "{r}");
            assert!(
                r.starts_with("err_") && r[4..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "{r}"
            );
        }
        other => panic!("expected Storage, got {other:?}"),
    }
    assert!(engine.list().is_empty());
}

/// r28-2: synchronous patch under SQLITE_FULL propagates
/// `Storage` (previously collapsed to `NotFound`/404 via
/// `update_info`'s error mapping).
#[test]
fn storage_full_patch_propagates_not_notfound() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    cap_db_at_current_size(&engine);
    let err = engine
        .patch_session(&id, &serde_json::json!({"metadata": {"blob": "x".repeat(200_000)}}))
        .unwrap_err();
    assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
}

/// r28-2: checked prompt enqueue under SQLITE_FULL propagates
/// and queues nothing (the HTTP prompt handler turns this into
/// the leg-1 500).
#[test]
fn storage_full_enqueue_checked_propagates() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    cap_db_at_current_size(&engine);
    let err = engine
        .enqueue_with_id_checked(&id, "msg_full", "user", serde_json::json!({"text": "x".repeat(200_000)}), "steer")
        .unwrap_err();
    assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
    assert!(engine.list_inbox(&id).is_empty());
}

/// r28-2: async `push_message` under SQLITE_FULL keeps the
/// message in RAM but annotates its `error` with the storage
/// failure; the checked form propagates and keeps nothing. A
/// pre-existing provider `error` is not overwritten.
#[test]
fn storage_full_push_message_annotates_async_copy() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    cap_db_at_current_size(&engine);
    let big = "x".repeat(200_000);
    let checked_msg = serde_json::json!({"id": "msg_checked", "sessionID": id, "role": "assistant", "type": "assistant", "content": [{"type": "text", "text": big}]});
    let err = engine.push_message_checked(&id, checked_msg).unwrap_err();
    assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
    assert!(engine.messages(&id).is_empty());

    engine.push_message(
        &id,
        serde_json::json!({"id": "msg_async", "sessionID": id, "role": "user", "type": "user", "content": [{"type": "text", "text": big}]}),
    );
    let msgs = engine.messages(&id);
    let stored = msgs
        .iter()
        .find(|m| m.get("id").and_then(|v| v.as_str()) == Some("msg_async"))
        .expect("async copy kept");
    assert_eq!(
        stored.pointer("/error/message").and_then(|v| v.as_str()),
        Some("Storage is full"),
        "{stored}"
    );

    engine.push_message(
            &id,
            serde_json::json!({"id": "msg_provider", "sessionID": id, "role": "assistant", "type": "assistant", "error": {"type": "error", "message": "provider boom"}, "content": [{"type": "text", "text": big}]}),
        );
    let msgs = engine.messages(&id);
    let stored = msgs
        .iter()
        .find(|m| m.get("id").and_then(|v| v.as_str()) == Some("msg_provider"))
        .expect("provider copy kept");
    assert_eq!(
        stored.pointer("/error/message").and_then(|v| v.as_str()),
        Some("provider boom"),
        "{stored}"
    );
}

/// r28-2: staging a revert whose boundary needs new pages under
/// SQLITE_FULL propagates `Storage` through `set_revert_state`.
#[test]
fn storage_full_stage_revert_propagates() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    let huge_id = format!("msg_{}", "y".repeat(100_000));
    engine
        .db
        .insert_message(
            &id,
            &serde_json::json!({"id": huge_id, "sessionID": id, "role": "user", "type": "user", "content": []}),
        )
        .unwrap();
    engine.ensure_loaded(&id, &engine.get(&id).unwrap());
    cap_db_at_current_size(&engine);
    let err = engine.stage_revert(&id, &huge_id).unwrap_err();
    assert!(matches!(err, SessionError::Storage(_)), "{err:?}");
}

/// `context_usage` returns exactly the required
/// `SessionContextUsage.Info` fields, estimates tokens at
/// chars/4 over the active epoch, and takes step/cache counts
/// from the stored provider tokens.
#[test]
fn context_usage_estimates_active_epoch_and_matches_spec_shape() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"12345678","content":[{"type":"text","text":"12345678"}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"abcd"}],"tokens":{"input":100,"output":5,"reasoning":2,"cache":{"read":3,"write":4}}}),
    );

    let usage = engine.context_usage(&id);
    // Exact SessionContextUsage.Info required field set, no extras.
    let mut keys: Vec<&str> = usage.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "buckets",
            "cache",
            "compacted",
            "compactionCount",
            "estimatedTotal",
            "media",
            "prompt",
            "sessionID",
            "steps",
            "throughSeq",
            "window"
        ]
    );
    assert_eq!(usage["sessionID"], serde_json::json!(id));
    assert_eq!(usage["throughSeq"], serde_json::json!(2));
    assert_eq!(usage["compacted"], serde_json::json!(false));
    assert_eq!(usage["compactionCount"], serde_json::json!(0));
    assert_eq!(usage["prompt"]["source"], serde_json::json!("estimated"));
    assert_eq!(usage["prompt"]["tools"].as_array().unwrap().len(), tools::tool_defs().len());

    // 8 chars -> 2 tokens, 4 chars -> 1 token (ceil(chars/4)).
    let buckets = usage["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0]["id"], serde_json::json!("chat"));
    assert_eq!(buckets[0]["tokens"], serde_json::json!(3));
    assert_eq!(buckets[0]["count"], serde_json::json!(2));
    let items = buckets[0]["items"].as_array().unwrap();
    assert_eq!(items[0]["tokens"], serde_json::json!(2));
    assert_eq!(items[0]["chars"], serde_json::json!(8));
    assert_eq!(items[0]["ref"]["messageID"], serde_json::json!("msg_u1"));
    assert_eq!(items[1]["tokens"], serde_json::json!(1));

    // One assistant step, provider counts taken verbatim, prompt =
    // cumulative epoch estimate up to and including that message.
    let steps = usage["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["seq"], serde_json::json!(1));
    assert_eq!(steps[0]["messageID"], serde_json::json!("msg_a1"));
    assert_eq!(steps[0]["prompt"], serde_json::json!(3));
    assert_eq!(steps[0]["delta"], serde_json::json!(3));
    assert_eq!(steps[0]["input"], serde_json::json!(100));
    assert_eq!(steps[0]["output"], serde_json::json!(5));
    assert_eq!(steps[0]["reasoning"], serde_json::json!(2));
    assert_eq!(steps[0]["cacheRead"], serde_json::json!(3));
    assert_eq!(steps[0]["cacheWrite"], serde_json::json!(4));

    assert_eq!(usage["cache"]["session"]["input"], serde_json::json!(100));
    assert_eq!(usage["cache"]["last"]["cacheWrite"], serde_json::json!(4));
    assert_eq!(usage["cache"]["misses"], serde_json::json!(0));
    assert_eq!(usage["media"], serde_json::json!({"count": 0, "bytes": 0}));
    // measured == estimatedTotal == prompt estimate + epoch (3).
    assert_eq!(usage["window"]["measured"], usage["estimatedTotal"]);
    assert!(usage["estimatedTotal"].as_u64().unwrap() >= 3);
    assert_eq!(usage["window"]["lastOutput"], serde_json::json!(5));
    assert_eq!(usage["window"]["lastReasoning"], serde_json::json!(2));
    // No registered model in this fixture: limit stays honestly 0.
    assert_eq!(usage["window"]["limit"], serde_json::json!(0));
}

/// After a completed compaction, usage and context cover only the
/// active epoch starting at the compaction message; a pre-compaction
/// assistant step disappears, `compacted`/`compactionCount` report it.
#[test]
fn context_usage_starts_new_epoch_at_compaction() {
    let engine = engine_with_fixture();
    let usage = engine.context_usage("ses_test");
    assert_eq!(usage["throughSeq"], serde_json::json!(9));
    assert_eq!(usage["compacted"], serde_json::json!(true));
    assert_eq!(usage["compactionCount"], serde_json::json!(1));
    // Epoch: compaction summary (20 chars -> 5), system text (20 -> 5),
    // "Third request" (13 -> 4), "Fourth request" (14 -> 4), idle (0).
    assert_eq!(usage["steps"].as_array().unwrap().len(), 0);
    let by_id: std::collections::HashMap<&str, &Value> = usage["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["id"].as_str().unwrap(), b))
        .collect();
    assert_eq!(by_id["compaction"]["tokens"], serde_json::json!(5));
    assert_eq!(by_id["baseline"]["tokens"], serde_json::json!(5));
    assert_eq!(by_id["chat"]["tokens"], serde_json::json!(8));
    assert_eq!(by_id["chat"]["count"], serde_json::json!(3));

    let context = engine.context_messages("ses_test");
    assert_eq!(context.len(), 5);
    assert_eq!(context[0]["id"], serde_json::json!("msg_compaction"));

    // Unknown session: same shape, zeroed message-derived fields.
    let unknown = engine.context_usage("ses_nope");
    assert_eq!(unknown["sessionID"], serde_json::json!("ses_nope"));
    assert_eq!(unknown["throughSeq"], serde_json::json!(0));
    assert_eq!(unknown["buckets"].as_array().unwrap().len(), 0);
    assert_eq!(unknown["steps"].as_array().unwrap().len(), 0);
}

/// `compact` stores a completed manual compaction message whose
/// summary is the first user text truncated to 500 chars, becomes
/// the active-context boundary, and 404s (NotFound) when missing.
#[test]
fn compact_stores_truncated_first_user_text() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    // An assistant message first: the summary must come from the
    // first *user* message, not the first message overall.
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_pre","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"text","text":"early answer"}]}),
    );
    let long = "a".repeat(600);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_long","sessionID":id,"role":"user","type":"user","text":long,"content":[{"type":"text","text":long}]}),
    );

    let msg = engine.compact(&id).unwrap();
    assert_eq!(msg["type"], serde_json::json!("compaction"));
    assert_eq!(msg["status"], serde_json::json!("completed"));
    assert_eq!(msg["reason"], serde_json::json!("manual"));
    assert_eq!(msg["sessionID"], serde_json::json!(id));
    assert!(msg["id"].as_str().unwrap().starts_with("msg_"));
    let summary = msg["summary"].as_str().unwrap();
    assert_eq!(summary.chars().count(), 500);
    assert!(summary.chars().all(|c| c == 'a'));
    assert_eq!(msg["tokens"]["cache"], serde_json::json!({"read": 0, "write": 0}));

    // Stored: visible in memory, in the DB, and via the type filter.
    let stored = engine.messages(&id);
    assert_eq!(stored.last().unwrap(), &msg);
    let persisted = engine.db.list_messages(&id).unwrap();
    assert!(persisted.iter().any(|m| m == &msg));
    let (page, _, _) = engine.list_messages_page(&id, Some("compaction".to_string()), 50, None).unwrap();
    assert_eq!(page, vec![msg.clone()]);

    // The compaction message starts the new active context.
    let context = engine.context_messages(&id);
    assert_eq!(context, vec![msg]);

    let err = engine.compact("ses_nope").unwrap_err();
    assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
}

/// `diff_turns` reconstructs per-file entries from recorded
/// write/edit tool inputs only, and is honestly empty otherwise.
#[test]
fn diff_turns_reconstructs_from_recorded_tool_inputs() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    assert_eq!(engine.diff_turns(&id), Vec::<Value>::new());
    assert_eq!(engine.diff_turns("ses_nope"), Vec::<Value>::new());

    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_w","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"l1\nl2"}}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_e","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"a.txt","oldString":"l1","newString":"x\ny"}},{"type":"tool","id":"call_3","name":"read","input":{"filePath":"a.txt"}}]}),
    );
    let diffs = engine.diff_turns(&id);
    assert_eq!(diffs.len(), 1);
    // Exact FileDiff.Info field set.
    let mut keys: Vec<&str> = diffs[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["additions", "deletions", "file", "patch", "status"]);
    assert_eq!(diffs[0]["file"], serde_json::json!("a.txt"));
    assert_eq!(diffs[0]["additions"], serde_json::json!(4));
    assert_eq!(diffs[0]["deletions"], serde_json::json!(1));
    assert_eq!(diffs[0]["status"], serde_json::json!("modified"));
    let patch = diffs[0]["patch"].as_str().unwrap();
    assert!(patch.starts_with("--- a.txt\n+++ a.txt\n"));
    assert!(patch.contains("+l1\n+l2\n-l1\n+x\n+y\n"), "patch={patch:?}");
}

/// Two turns touching the same file `a.txt` (turn 2 also writes
/// `b.txt`), stored in durable order for the diff tests below.
fn engine_with_two_turn_file_edits() -> (Engine, String) {
    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"first"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_aw","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"one\ntwo\n"}}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_ae1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"a.txt","oldString":"two","newString":"2"}}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"second"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_ae2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_3","name":"edit","input":{"filePath":"a.txt","oldString":"one","newString":"uno"}},{"type":"tool","id":"call_4","name":"write","input":{"filePath":"b.txt","content":"new\n"}}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_ae3","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_5","name":"edit","input":{"filePath":"a.txt","oldString":"2","newString":"2\nthree"}}]}),
    );
    (engine, id)
}

/// `diff_for_turn` groups only the turn's own write/edit calls:
/// two turns editing the same file yield isolated per-turn
/// entries (stats and patch), with `before` seeded from the
/// content reconstructed at the turn boundary.
#[test]
fn diff_for_turn_isolates_consecutive_turns_editing_same_file() {
    let (engine, id) = engine_with_two_turn_file_edits();

    let first = engine.diff_for_turn(&id, "msg_u1");
    assert_eq!(first.len(), 1, "first={first:?}");
    // Exact {file, before, after, patch, additions, deletions} set.
    let mut keys: Vec<&str> = first[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["additions", "after", "before", "deletions", "file", "patch"]);
    assert_eq!(first[0]["file"], serde_json::json!("a.txt"));
    assert_eq!(first[0]["before"], serde_json::json!(""));
    assert_eq!(first[0]["after"], serde_json::json!("one\n2\n"));
    assert_eq!(first[0]["additions"], serde_json::json!(3));
    assert_eq!(first[0]["deletions"], serde_json::json!(1));
    assert_eq!(first[0]["patch"], serde_json::json!("--- a.txt\n+++ a.txt\n+one\n+two\n-two\n+2\n"));

    let second = engine.diff_for_turn(&id, "msg_u2");
    assert_eq!(second.len(), 2, "second={second:?}");
    assert_eq!(second[0]["file"], serde_json::json!("a.txt"));
    assert_eq!(second[0]["before"], serde_json::json!("one\n2\n"));
    assert_eq!(second[0]["after"], serde_json::json!("uno\n2\nthree\n"));
    assert_eq!(second[0]["additions"], serde_json::json!(3));
    assert_eq!(second[0]["deletions"], serde_json::json!(2));
    assert_eq!(
        second[0]["patch"],
        serde_json::json!("--- a.txt\n+++ a.txt\n-one\n+uno\n-2\n+2\n+three\n")
    );
    assert_eq!(second[1]["file"], serde_json::json!("b.txt"));
    assert_eq!(second[1]["before"], serde_json::json!(""));
    assert_eq!(second[1]["after"], serde_json::json!("new\n"));
    assert_eq!(second[1]["additions"], serde_json::json!(1));
    assert_eq!(second[1]["deletions"], serde_json::json!(0));

    // Isolation is per-turn only: the whole-session aggregation
    // still sums both turns.
    let whole = engine.diff_turns(&id);
    assert_eq!(whole.len(), 2);
    assert_eq!(whole[0]["additions"], serde_json::json!(6));
    assert_eq!(whole[0]["deletions"], serde_json::json!(3));
    assert_eq!(whole[0]["status"], serde_json::json!("modified"));

    // Unknown ids, non-user anchors and unknown sessions are empty.
    assert_eq!(engine.diff_for_turn(&id, "msg_nope"), Vec::<Value>::new());
    assert_eq!(engine.diff_for_turn(&id, "msg_aw"), Vec::<Value>::new());
    assert_eq!(engine.diff_for_turn("ses_nope", "msg_u1"), Vec::<Value>::new());
}

/// `diff_since` cuts on the durable rowid (exclusive): seeding
/// replays the rows at or before the cut, the window runs to
/// the end of the session.
#[test]
fn diff_since_cuts_on_durable_rowid() {
    let (engine, id) = engine_with_two_turn_file_edits();
    let rowid = |mid: &str| engine.db.message_rowid_by_id(&id, mid).unwrap().unwrap();

    // From the first user message: every recorded call, as in
    // `diff_turns` but in the {before, after} entry shape.
    let since_first = engine.diff_since(&id, rowid("msg_u1"));
    assert_eq!(since_first.len(), 2, "since_first={since_first:?}");
    assert_eq!(since_first[0]["before"], serde_json::json!(""));
    assert_eq!(since_first[0]["after"], serde_json::json!("uno\n2\nthree\n"));
    assert_eq!(since_first[0]["additions"], serde_json::json!(6));
    assert_eq!(since_first[0]["deletions"], serde_json::json!(3));
    assert_eq!(engine.diff_since(&id, 0), since_first);

    // From the queued write onward: `before` is seeded by it.
    let since_write = engine.diff_since(&id, rowid("msg_aw"));
    assert_eq!(since_write[0]["before"], serde_json::json!("one\ntwo\n"));
    assert_eq!(since_write[0]["after"], serde_json::json!("uno\n2\nthree\n"));
    assert_eq!(since_write[0]["additions"], serde_json::json!(4));
    assert_eq!(since_write[0]["deletions"], serde_json::json!(3));

    // From the second user message the rowid window is exactly
    // the second turn.
    assert_eq!(engine.diff_since(&id, rowid("msg_u2")), engine.diff_for_turn(&id, "msg_u2"));

    assert_eq!(engine.diff_since(&id, i64::MAX), Vec::<Value>::new());
    assert_eq!(engine.diff_since("ses_nope", 0), Vec::<Value>::new());
}

/// With no prior recorded write, an edit's fragments are the
/// reconstructed before/after; a `replaceAll` edit against a
/// known write replaces every occurrence.
#[test]
fn diff_for_turn_edit_fragments_and_replace_all() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"edit only"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"edit","input":{"filePath":"c.txt","oldString":"alpha","newString":"beta\ngamma"}}]}),
    );
    let diffs = engine.diff_for_turn(&id, "msg_u1");
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0]["before"], serde_json::json!("alpha"));
    assert_eq!(diffs[0]["after"], serde_json::json!("beta\ngamma"));
    assert_eq!(diffs[0]["additions"], serde_json::json!(2));
    assert_eq!(diffs[0]["deletions"], serde_json::json!(1));
    assert_eq!(
        diffs[0]["patch"],
        serde_json::json!("--- c.txt\n+++ c.txt\n-alpha\n+beta\n+gamma\n")
    );

    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"replace all"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_aw","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"d.txt","content":"x x\n"}}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_ae","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"d.txt","oldString":"x","newString":"y","replaceAll":true}}]}),
    );
    let diffs = engine.diff_for_turn(&id, "msg_u1");
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0]["before"], serde_json::json!(""));
    assert_eq!(diffs[0]["after"], serde_json::json!("y y\n"));
    assert_eq!(diffs[0]["additions"], serde_json::json!(2));
    assert_eq!(diffs[0]["deletions"], serde_json::json!(1));
}

/// `session_turn_diff` validation mirrors upstream
/// `SessionDiff.turn` + the `session.diff` handler mapping:
/// session checked first (404 `SessionNotFoundError`), unknown
/// `from`/`to` 404 `MessageNotFoundError`, non-user `from`/`to`
/// 400 `InvalidRequestError{field}` (the server test asserts
/// `{_tag: "InvalidRequestError", field: "from"}` for an
/// assistant `from`), and a backward `to` 400 with `field:
/// "to"`.
#[test]
fn session_turn_diff_validation_and_error_wire_shapes() {
    let (engine, id) = engine_with_two_turn_file_edits();

    // Unknown session wins over message resolution.
    let err = engine.session_turn_diff("ses_nope", Some("msg_nope"), None, None).unwrap_err();
    assert_eq!(err, SessionDiffError::SessionNotFound("ses_nope".to_string()));
    assert_eq!(err.http_status(), 404);
    assert_eq!(
        err.to_wire(),
        serde_json::json!({"_tag": "SessionNotFoundError", "sessionID": "ses_nope", "message": "Session not found: ses_nope"})
    );

    // Unknown `from` (and `to`): 404 MessageNotFoundError.
    let err = engine.session_turn_diff(&id, Some("msg_nope"), None, None).unwrap_err();
    assert_eq!(
        err,
        SessionDiffError::MessageNotFound {
            session_id: id.clone(),
            message_id: "msg_nope".to_string(),
        }
    );
    assert_eq!(err.http_status(), 404);
    assert_eq!(
        err.to_wire(),
        serde_json::json!({"_tag": "MessageNotFoundError", "sessionID": id.clone(), "messageID": "msg_nope", "message": "Message not found: msg_nope"})
    );
    let err = engine.session_turn_diff(&id, Some("msg_u1"), Some("msg_nope"), None).unwrap_err();
    assert!(
        matches!(&err, SessionDiffError::MessageNotFound { message_id, .. } if message_id == "msg_nope"),
        "err={err:?}"
    );

    // Assistant (non-user) `from`/`to`: 400 InvalidRequestError with `field`.
    let err = engine.session_turn_diff(&id, Some("msg_aw"), None, None).unwrap_err();
    assert_eq!(
        err,
        SessionDiffError::TurnRange {
            field: "from",
            message: "Message msg_aw is not a user message".to_string(),
        }
    );
    assert_eq!(err.http_status(), 400);
    assert_eq!(
        err.to_wire(),
        serde_json::json!({"_tag": "InvalidRequestError", "message": "Message msg_aw is not a user message", "field": "from"})
    );
    let err = engine.session_turn_diff(&id, Some("msg_u1"), Some("msg_aw"), None).unwrap_err();
    assert!(matches!(&err, SessionDiffError::TurnRange { field: "to", .. }), "err={err:?}");
    assert_eq!(err.to_wire()["field"], serde_json::json!("to"));

    // Backward range (`to` precedes the `from` anchor): 400, field "to".
    let err = engine.session_turn_diff(&id, Some("msg_u2"), Some("msg_u1"), None).unwrap_err();
    assert_eq!(
        err,
        SessionDiffError::TurnRange {
            field: "to",
            message: "Message msg_u1 precedes msg_u2".to_string(),
        }
    );
    assert_eq!(err.http_status(), 400);
}

/// `session_turn_diff` ranges tool edits by turn (legacy
/// next-user slicing when no `idle` markers exist, busy-period
/// slicing when they do), defaults to the newest user turn,
/// extends through `to`, and screens spec `FileDiff.Info` keys.
#[test]
fn session_turn_diff_ranges_tool_edits() {
    let (engine, id) = engine_with_two_turn_file_edits();
    let files = |diffs: &[Value]| {
        diffs
            .iter()
            .map(|d| {
                (
                    d["file"].as_str().unwrap().to_string(),
                    d["additions"].as_u64().unwrap(),
                    d["deletions"].as_u64().unwrap(),
                    d["status"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>()
    };

    // No `from`: newest user's turn only, exact FileDiff.Info keys.
    let latest = engine.session_turn_diff(&id, None, None, None).unwrap();
    assert_eq!(
        files(&latest),
        vec![
            ("a.txt".to_string(), 3, 2, "modified".to_string()),
            ("b.txt".to_string(), 1, 0, "added".to_string()),
        ]
    );
    let mut keys: Vec<&str> = latest[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["additions", "deletions", "file", "patch", "status"]);

    // `context` does not change the reconstructed changed-line patch.
    assert_eq!(engine.session_turn_diff(&id, None, None, Some(3)).unwrap(), latest);

    // First turn alone; its write creates `a.txt` (write+edit => modified).
    let first = engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap();
    assert_eq!(files(&first), vec![("a.txt".to_string(), 3, 1, "modified".to_string())]);

    // `to` extends through the later turn: both turns' edits summed.
    let ranged = engine.session_turn_diff(&id, Some("msg_u1"), Some("msg_u2"), None).unwrap();
    assert_eq!(
        files(&ranged),
        vec![
            ("a.txt".to_string(), 6, 3, "modified".to_string()),
            ("b.txt".to_string(), 1, 0, "added".to_string()),
        ]
    );
    assert!(
        ranged[0]["patch"].as_str().unwrap().contains("-one\n+uno\n"),
        "patch={}",
        ranged[0]["patch"]
    );
}

/// A first-touch `write` overwriting a file known from before
/// the range is `modified`, not `added`; a turn with no
/// recorded file-changing call (prompt + text step, as in the
/// server test's non-git session) diffs to `[]`.
#[test]
fn session_turn_diff_write_status_and_empty() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"create"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"one\n"}}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"overwrite"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"write","input":{"filePath":"a.txt","content":"two\n"}}]}),
    );
    let first = engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap();
    assert_eq!(first[0]["status"], serde_json::json!("added"));
    let second = engine.session_turn_diff(&id, Some("msg_u2"), None, None).unwrap();
    assert_eq!(second[0]["status"], serde_json::json!("modified"));

    let engine = engine_at(".");
    let id = created_id(&engine);
    assert_eq!(engine.session_turn_diff(&id, None, None, None), Ok(Vec::<Value>::new()));
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"prompt"}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"text","text":"answer"}]}),
    );
    assert_eq!(
        engine.session_turn_diff(&id, Some("msg_u1"), None, Some(3)),
        Ok(Vec::<Value>::new())
    );
    assert_eq!(engine.session_turn_diff(&id, None, None, None), Ok(Vec::<Value>::new()));
}

/// With `idle` markers a turn is the whole busy period (steered
/// prompts included); an earlier marker bounds a `from` range
/// to its own period, and a `location-switched` message
/// between the range's assistant steps is rejected.
#[test]
fn session_turn_diff_idle_busy_periods_and_location_span() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    for msg in [
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"a"}),
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"a.txt","content":"1\n"}}]}),
        serde_json::json!({"id":"msg_idle1","type":"idle","outcome":"succeeded","time":{"created":10}}),
        serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"b"}),
        serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"write","input":{"filePath":"b.txt","content":"2\n"}}]}),
        serde_json::json!({"id":"msg_u3","sessionID":id,"role":"user","type":"user","text":"steer"}),
        serde_json::json!({"id":"msg_a3","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_3","name":"edit","input":{"filePath":"b.txt","oldString":"2","newString":"two"}}]}),
        serde_json::json!({"id":"msg_idle2","type":"idle","outcome":"failed","time":{"created":20}}),
        serde_json::json!({"id":"msg_u4","sessionID":id,"role":"user","type":"user","text":"c"}),
        serde_json::json!({"id":"msg_a4","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_4","name":"write","input":{"filePath":"c.txt","content":"3\n"}}]}),
    ] {
        push_stored(&engine, &id, msg);
    }
    let names = |diffs: &[Value]| diffs.iter().map(|d| d["file"].as_str().unwrap().to_string()).collect::<Vec<_>>();

    // Steered `msg_u3` belongs to the busy period opened by `msg_u2`.
    let busy = engine.session_turn_diff(&id, Some("msg_u3"), None, None).unwrap();
    assert_eq!(names(&busy), vec!["b.txt".to_string()]);
    assert_eq!(
        (busy[0]["additions"].as_u64().unwrap(), busy[0]["deletions"].as_u64().unwrap()),
        (2, 1)
    );
    // Default anchor is the newest user message (`msg_u4`).
    assert_eq!(
        names(&engine.session_turn_diff(&id, None, None, None).unwrap()),
        vec!["c.txt".to_string()]
    );
    // First busy period stops at its idle marker.
    assert_eq!(
        names(&engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap()),
        vec!["a.txt".to_string()]
    );
    // `to` extends from the `msg_u2` period through `msg_u4`'s turn.
    assert_eq!(
        names(&engine.session_turn_diff(&id, Some("msg_u2"), Some("msg_u4"), None).unwrap()),
        vec!["b.txt".to_string(), "c.txt".to_string()]
    );

    let engine = engine_at(".");
    let id = created_id(&engine);
    for msg in [
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"x"}),
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_1","name":"write","input":{"filePath":"x.txt","content":"1\n"}}]}),
        serde_json::json!({"id":"msg_loc","type":"location-switched","location":{"directory":"/elsewhere"},"time":{"created":10}}),
        serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"tool","id":"call_2","name":"edit","input":{"filePath":"x.txt","oldString":"1","newString":"2"}}]}),
    ] {
        push_stored(&engine, &id, msg);
    }
    let err = engine.session_turn_diff(&id, Some("msg_u1"), None, None).unwrap_err();
    assert_eq!(
        err,
        SessionDiffError::TurnRange {
            field: "to",
            message: "Turn range spans a location change".to_string(),
        }
    );
}

/// Inbox enqueue/list/get/patch/cancel: wire shape is exactly
/// `Session.Inbox.Item`, ordering is oldest-first, unknown
/// kind/delivery normalize to `user`/`steer`, and cancel/patch
/// only succeed on still-pending items.
#[test]
fn inbox_enqueue_list_get_patch_cancel() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    assert!(engine.list_inbox(&id).is_empty());
    assert!(engine.list_inbox("ses_nope").is_empty());
    assert_eq!(engine.get_inbox(&id, "msg_nope"), None);

    let first = engine.enqueue(&id, "user", serde_json::json!({"text": "queued hi"}), "queue");
    assert!(first.id.starts_with("msg_"), "id={}", first.id);
    assert_eq!(first.session_id, id);
    assert_eq!(first.kind, "user");
    assert_eq!(first.delivery, "queue");
    assert_eq!(first.payload, serde_json::json!({"text": "queued hi"}));
    assert!(first.time_created > 0);

    // Empty delivery defaults to steer (spec default).
    let second = engine.enqueue(&id, "synthetic", serde_json::json!({"text": "note"}), "");
    assert_eq!(second.delivery, "steer");
    // Unknown kind/delivery normalize instead of being stored verbatim.
    let third = engine.enqueue(&id, "bogus", serde_json::json!({"text": "x"}), "bogus");
    assert_eq!(third.kind, "user");
    assert_eq!(third.delivery, "steer");

    // Wire list: oldest first, exact Session.Inbox.Item field set.
    let wire = engine.list_inbox(&id);
    assert_eq!(wire.len(), 3);
    assert_eq!(
        wire.iter().map(|w| w["id"].as_str().unwrap().to_string()).collect::<Vec<_>>(),
        vec![first.id.clone(), second.id.clone(), third.id.clone()]
    );
    let mut keys: Vec<&str> = wire[0].as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["delivery", "id", "payload", "sessionID", "time", "type"]);
    assert_eq!(wire[0]["sessionID"], serde_json::json!(id));
    assert_eq!(wire[0]["type"], serde_json::json!("user"));
    assert_eq!(wire[0]["delivery"], serde_json::json!("queue"));
    assert_eq!(wire[0]["payload"], serde_json::json!({"text": "queued hi"}));
    assert_eq!(wire[0]["time"], serde_json::json!({"created": first.time_created}));
    assert_eq!(wire[0], first.to_wire());

    assert_eq!(engine.get_inbox(&id, &second.id), Some(second.clone()));
    assert_eq!(engine.get_inbox(&id, "msg_nope"), None);
    assert_eq!(engine.get_inbox("ses_nope", &second.id), None);

    // Patch updates delivery on a pending item only.
    assert!(engine.patch_inbox(&id, &first.id, "steer"));
    assert_eq!(engine.get_inbox(&id, &first.id).unwrap().delivery, "steer");
    assert!(!engine.patch_inbox(&id, "msg_nope", "queue"));
    assert!(!engine.patch_inbox("ses_nope", &first.id, "queue"));

    // Cancel removes a pending item exactly once.
    assert!(engine.cancel_inbox(&id, &second.id));
    assert_eq!(engine.get_inbox(&id, &second.id), None);
    assert!(!engine.cancel_inbox(&id, &second.id));
    assert!(!engine.cancel_inbox("ses_nope", &first.id));
    let remaining = engine.list_inbox(&id);
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0]["id"], serde_json::json!(first.id));
    assert_eq!(remaining[1]["id"], serde_json::json!(third.id));

    // Deleting the session drops its pending inbox items.
    assert!(engine.delete(&id).unwrap());
    assert!(engine.list_inbox(&id).is_empty());
}

/// `cancel_inbox` releases the cancelled item's blob refs
/// (upstream `projectCancelled` → `releaseMessage`): pending
/// input is externalized under the inbox id, so cancelling drops
/// those refs and any blob they alone kept alive, while shared
/// and catalogued blobs survive. A failed cancel (unknown id)
/// releases nothing, and the consumed path
/// (`take_next_user_inbox`, via `next_user_message`) is not a
/// cancel — its refs transfer to the delivered message.
#[test]
fn inbox_cancel_releases_blob_refs() {
    let engine = engine_at(".");
    let id = created_id(&engine);

    let doomed = engine.enqueue(&id, "user", serde_json::json!({"text": "cancel me with media"}), "queue");
    // Externalize under the inbox id, as the prompt HTTP path does.
    let refs = engine
        .externalize_attachments(
            &id,
            &doomed.id,
            &serde_json::json!([
                {"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"},
                {"data": "c2hhcmVk", "mime": "image/png", "name": "shared.png"}
            ])
            .as_array()
            .unwrap()
            .clone(),
        )
        .unwrap();
    assert_eq!(refs.len(), 2);
    let solo = crate::storage::sha256_hex(b"hello");
    let shared = crate::storage::sha256_hex(b"shared");
    assert_eq!(refs[0]["media"], serde_json::json!(solo));
    assert_eq!(refs[1]["media"], serde_json::json!(shared));
    // The same bytes referenced by a surviving message, and a
    // catalogued blob referenced only by the doomed item.
    engine.db.add_ref(&shared, &id, "msg_keep").unwrap();
    let catalogued = crate::storage::sha256_hex(b"inbox-cat");
    engine.db.put_blob(&catalogued, b"inbox-cat", "image/png").unwrap();
    engine.db.put_catalog("blob_cat_inbox", &catalogued, "image/png", 9, None).unwrap();
    engine.db.add_ref(&catalogued, &id, &doomed.id).unwrap();

    // A failed cancel releases nothing.
    assert!(!engine.cancel_inbox(&id, "msg_nope"));
    assert!(engine.db.blob_referenced(&solo));
    assert!(matches!(engine.db.get_blob(&solo), Ok(Some(_))));

    assert!(engine.cancel_inbox(&id, &doomed.id));
    assert_eq!(engine.db.refcount(&solo).unwrap(), 0);
    assert!(!engine.db.blob_referenced(&solo));
    assert!(matches!(engine.db.get_blob(&solo), Ok(None)), "unshared cancelled blob deleted");

    assert!(
        matches!(engine.db.get_blob(&shared), Ok(Some(_))),
        "shared blob survives via msg_keep"
    );
    assert!(engine.db.blob_referenced(&shared));
    assert_eq!(engine.db.refcount(&shared).unwrap(), 1);

    assert!(
        matches!(engine.db.get_blob(&catalogued), Ok(Some(_))),
        "catalog row keeps bytes alive"
    );
    assert!(!engine.db.blob_referenced(&catalogued), "cancelled item ref released");
    assert!(engine.db.get_catalog("blob_cat_inbox").unwrap().is_some());

    // Consuming (not cancelling) an item keeps its refs: they now
    // belong to the delivered message under the same id.
    let delivered = engine.enqueue(&id, "user", serde_json::json!({"text": "deliver me"}), "queue");
    engine
        .externalize_attachments(
            &id,
            &delivered.id,
            &serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
                .as_array()
                .unwrap()
                .clone(),
        )
        .unwrap();
    let (message_id, _, _, _) = engine.next_user_message(&id, "fallback".to_string());
    assert_eq!(message_id, delivered.id);
    assert_eq!(engine.db.refcount(&solo).unwrap(), 1);
    assert!(
        matches!(engine.db.get_blob(&solo), Ok(Some(_))),
        "consumed item refs transfer to the message"
    );
}

/// Pending inbox items are written through to the DB: a fresh
/// engine over a reopened file DB sees them (hydrated on first
/// inbox access, no session load needed), with delivery patches
/// applied, cancelled items gone, and delivered (consumed) items
/// not resurrected by a second restart.
#[test]
fn inbox_survives_engine_restart() {
    fn engine_on(db: Db) -> Engine {
        Engine::new(
            Arc::new(Registry {
                providers: Vec::new(),
                infos: Vec::new(),
                models: std::sync::RwLock::new(Vec::new()),
            }),
            EventBus::new(),
            Arc::new(db),
            ".".to_string(),
        )
    }

    let path = std::env::temp_dir().join(format!("opencode-session-inbox-restart-{}-{}.db", std::process::id(), now_ms()));
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }

    let (id, first_id, second_id) = {
        let engine = engine_on(Db::open(&path).unwrap());
        let id = created_id(&engine);
        let first = engine.enqueue(&id, "user", serde_json::json!({"text": "survive restart"}), "queue");
        let doomed = engine.enqueue(&id, "synthetic", serde_json::json!({"text": "cancel me"}), "steer");
        let second = engine.enqueue(&id, "user", serde_json::json!({"text": "second user"}), "steer");
        assert!(engine.patch_inbox(&id, &first.id, "steer"));
        assert!(engine.cancel_inbox(&id, &doomed.id));
        (id, first.id, second.id)
    };

    {
        // Fresh engine + fresh Db on the same file: pending items
        // hydrate straight from `inbox_items`.
        let engine = engine_on(Db::open(&path).unwrap());
        let wire = engine.list_inbox(&id);
        let ids: Vec<&str> = wire.iter().map(|w| w["id"].as_str().unwrap()).collect();
        assert_eq!(ids, [first_id.as_str(), second_id.as_str()]);
        assert_eq!(wire[0]["delivery"], serde_json::json!("steer"), "patched delivery persisted");
        assert_eq!(wire[0]["payload"], serde_json::json!({"text": "survive restart"}));
        assert_eq!(engine.get_inbox(&id, &first_id).unwrap().delivery, "steer");

        // Delivering the oldest user item consumes it durably.
        let (message_id, text, _, _) = engine.next_user_message(&id, "fallback".to_string());
        assert_eq!(message_id, first_id);
        assert_eq!(text, "survive restart");
        let wire = engine.list_inbox(&id);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["id"], serde_json::json!(second_id));
    }

    {
        // Second restart: the consumed item stays gone, the
        // still-pending one survives again.
        let engine = engine_on(Db::open(&path).unwrap());
        let wire = engine.list_inbox(&id);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["id"], serde_json::json!(second_id));
        assert_eq!(engine.get_inbox(&id, &first_id), None);
    }

    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

/// The `run_prompt` delivery step (`next_user_message`): a
/// pending `user` item is popped, its id becomes the user
/// message id, its payload text the message text and its
/// payload `files` the message attachments; other kinds stay
/// queued. With no user item pending, a fresh `msg_` id is
/// minted and the direct text is used with no files.
#[test]
fn prompt_delivery_uses_queued_item_id_and_text() {
    let engine = engine_at(".");
    let id = created_id(&engine);

    // A synthetic item queued first must not be consumed as the prompt.
    let synthetic = engine.enqueue(&id, "synthetic", serde_json::json!({"text": "bg note"}), "steer");
    let queued = engine.enqueue(
        &id,
        "user",
        serde_json::json!({
            "text": "queued prompt",
            "files": [{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}]
        }),
        "queue",
    );

    let (message_id, text, files, _) = engine.next_user_message(&id, "direct fallback".to_string());
    assert_eq!(message_id, queued.id);
    assert_eq!(text, "queued prompt");
    assert_eq!(
        files,
        serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
            .as_array()
            .unwrap()
            .clone()
    );
    // Popped: no longer pending; the synthetic item remains.
    assert_eq!(engine.get_inbox(&id, &queued.id), None);
    assert_eq!(engine.get_inbox(&id, &synthetic.id), Some(synthetic.clone()));

    // No user item left: fresh id, direct text, no files.
    let (fresh_id, text, files, _) = engine.next_user_message(&id, "direct fallback".to_string());
    assert!(fresh_id.starts_with("msg_"));
    assert_ne!(fresh_id, queued.id);
    assert_eq!(text, "direct fallback");
    assert!(files.is_empty());

    // A queued user item without payload text keeps its id but
    // falls back to the direct text.
    let bare = engine.enqueue(&id, "user", serde_json::json!({}), "steer");
    let (message_id, text, files, _) = engine.next_user_message(&id, "direct fallback".to_string());
    assert_eq!(message_id, bare.id);
    assert_eq!(text, "direct fallback");
    assert!(files.is_empty());
}

#[test]
fn base64_decode_vectors() {
    assert_eq!(base64_decode(""), Some(Vec::new()));
    assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
    assert_eq!(base64_decode("aGVsbG8").unwrap(), b"hello");
    assert_eq!(base64_decode("TWFu").unwrap(), b"Man");
    assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
    assert_eq!(base64_decode("TQ==").unwrap(), b"M");
    // Whitespace is ignored; urlsafe alphabet decodes like standard.
    assert_eq!(base64_decode("aGVs bG8=\n").unwrap(), b"hello");
    assert_eq!(base64_decode("-_8=").unwrap(), vec![0xfb, 0xff]);
    // Rejected: non-alphabet bytes, lone trailing char, payload after padding.
    assert_eq!(base64_decode("!!!"), None);
    assert_eq!(base64_decode("a"), None);
    assert_eq!(base64_decode("a==="), None);
    assert_eq!(base64_decode("TQ==TQ=="), None);
}

/// Inline attachments are stored content-addressed and returned
/// as media-ref parts (`media` = bare sha256 hex, `uri` =
/// upstream `media:<hash>` ref form).
#[test]
fn externalize_stores_blob_and_returns_ref_parts() {
    let engine = engine_at(".");
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let files = serde_json::json!([
        {"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"},
        {"data": png, "mime": "image/png", "name": "shot.png"},
        {"url": "data:text/plain;base64,TWFu", "name": "man.txt"}
    ])
    .as_array()
    .unwrap()
    .clone();
    let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
    assert_eq!(refs.len(), 3);

    let hello_hash = crate::storage::sha256_hex(b"hello");
    assert_eq!(refs[0]["type"], serde_json::json!("file"));
    assert_eq!(refs[0]["media"], serde_json::json!(hello_hash));
    assert_eq!(refs[0]["uri"], serde_json::json!(format!("media:{hello_hash}")));
    assert_eq!(refs[0]["mime"], serde_json::json!("text/plain"));
    assert_eq!(refs[0]["name"], serde_json::json!("hi.txt"));
    assert_eq!(refs[0]["bytes"].as_u64(), Some(5));
    assert_eq!(
        engine.db.get_blob(&hello_hash).unwrap(),
        Some((b"hello".to_vec(), "text/plain".to_string()))
    );

    let png_hash = refs[1]["media"].as_str().unwrap().to_string();
    assert_eq!(png_hash.len(), 64);
    assert_eq!(refs[1]["uri"], serde_json::json!(format!("media:{png_hash}")));
    assert_eq!(refs[1]["mime"], serde_json::json!("image/png"));
    assert_eq!(refs[1]["name"], serde_json::json!("shot.png"));
    assert_eq!(engine.db.get_blob(&png_hash).unwrap().unwrap().1, "image/png");

    // Data-URI url: mime taken from the URI when not given explicitly.
    assert_eq!(refs[2]["media"], serde_json::json!(crate::storage::sha256_hex(b"Man")));
    assert_eq!(refs[2]["mime"], serde_json::json!("text/plain"));
    assert_eq!(refs[2]["name"], serde_json::json!("man.txt"));
    assert_eq!(refs[2]["bytes"].as_u64(), Some(3));
}

/// Attachments without decodable bytes are skipped (no blob, no
/// ref); a storable entry without mime/name defaults the mime
/// and omits `name`.
#[test]
fn externalize_skips_missing_or_invalid_data() {
    let engine = engine_at(".");
    let files = serde_json::json!([
        {"mime": "image/png", "name": "nope.png"},
        {"url": "https://example.com/x.png", "mime": "image/png", "name": "remote.png"},
        {"data": "!!!not-base64!!!", "mime": "text/plain"},
        {"name": "empty.txt"},
        "not-an-object",
        {"data": "aGVsbG8="}
    ])
    .as_array()
    .unwrap()
    .clone();
    let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0]["media"], serde_json::json!(crate::storage::sha256_hex(b"hello")));
    assert_eq!(refs[0]["mime"], serde_json::json!("application/octet-stream"));
    assert!(refs[0].get("name").is_none());
    assert_eq!(engine.db.list_blob_hashes().unwrap(), vec![crate::storage::sha256_hex(b"hello")]);
}

/// With `experimental.media_blob` on (the default dev channel), new tool
/// results externalize inline `data:` images before storage, old inline rows
/// migrate lazily row-by-row when loaded, and fork copies re-record blob refs
/// under the fork's own message ids.
#[test]
fn tool_media_externalizes_migrates_and_forks_refs() {
    use base64::Engine as _;
    let root = move_temp_root("tool-media");
    let directory = root.display().to_string();
    let engine = engine_at(&directory);
    let info = engine
        .create_session_with(CreateSessionInput {
            title: Some("Tool media".to_string()),
            location: Some(serde_json::json!({"directory": directory})),
            ..Default::default()
        })
        .expect("create session");
    assert!(crate::config::experimental_media_blob(&directory));
    let sid = info.get("id").and_then(Value::as_str).unwrap().to_string();
    let png = b"\x89PNG\r\n\x1a\nsmall-tool-media";
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    let data_uri = format!("data:image/png;base64,{encoded}");
    let hash = crate::storage::sha256_hex(png);
    let msg = serde_json::json!({
        "id": "msg_tool_media",
        "sessionID": sid,
        "type": "assistant",
        "role": "assistant",
        "agent": "build",
        "model": {"id": "m", "providerID": "p"},
        "content": [{
            "type": "tool", "id": "call_1", "name": "read", "executed": false,
            "state": {"status": "completed", "input": {}, "content": [
                {"type": "text", "text": "Image read successfully: shot.png [image/png]"},
                {"type": "file", "uri": data_uri, "mime": "image/png", "name": "shot.png"}
            ]},
            "time": {"created": 1, "ran": 1, "completed": 1}
        }],
        "time": {"created": 1, "completed": 2}
    });
    engine.push_message(&sid, msg.clone());

    let ref_uri = format!("media:{hash}");
    let stored = engine.db.list_messages(&sid).unwrap();
    assert_eq!(stored[0]["content"][0]["state"]["content"][1]["uri"], serde_json::json!(ref_uri));
    assert_eq!(engine.db.get_blob(&hash).unwrap(), Some((png.to_vec(), "image/png".to_string())));
    assert!(
        engine
            .db
            .refs_for_blob(&hash)
            .unwrap()
            .iter()
            .any(|r| { r["sessionID"] == serde_json::json!(sid) && r["messageID"] == serde_json::json!("msg_tool_media") })
    );
    let chat = engine.to_chat(&sid);
    let tool = chat.iter().find(|m| m.role == "tool").expect("tool message");
    let content = tool.content.as_ref().and_then(Value::as_array).expect("tool content");
    let media_data = content
        .iter()
        .find_map(|part| part.pointer("/media/data").and_then(Value::as_str))
        .expect("hydrated media data");
    assert_eq!(media_data, encoded);

    // Simulate a pre-externalization DB row (inline data URI) under a fresh
    // DB-only session; loading it migrates the row and records refs.
    let legacy_id = "ses_legacy_media";
    engine
        .db
        .upsert_session(&serde_json::json!({
            "id": legacy_id,
            "directory": directory,
            "location": {"directory": directory},
            "time": {"created": 10, "updated": 10}
        }))
        .unwrap();
    let mut legacy = msg.clone();
    legacy["id"] = serde_json::json!("msg_legacy_media");
    legacy["sessionID"] = serde_json::json!(legacy_id);
    legacy["content"][0]["state"]["content"][1]["uri"] = serde_json::json!(data_uri);
    engine.db.insert_message(legacy_id, &legacy).unwrap();
    assert!(engine.hydrate_session(legacy_id));
    let migrated = engine.db.list_messages(legacy_id).unwrap();
    assert_eq!(migrated[0]["content"][0]["state"]["content"][1]["uri"], serde_json::json!(ref_uri));
    assert!(
        engine
            .db
            .refs_for_blob(&hash)
            .unwrap()
            .iter()
            .any(|r| { r["sessionID"] == serde_json::json!(legacy_id) && r["messageID"] == serde_json::json!("msg_legacy_media") })
    );

    // Forking the externalized session records refs for the copied message id.
    let fork = engine.fork_session_before(&sid, None).expect("fork");
    let fork_id = fork.get("id").and_then(Value::as_str).unwrap().to_string();
    let fork_messages = engine.db.list_messages(&fork_id).unwrap();
    let fork_message_id = fork_messages
        .iter()
        .find(|m| m["type"] == "assistant")
        .and_then(|m| m["id"].as_str())
        .expect("fork copied assistant message")
        .to_string();
    assert!(
        engine
            .db
            .refs_for_blob(&hash)
            .unwrap()
            .iter()
            .any(|r| { r["sessionID"] == serde_json::json!(fork_id) && r["messageID"] == serde_json::json!(fork_message_id) }),
        "fork copy must record its own blob ref: {:?}",
        engine.db.refs_for_blob(&hash).unwrap()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// An already-external `media:<hash>` ref passes through as a
/// ref part without needing inline bytes.
#[test]
fn externalize_passes_through_existing_media_ref() {
    let engine = engine_at(".");
    let hash = "a".repeat(64);
    let files = serde_json::json!([{"uri": format!("media:{hash}"), "mime": "image/png", "name": "again.png"}])
        .as_array()
        .unwrap()
        .clone();
    let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0]["media"], serde_json::json!(hash));
    assert_eq!(refs[0]["uri"], serde_json::json!(format!("media:{hash}")));
    assert_eq!(refs[0]["mime"], serde_json::json!("image/png"));
    assert_eq!(refs[0]["name"], serde_json::json!("again.png"));
    assert!(refs[0].get("bytes").is_none());
    assert!(engine.db.list_blob_hashes().unwrap().is_empty());
}

/// r29-2: a `put_blob` failure under `SQLITE_FULL` propagates
/// out of `externalize_attachments` (upstream `save` `orDie`)
/// instead of silently dropping the file: the error chain
/// still carries the rusqlite full-disk text the HTTP prompt
/// handler maps via `db_error_body` to the 500 "Storage is
/// full" defect shape, and no blob row is left behind.
#[test]
fn externalize_blob_storage_full_propagates() {
    let engine = engine_at(".");
    cap_db_at_current_size(&engine);
    // "eHh4" decodes to "xxx"; repeated, it needs new pages
    // the capped DB cannot provide.
    let files = serde_json::json!([{"data": "eHh4".repeat(50_000), "mime": "text/plain", "name": "big.txt"}])
        .as_array()
        .unwrap()
        .clone();
    let err = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap_err();
    assert!(crate::storage::is_storage_full(&err), "{err:#}");
    let body = crate::types::db_error_body(&format!("{err:#}"));
    assert_eq!(body["_tag"], "UnknownError");
    assert_eq!(body["message"], "Storage is full");
    let big_hash = crate::storage::sha256_hex("xxx".repeat(50_000).as_bytes());
    assert!(matches!(engine.db.get_blob(&big_hash), Ok(None)), "no blob row left behind");
}

/// r29-2: any other `put_blob` failure (here: dropped `blobs`
/// table, a non-FULL error) also propagates, with context,
/// rather than silently skipping the file — upstream `save`
/// `orDie`s on every DB error, not only `SQLITE_FULL`.
#[test]
fn externalize_blob_failure_propagates() {
    let engine = engine_at(".");
    engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blobs").unwrap();
    let files = serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
        .as_array()
        .unwrap()
        .clone();
    let err = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap_err();
    assert!(!crate::storage::is_storage_full(&err), "{err:#}");
    assert!(format!("{err:#}").contains("store blob"), "{err:#}");
}

/// r30-3: an `add_ref` failure (dropped `blob_refs`) does not fail
/// externalize: the ref part is still returned, and the blob this
/// call just stored (unreferenced, uncatalogued) is cleaned up.
#[test]
fn externalize_add_ref_failure_logs_and_cleans_up() {
    let engine = engine_at(".");
    engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
    let files = serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
        .as_array()
        .unwrap()
        .clone();
    let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
    assert_eq!(refs.len(), 1);
    let hash = crate::storage::sha256_hex(b"hello");
    assert_eq!(refs[0]["uri"], serde_json::json!(format!("media:{hash}")));
    assert!(
        matches!(engine.db.get_blob(&hash), Ok(None)),
        "newly stored unreferenced blob removed"
    );
}

/// r30-3: cleanup must not delete a catalogued blob whose hash
/// matches, even when `add_ref` fails.
#[test]
fn externalize_add_ref_failure_keeps_catalogued_blob() {
    let engine = engine_at(".");
    let hash = crate::storage::sha256_hex(b"hello");
    engine.db.put_catalog("blob_cat_r303", &hash, "text/plain", 5, None).unwrap();
    engine.db.conn.lock().unwrap().execute_batch("DROP TABLE blob_refs").unwrap();
    let files = serde_json::json!([{"data": "aGVsbG8=", "mime": "text/plain", "name": "hi.txt"}])
        .as_array()
        .unwrap()
        .clone();
    let refs = engine.externalize_attachments("ses_test", "msg_test", &files).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(
        engine.db.get_blob(&hash).unwrap(),
        Some((b"hello".to_vec(), "text/plain".to_string()))
    );
}

fn durable_ids(engine: &Engine, id: &str) -> Vec<String> {
    engine
        .db
        .list_messages_durable(id)
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

/// `stage_revert` records canonical `{messageID, files: []}` on the session
/// info (memory and DB), rejects unknown sessions/messages without disturbing
/// a previously staged boundary, and `clear_revert` removes it (idempotently,
/// with no write/event when nothing is staged) without touching messages.
#[test]
fn revert_stage_and_clear_round_trip() {
    let engine = engine_with_fixture();
    let staged = engine.stage_revert("ses_test", "msg_b").unwrap();
    // Canonical Session.Revert shape: boundary + empty files. Git-backed
    // locations also record the original snapshot tree (optional upstream).
    assert_eq!(staged["messageID"], "msg_b");
    assert_eq!(staged["files"], serde_json::json!([]));
    assert!(staged.get("snapshot").is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty())));
    assert_eq!(engine.get("ses_test").unwrap()["revert"], staged);
    let persisted = engine.db.get_session("ses_test").unwrap().unwrap();
    assert_eq!(persisted["revert"], staged);
    // Staging alone removes nothing.
    assert_eq!(durable_ids(&engine, "ses_test").len(), 9);

    // Unknown message: MessageNotFound, staged boundary unchanged.
    let err = engine.stage_revert("ses_test", "msg_nope").unwrap_err();
    assert!(
        matches!(&err, SessionError::MessageNotFound(mid) if mid == "msg_nope"),
        "err={err:?}"
    );
    assert_eq!(engine.get("ses_test").unwrap()["revert"], staged);

    // Unknown session wins over the message check.
    let err = engine.stage_revert("ses_nope", "msg_nope").unwrap_err();
    assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");

    // Re-staging moves the boundary.
    let restaged = engine.stage_revert("ses_test", "msg_x").unwrap();
    assert_eq!(restaged["messageID"], "msg_x");
    assert_eq!(restaged["files"], serde_json::json!([]));
    assert!(restaged.get("snapshot").is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty())));
    assert_eq!(engine.get("ses_test").unwrap()["revert"], restaged);

    // Clear removes the key in memory and in the DB; messages stay.
    let cleared = engine.clear_revert("ses_test").unwrap();
    assert!(cleared.get("revert").is_none());
    assert!(engine.get("ses_test").unwrap().get("revert").is_none());
    let persisted = engine.db.get_session("ses_test").unwrap().unwrap();
    assert!(persisted.get("revert").is_none());
    assert_eq!(durable_ids(&engine, "ses_test").len(), 9);

    // Clearing again is an idempotent Ok no-op: persisted row unchanged;
    // unknown session is NotFound.
    let before = engine.db.get_session("ses_test").unwrap();
    assert!(engine.clear_revert("ses_test").unwrap().get("revert").is_none());
    assert_eq!(engine.db.get_session("ses_test").unwrap(), before);
    let err = engine.clear_revert("ses_nope").unwrap_err();
    assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
}

/// `commit_revert` deletes the boundary message and everything after it
/// (upstream projector `seq >= boundary.seq`; fixture order is msg_z,
/// msg_assistant, msg_b, ...), in memory and in the DB, clears staged state.
#[test]
fn revert_commit_truncates_from_boundary_inclusive() {
    let engine = engine_with_fixture();
    engine.stage_revert("ses_test", "msg_b").unwrap();
    let committed = engine.commit_revert("ses_test").unwrap();
    assert!(committed.get("revert").is_none());

    let expected = vec!["msg_z".to_string(), "msg_assistant".to_string()];
    assert_eq!(ids(&engine.messages("ses_test")), expected);
    assert_eq!(durable_ids(&engine, "ses_test"), expected);
    let (page, _, _) = engine
        .list_messages_page_ordered("ses_test", None, 50, Some(MessageOrder::Asc), None)
        .unwrap();
    assert_eq!(ids(&page), expected);
    let persisted = engine.db.get_session("ses_test").unwrap().unwrap();
    assert!(persisted.get("revert").is_none());

    // Committing at the last message removes just that message (8 remain).
    let engine = engine_with_fixture();
    engine.stage_revert("ses_test", "msg_idle").unwrap();
    engine.commit_revert("ses_test").unwrap();
    let remaining = durable_ids(&engine, "ses_test");
    assert_eq!(remaining.len(), 8);
    assert!(!remaining.iter().any(|id| id == "msg_idle"));
    assert_eq!(engine.messages("ses_test").len(), 8);

    // Committing at the first message keeps nothing before it.
    let engine = engine_with_fixture();
    engine.stage_revert("ses_test", "msg_z").unwrap();
    engine.commit_revert("ses_test").unwrap();
    assert!(durable_ids(&engine, "ses_test").is_empty());
    assert!(engine.messages("ses_test").is_empty());
}

/// `commit_revert` releases the truncated messages' blob refs
/// (upstream projector `releaseFrom`): an unshared blob's row is
/// deleted with its last ref, a blob shared with another session
/// or named by a catalog row survives, and the kept boundary
/// message's refs are untouched. Staging alone releases nothing.
#[test]
fn revert_commit_releases_blob_refs_of_truncated_messages() {
    let engine = engine_with_fixture();
    let solo = crate::storage::sha256_hex(b"revert-solo");
    engine.db.put_blob(&solo, b"revert-solo", "image/png").unwrap();
    engine.db.add_ref(&solo, "ses_test", "msg_x").unwrap();

    let shared = crate::storage::sha256_hex(b"revert-shared");
    engine.db.put_blob(&shared, b"revert-shared", "image/png").unwrap();
    engine.db.add_ref(&shared, "ses_test", "msg_x").unwrap();
    engine.db.add_ref(&shared, "ses_other", "msg_other").unwrap();

    let kept = crate::storage::sha256_hex(b"revert-kept");
    engine.db.put_blob(&kept, b"revert-kept", "image/png").unwrap();
    engine.db.add_ref(&kept, "ses_test", "msg_assistant").unwrap();

    let catalogued = crate::storage::sha256_hex(b"revert-catalogued");
    engine.db.put_blob(&catalogued, b"revert-catalogued", "image/png").unwrap();
    engine
        .db
        .put_catalog("blob_cat_revert", &catalogued, "image/png", 15, None)
        .unwrap();
    engine.db.add_ref(&catalogued, "ses_test", "msg_a").unwrap();

    let cat_keyed = crate::storage::sha256_hex(b"revert-cat-keyed");
    engine.db.put_blob(&cat_keyed, b"revert-cat-keyed", "image/png").unwrap();
    engine
        .db
        .put_catalog("blob_cat_revert2", &cat_keyed, "image/png", 16, None)
        .unwrap();
    engine.db.add_ref("blob_cat_revert2", "ses_test", "msg_synthetic").unwrap();

    engine.stage_revert("ses_test", "msg_b").unwrap();
    assert!(engine.db.blob_referenced(&solo), "staging alone releases nothing");
    engine.commit_revert("ses_test").unwrap();
    assert_eq!(
        durable_ids(&engine, "ses_test"),
        vec!["msg_z".to_string(), "msg_assistant".to_string()]
    );

    assert!(matches!(engine.db.get_blob(&solo), Ok(None)), "unshared truncated blob deleted");
    assert!(!engine.db.blob_referenced(&solo));
    assert_eq!(engine.db.refcount(&solo).unwrap(), 0);

    assert!(
        matches!(engine.db.get_blob(&shared), Ok(Some(_))),
        "shared blob survives for ses_other"
    );
    assert!(engine.db.blob_referenced(&shared));
    let shared_refs = engine.db.refs_for_hash(&shared);
    assert_eq!(shared_refs.len(), 1);
    assert_eq!(shared_refs[0]["sessionID"], serde_json::json!("ses_other"));

    assert!(matches!(engine.db.get_blob(&kept), Ok(Some(_))), "pre-boundary message blob kept");
    assert_eq!(engine.db.refcount(&kept).unwrap(), 1);

    assert!(
        matches!(engine.db.get_blob(&catalogued), Ok(Some(_))),
        "catalog row keeps bytes alive"
    );
    assert!(!engine.db.blob_referenced(&catalogued), "truncated bare-hash ref released");
    assert!(engine.db.get_catalog("blob_cat_revert").unwrap().is_some());

    assert!(
        matches!(engine.db.get_blob(&cat_keyed), Ok(Some(_))),
        "catalog row keeps cat-keyed bytes alive"
    );
    assert!(engine.db.refs_for_hash(&cat_keyed).is_empty(), "truncated catalog-id ref released");
}

/// Info-only metadata updates no longer materialize/retain the transcript:
/// `switch_model` leaves the RAM entry lazy, reads still see DB rows, and
/// `load_or_get` (fork/prompt paths) hydrates it on demand.
#[test]
fn update_info_keeps_transcript_lazy_and_hydrates_on_demand() {
    let engine = engine_with_fixture();
    engine
        .switch_model("ses_test", serde_json::json!({"id": "m1", "providerID": "p1"}))
        .unwrap();
    {
        let guard = engine.sessions.lock().unwrap();
        let state = guard.get("ses_test").expect("info entry created");
        assert!(!state.messages_loaded);
        assert!(state.messages.is_empty());
    }
    assert_eq!(ids(&engine.messages("ses_test")).len(), 9);
    {
        let guard = engine.sessions.lock().unwrap();
        assert!(!guard.get("ses_test").unwrap().messages_loaded, "read stays lazy");
    }
    let (_, loaded) = engine.load_or_get("ses_test").unwrap();
    assert_eq!(loaded.len(), 9);
    {
        let guard = engine.sessions.lock().unwrap();
        let state = guard.get("ses_test").unwrap();
        assert!(state.messages_loaded);
        assert_eq!(state.messages.len(), 9);
    }
}

/// Info-only session reads/updates must not pull a large transcript into
/// RAM; finished transcripts are evicted back to SQLite when idle.
#[test]
fn info_access_stays_lazy_and_idle_transcript_evicts() {
    let engine = engine_with_fixture();
    assert!(engine.hydrate_session_info("ses_test"));
    {
        let guard = engine.sessions.lock().unwrap();
        let state = guard.get("ses_test").expect("info entry");
        assert!(!state.messages_loaded);
        assert!(state.messages.is_empty());
    }
    engine.patch_session("ses_test", &serde_json::json!({"title": "Lazy"})).unwrap();
    engine.add_synthetic("ses_test", "lazy note".to_string()).unwrap();
    {
        let guard = engine.sessions.lock().unwrap();
        let state = guard.get("ses_test").unwrap();
        assert!(!state.messages_loaded, "patch/synthetic stay lazy");
        assert!(state.messages.is_empty());
    }
    assert_eq!(engine.messages("ses_test").len(), fixture_messages().len() + 1);

    let (_, loaded) = engine.load_or_get("ses_test").unwrap();
    assert_eq!(loaded.len(), fixture_messages().len() + 1);
    assert!(engine.sessions.lock().unwrap().get("ses_test").unwrap().messages_loaded);

    // A running session keeps its working transcript.
    engine.running.lock().unwrap().insert("ses_test".to_string());
    engine.release_loaded_transcript("ses_test");
    assert!(engine.sessions.lock().unwrap().get("ses_test").unwrap().messages_loaded);
    engine.running.lock().unwrap().remove("ses_test");

    engine.release_loaded_transcript("ses_test");
    {
        let guard = engine.sessions.lock().unwrap();
        let state = guard.get("ses_test").unwrap();
        assert!(!state.messages_loaded);
        assert!(state.messages.is_empty());
    }
    assert_eq!(engine.messages("ses_test").len(), fixture_messages().len() + 1);
}

/// Commit edge cases: nothing staged is an idempotent no-op (204), unknown
/// session is NotFound, and a staged boundary that no longer exists is an
/// internal defect (state left untouched, never a typed MessageNotFound 404).
#[test]
fn revert_commit_errors_leave_state_untouched() {
    let engine = engine_with_fixture();
    let before = engine.db.get_session("ses_test").unwrap();
    let noop = engine.commit_revert("ses_test").unwrap();
    assert!(noop.get("revert").is_none());
    assert_eq!(engine.db.get_session("ses_test").unwrap(), before);
    let err = engine.commit_revert("ses_nope").unwrap_err();
    assert!(matches!(&err, SessionError::NotFound(mid) if mid == "ses_nope"), "err={err:?}");
    assert_eq!(durable_ids(&engine, "ses_test").len(), 9);

    // Boundary message removed from both the DB and memory after staging.
    engine.stage_revert("ses_test", "msg_b").unwrap();
    engine
        .db
        .conn
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM messages WHERE session_id = ?1 AND id = ?2",
            rusqlite::params!["ses_test", "msg_b"],
        )
        .unwrap();
    engine
        .sessions
        .lock()
        .unwrap()
        .get_mut("ses_test")
        .unwrap()
        .messages
        .retain(|m| m.get("id").and_then(|v| v.as_str()) != Some("msg_b"));
    let err = engine.commit_revert("ses_test").unwrap_err();
    assert!(
        matches!(&err, SessionError::RevertBoundaryMissing(mid) if mid == "msg_b"),
        "err={err:?}"
    );
    assert_eq!(durable_ids(&engine, "ses_test").len(), 8);
    let revert = engine.get("ses_test").unwrap()["revert"].clone();
    assert_eq!(revert["messageID"], "msg_b");
    assert_eq!(revert["files"], serde_json::json!([]));
    assert!(revert.get("snapshot").is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty())));
}

/// Pending inbox items enqueued at/after the boundary are dropped by revert
/// commit (memory + DB), running sessions are Busy for all revert operations,
/// and `compact` auto-commits a staged revert before appending its summary.
#[test]
fn revert_commit_drops_inbox_busy_checks_and_compact_auto_commits() {
    let engine = engine_with_fixture();
    let pending = engine.enqueue("ses_test", "user", serde_json::json!({"text": "queued"}), "steer");
    assert!(pending.enqueued_seq > 0);
    assert_eq!(engine.list_inbox("ses_test").len(), 1);
    engine.stage_revert("ses_test", "msg_b").unwrap();
    engine.commit_revert("ses_test").unwrap();
    assert!(engine.list_inbox("ses_test").is_empty());
    assert!(engine.db.list_inbox("ses_test").unwrap().is_empty());

    // Busy: active running prompt refuses revert stage/clear/commit and
    // compact without mutating state.
    let engine = engine_with_fixture();
    engine.running.lock().unwrap().insert("ses_test".to_string());
    let err = engine.stage_revert("ses_test", "msg_b").unwrap_err();
    assert!(matches!(&err, SessionError::Busy(id) if id == "ses_test"), "err={err:?}");
    engine.stage_revert_with_files("ses_test", "msg_b", Some(true)).unwrap_err();
    let err = engine.clear_revert("ses_test").unwrap_err();
    assert!(matches!(&err, SessionError::Busy(_)), "err={err:?}");
    let err = engine.commit_revert("ses_test").unwrap_err();
    assert!(matches!(&err, SessionError::Busy(_)), "err={err:?}");
    let err = engine.compact("ses_test").unwrap_err();
    assert!(matches!(&err, SessionError::Busy(_)), "err={err:?}");
    assert_eq!(durable_ids(&engine, "ses_test").len(), 9);
    engine.running.lock().unwrap().remove("ses_test");

    // Compact auto-commits the staged revert first, then appends compaction.
    engine.stage_revert("ses_test", "msg_b").unwrap();
    let compacted = engine.compact("ses_test").unwrap();
    assert_eq!(compacted["type"], "compaction");
    let remaining = durable_ids(&engine, "ses_test");
    assert_eq!(remaining.len(), 3, "kept before boundary + compaction: {remaining:?}");
    assert_eq!(&remaining[..2], &["msg_z".to_string(), "msg_assistant".to_string()]);
    assert!(engine.get("ses_test").unwrap().get("revert").is_none());
}

/// `session_stats` returns exactly the required
/// `SessionStats.Info` fields, derived from durable messages:
/// user/assistant counts, assistant token/cost sums, summary tool
/// totals by part status, UTC-day activity with
/// activeDays/streak, first/last range, and per-model grouping.
#[test]
fn session_stats_derives_from_messages() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u1","sessionID":id,"role":"user","type":"user","text":"hi","time":{"created":0}}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_syn","sessionID":id,"role":"synthetic","type":"synthetic","text":"note","time":{"created":1000}}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a1","sessionID":id,"role":"assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"m1"},"cost":1.5,"tokens":{"input":10,"output":2,"reasoning":1,"cache":{"read":3,"write":4}},"content":[{"type":"text","text":"one"},{"type":"tool","id":"call_1","name":"read","state":{"status":"completed"}},{"type":"tool","id":"call_2","name":"bash","state":{"status":"error"}},{"type":"tool","id":"call_3","name":"read","state":{"status":"pending"}}],"time":{"created":3600000}}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a2","sessionID":id,"role":"assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"m1"},"cost":0.5,"tokens":{"input":5,"output":1,"reasoning":0,"cache":{"read":0,"write":0}},"content":[{"type":"text","text":"two"}],"time":{"created":86401000}}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u2","sessionID":id,"role":"user","type":"user","text":"again","time":{"created":172800000}}),
    );

    let stats = engine.session_stats(&id);
    // Exact SessionStats.Info required field set, no extras.
    let mut keys: Vec<&str> = stats.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "activeDays",
            "activity",
            "cost",
            "models",
            "prompts",
            "range",
            "sessions",
            "steps",
            "streak",
            "subagents",
            "tokens",
            "tools"
        ]
    );
    assert_eq!(stats["sessions"], serde_json::json!(1));
    assert_eq!(stats["subagents"], serde_json::json!(0));
    assert_eq!(stats["prompts"], serde_json::json!(2));
    assert_eq!(stats["steps"], serde_json::json!(2));
    assert_eq!(
        stats["tokens"],
        serde_json::json!({"input":15,"output":3,"reasoning":1,"cache":{"read":3,"write":4}})
    );
    assert_eq!(stats["cost"].as_f64(), Some(2.0));
    assert_eq!(
        stats["tools"],
        serde_json::json!({"mode":"summary","totals":{"calls":3,"succeeded":1,"failed":1,"unfinished":1}})
    );
    assert_eq!(stats["range"], serde_json::json!({"from":0,"to":172800000}));
    assert_eq!(
        stats["activity"],
        serde_json::json!([
            {"date":"1970-01-01","steps":1},
            {"date":"1970-01-02","steps":1}
        ])
    );
    assert_eq!(stats["activeDays"], serde_json::json!(2));
    assert_eq!(stats["streak"], serde_json::json!(2));
    let models = stats["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], serde_json::json!({"id":"m1","providerID":"test"}));
    assert_eq!(models[0]["steps"], serde_json::json!(2));
    assert_eq!(models[0]["tokens"], stats["tokens"]);
    assert_eq!(models[0]["cost"].as_f64(), Some(2.0));

    // Unknown session: same shape, zeroed.
    let unknown = engine.session_stats("ses_nope");
    assert_eq!(unknown["sessions"], serde_json::json!(0));
    assert_eq!(unknown["subagents"], serde_json::json!(0));
    assert_eq!(unknown["prompts"], serde_json::json!(0));
    assert_eq!(unknown["steps"], serde_json::json!(0));
    assert_eq!(
        unknown["tokens"],
        serde_json::json!({"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}})
    );
    assert_eq!(unknown["cost"].as_f64(), Some(0.0));
    assert_eq!(unknown["range"], serde_json::json!({"from":0,"to":0}));
    assert_eq!(unknown["activity"], serde_json::json!([]));
    assert_eq!(unknown["models"], serde_json::json!([]));
    assert_eq!(
        unknown["tools"],
        serde_json::json!({"mode":"summary","totals":{"calls":0,"succeeded":0,"failed":0,"unfinished":0}})
    );
    assert_eq!(unknown["activeDays"], serde_json::json!(0));
    assert_eq!(unknown["streak"], serde_json::json!(0));
}

/// `session_log` returns only the requested session's events,
/// projected to exactly `{seq,type,data,time}` in ascending seq
/// order, with `limit` applied after filtering.
#[test]
fn session_log_filters_by_session_and_caps_after_filtering() {
    let engine = engine_at(".");
    // Creating the session records one `session.created` event.
    let id = created_id(&engine);
    engine
        .db
        .insert_event(Some(&id), "custom.one", &serde_json::json!({"x": 1}))
        .unwrap();
    engine
        .db
        .insert_event(Some("ses_other"), "custom.other", &serde_json::json!({"y": 2}))
        .unwrap();
    engine
        .db
        .insert_event(Some(&id), "custom.two", &serde_json::json!({"z": 3}))
        .unwrap();

    let log = engine.session_log(&id, 50);
    assert_eq!(log.len(), 3);
    for event in &log {
        let mut keys: Vec<&str> = event.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["data", "seq", "time", "type"]);
        assert!(event["time"]["created"].as_i64().unwrap_or(0) > 0);
    }
    let seqs: Vec<i64> = log.iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    assert!(seqs[0] < seqs[1] && seqs[1] < seqs[2], "seqs={seqs:?}");
    assert_eq!(log[0]["type"], serde_json::json!("session.created"));
    assert_eq!(log[1]["type"], serde_json::json!("custom.one"));
    assert_eq!(log[1]["data"], serde_json::json!({"x": 1}));
    assert_eq!(log[2]["type"], serde_json::json!("custom.two"));
    assert_eq!(log[2]["data"], serde_json::json!({"z": 3}));

    let capped = engine.session_log(&id, 2);
    assert_eq!(capped.len(), 2);
    assert_eq!(capped[1]["type"], serde_json::json!("custom.one"));
    assert!(engine.session_log(&id, 0).is_empty());

    let other = engine.session_log("ses_other", 10);
    assert_eq!(other.len(), 1);
    assert_eq!(other[0]["type"], serde_json::json!("custom.other"));
    assert!(engine.session_log("ses_nope", 10).is_empty());
}

/// `context_raw` indexes the prompt parts before the active-epoch
/// messages, maps message roles tolerantly, keeps indices and
/// offsets sequential, sums `measuredPrompt` over all parts, and
/// never embeds verbatim text.
#[test]
fn context_raw_indexes_prompt_and_epoch_messages() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_u","sessionID":id,"role":"user","type":"user","content":[{"type":"text","text":"12345678"}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_a","sessionID":id,"role":"assistant","type":"assistant","content":[{"type":"text","text":"abcd"}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_t","sessionID":id,"role":"tool","content":[{"type":"tool-result","id":"call_1","name":"read","text":"x"}]}),
    );
    push_stored(
        &engine,
        &id,
        serde_json::json!({"id":"msg_s","sessionID":id,"role":"system","type":"system","text":"sys!"}),
    );

    let raw = engine.context_raw(&id);
    assert_eq!(raw["sessionID"], serde_json::json!(id));
    assert_eq!(raw["throughSeq"], serde_json::json!(4));
    assert_eq!(raw["source"], serde_json::json!("estimated"));
    let parts = raw["parts"].as_array().unwrap();
    assert!(!parts.is_empty());
    let mut total: u64 = 0;
    for (pos, part) in parts.iter().enumerate() {
        assert_eq!(part["index"].as_u64(), Some(pos as u64));
        assert!(part.get("text").is_none(), "part embeds text: {part}");
        assert_eq!(part["offsetTokens"].as_u64(), Some(total));
        total += part["tokens"].as_u64().unwrap();
    }
    assert_eq!(raw["measuredPrompt"].as_u64(), Some(total));

    let msg_parts: Vec<&Value> = parts.iter().filter(|p| p["slot"] == "messages").collect();
    let roles: Vec<&str> = msg_parts.iter().map(|p| p["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "system"]);
    let tokens: Vec<u64> = msg_parts.iter().map(|p| p["tokens"].as_u64().unwrap()).collect();
    assert_eq!(tokens, [2, 1, 1, 1]);
    assert_eq!(msg_parts[0]["ref"]["messageID"], serde_json::json!("msg_u"));
    assert_eq!(msg_parts[3]["category"], serde_json::json!("baseline"));
    assert_eq!(msg_parts[0]["category"], serde_json::json!("chat"));
    // Prompt parts (when present) precede the message parts.
    let first_msg = parts.iter().position(|p| p["slot"] == "messages").unwrap();
    assert!(
        parts[..first_msg]
            .iter()
            .all(|p| matches!(p["slot"].as_str(), Some("system" | "tools")))
    );
}

/// `is_running` tracks the running set only; cancellation is a stop request
/// that settles when the active run unwinds.
#[test]
fn is_running_tracks_running_and_cancelled_sets() {
    let engine = engine_at(".");
    let id = created_id(&engine);
    assert!(!engine.is_running(&id));
    assert!(!engine.is_running("ses_nope"));
    engine.running.lock().unwrap().insert(id.clone());
    assert!(engine.is_running(&id));
    engine.cancelled.lock().unwrap().insert(id.clone());
    assert!(engine.is_running(&id));
    engine.cancelled.lock().unwrap().remove(&id);
    assert!(engine.is_running(&id));
    engine.running.lock().unwrap().remove(&id);
    assert!(!engine.is_running(&id));
}

/// Equivalent origin spellings (scp-like vs https, user/port, host
/// case, trailing `.git`/slash) normalize to one https URL; paths
/// keep their case, so a different repo path stays distinct.
#[test]
fn git_origin_normalization_collapses_equivalent_urls() {
    let expected = Some("https://github.com/Org/Repo".to_string());
    for origin in [
        "git@github.com:Org/Repo.git",
        "git@GitHub.COM:Org/Repo.git/",
        "https://github.com/Org/Repo",
        "https://github.com/Org/Repo.git/",
        "https://user@github.com/Org/Repo.git",
        "ssh://git@github.com/Org/Repo.git",
        "ssh://git@github.com:22/Org/Repo/",
        "  git@github.com:Org/Repo.git  ",
    ] {
        assert_eq!(normalize_git_origin(origin), expected, "origin={origin:?}");
    }
    assert_eq!(
        normalize_git_origin("git@github.com:Org/Other.git"),
        Some("https://github.com/Org/Other".to_string())
    );
    for origin in [
        "",
        "   ",
        "/tmp/local/repo",
        "../repo",
        "file:///tmp/repo",
        "https://github.com/",
        "https://github.com/.git",
        "git@github.com:",
    ] {
        assert_eq!(normalize_git_origin(origin), None, "origin={origin:?}");
    }
}

/// Only the server directory itself is `"global"`; any other
/// directory (even nested under it) gets a deterministic
/// `proj_<16 hex>` id, and a child inherits its parent's id.
#[test]
fn project_id_is_global_only_for_server_directory() {
    let root = move_temp_root("project-global");
    let server = root.join("server");
    let nested = server.join("nested");
    let other = root.join("other");
    for dir in [&server, &nested, &other] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let server_str = server.display().to_string();
    let nested_str = nested.display().to_string();
    let other_str = other.display().to_string();
    let engine = engine_at(&server_str);

    let at_server = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": server_str})),
            ..Default::default()
        })
        .unwrap();
    let server_id = at_server["projectID"].as_str().unwrap().to_string();
    assert_eq!(server_id, project_id_for_directory(&server_str, &server_str));
    assert_eq!(server_id.len(), 40);
    assert!(server_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    let elsewhere = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": other_str.clone()})),
            ..Default::default()
        })
        .unwrap();
    let elsewhere_id = elsewhere["projectID"].as_str().unwrap().to_string();
    assert_eq!(elsewhere_id.len(), 40);
    assert!(elsewhere_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(elsewhere_id, project_id_for_directory(&other_str, &server_str));

    // Nested under the server directory is still not the server dir.
    let nested_info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": nested_str})),
            ..Default::default()
        })
        .unwrap();
    assert_ne!(nested_info["projectID"], serde_json::json!("global"));

    let child = engine
        .create_session_with(CreateSessionInput {
            parent_id: Some(elsewhere["id"].as_str().unwrap().to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(child["projectID"], serde_json::json!(elsewhere_id));

    std::fs::remove_dir_all(&root).ok();
}

fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Two clones whose origins differ only in spelling share one
/// `proj_…` id (the sha256 prefix of the normalized origin); a
/// different origin path gets a different id. Skipped when git
/// is unavailable in the test environment.
#[test]
fn same_origin_clones_share_project_id() {
    if !git_available() {
        return;
    }
    let root = move_temp_root("project-origin");
    let server = root.join("server");
    let clone_a = root.join("clone-a");
    let clone_b = root.join("clone-b");
    for dir in [&server, &clone_a, &clone_b] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let server_str = server.display().to_string();
    let a_str = clone_a.display().to_string();
    let b_str = clone_b.display().to_string();
    for (dir, origin) in [(&clone_a, "git@GitHub.COM:Org/Repo.git"), (&clone_b, "https://github.com/Org/Repo")] {
        assert!(git_ok(dir, &["init", "-q"]), "git init {dir:?}");
        assert!(git_ok(dir, &["remote", "add", "origin", origin]), "git remote add {dir:?}");
    }
    let normalized = Some("https://github.com/Org/Repo".to_string());
    assert_eq!(git_origin_project_key(&a_str), normalized);
    assert_eq!(git_origin_project_key(&b_str), normalized);
    assert_eq!(project_key_for_directory(&a_str), project_key_for_directory(&b_str));

    let engine = engine_at(&server_str);
    let mut ids = Vec::new();
    for dir_str in [&a_str, &b_str] {
        let info = engine
            .create_session_with(CreateSessionInput {
                location: Some(serde_json::json!({"directory": dir_str})),
                ..Default::default()
            })
            .unwrap();
        ids.push(info["projectID"].as_str().unwrap().to_string());
    }
    let expected = crate::session::sha1_hex_text("git-remote:github.com/org/repo");
    assert_eq!(ids[0], expected);
    assert_eq!(ids[1], expected);

    assert!(git_ok(&clone_b, &["remote", "set-url", "origin", "https://github.com/Org/Other"]));
    assert_ne!(
        project_id_for_directory(&b_str, &server_str),
        expected,
        "different origin path must not share the project id"
    );

    std::fs::remove_dir_all(&root).ok();
}

/// Without an origin, a linked worktree and any subdirectory of
/// the main checkout key on the main checkout's canonical path,
/// so they share its project id. Skipped when git is unavailable.
#[test]
fn linked_worktree_shares_main_checkout_project_key() {
    if !git_available() {
        return;
    }
    let root = move_temp_root("project-worktree");
    let main = root.join("main");
    let subdir = main.join("subdir");
    let linked = root.join("linked");
    std::fs::create_dir_all(&subdir).unwrap();
    let main_str = main.display().to_string();
    let subdir_str = subdir.display().to_string();
    let linked_str = linked.display().to_string();
    let server_str = root.join("server").display().to_string();

    assert!(git_ok(&main, &["init", "-q"]), "git init");
    assert!(git_ok(&main, &["config", "user.email", "test@example.com"]));
    assert!(git_ok(&main, &["config", "user.name", "Test"]));
    std::fs::write(main.join("file.txt"), "x\n").unwrap();
    assert!(git_ok(&main, &["add", "file.txt"]));
    assert!(git_ok(&main, &["-c", "commit.gpgsign=false", "commit", "-qm", "init"]));
    assert!(git_ok(&main, &["worktree", "add", "-q", &linked_str]), "git worktree add");

    let main_canonical = canonical_or_self(&main);
    assert_eq!(git_main_checkout(&main_str), Some(main_canonical.clone()));
    assert_eq!(git_main_checkout(&linked_str), Some(main_canonical.clone()));
    assert_eq!(git_main_checkout(&subdir_str), Some(main_canonical.clone()));
    let main_key = main_canonical.display().to_string();
    assert_eq!(project_key_for_directory(&main_str), main_key);
    assert_eq!(project_key_for_directory(&linked_str), main_key);
    assert_eq!(project_key_for_directory(&subdir_str), main_key);
    assert_eq!(
        project_id_for_directory(&linked_str, &server_str),
        project_id_for_directory(&main_str, &server_str)
    );

    std::fs::remove_dir_all(&root).ok();
}

/// Upstream `FinishReason`: provider spellings collapse to canonical values;
/// `stop` with tool calls is `tool-calls`, and no finish falls back by calls.
#[test]
fn finish_reason_mapping_matches_upstream() {
    assert_eq!(canonical_finish_reason(Some("stop"), false), "stop");
    assert_eq!(canonical_finish_reason(Some("stop"), true), "tool-calls");
    assert_eq!(canonical_finish_reason(Some("end"), false), "stop");
    assert_eq!(canonical_finish_reason(Some("tool_calls"), false), "tool-calls");
    assert_eq!(canonical_finish_reason(Some("function_call"), false), "tool-calls");
    assert_eq!(canonical_finish_reason(Some("length"), true), "length");
    assert_eq!(canonical_finish_reason(Some("max_tokens"), false), "length");
    assert_eq!(canonical_finish_reason(Some("model_context_window_exceeded"), false), "length");
    assert_eq!(canonical_finish_reason(Some("content_filter"), false), "content-filter");
    assert_eq!(canonical_finish_reason(Some("sensitive"), false), "content-filter");
    assert_eq!(canonical_finish_reason(Some("network_error"), false), "error");
    assert_eq!(canonical_finish_reason(Some("something_new"), false), "unknown");
    assert_eq!(canonical_finish_reason(None, false), "stop");
    assert_eq!(canonical_finish_reason(None, true), "tool-calls");
}

/// OpenAI inclusive usage becomes upstream `TokenUsage.Info`: input minus
/// cached, visible output minus reasoning, and cache read/write counts.
#[test]
fn provider_usage_maps_openai_and_anthropic_shapes() {
    let openai = token_usage_from_provider(&serde_json::json!({
        "prompt_tokens": 10,
        "completion_tokens": 7,
        "total_tokens": 17,
        "prompt_tokens_details": {"cached_tokens": 2},
        "completion_tokens_details": {"reasoning_tokens": 3}
    }));
    assert_eq!(
        openai,
        serde_json::json!({
            "input": 8,
            "output": 4,
            "reasoning": 3,
            "cache": {"read": 2, "write": 0}
        })
    );

    // DeepSeek cache-hit spelling, reasoning already separate from output.
    let deepseek = token_usage_from_provider(&serde_json::json!({
        "prompt_tokens": 9,
        "completion_tokens": 4,
        "total_tokens": 16,
        "prompt_cache_hit_tokens": 5,
        "completion_tokens_details": {"reasoning_tokens": 1}
    }));
    assert_eq!(deepseek["input"], serde_json::json!(4));
    assert_eq!(deepseek["output"], serde_json::json!(3));
    assert_eq!(deepseek["cache"]["read"], serde_json::json!(5));

    // Anthropic `input_tokens` is already non-cached; cache fields stay separate.
    let anthropic = token_usage_from_provider(&serde_json::json!({
        "input_tokens": 4,
        "output_tokens": 6,
        "cache_read_input_tokens": 7,
        "cache_creation_input_tokens": 2,
        "output_tokens_details": {"thinking_tokens": 2}
    }));
    assert_eq!(
        anthropic,
        serde_json::json!({
            "input": 4,
            "output": 4,
            "reasoning": 2,
            "cache": {"read": 7, "write": 2}
        })
    );

    assert_eq!(
        token_usage_from_provider(&serde_json::json!(null)),
        serde_json::json!({
            "input": 0, "output": 0, "reasoning": 0,
            "cache": {"read": 0, "write": 0}
        })
    );
}

/// Indexed deltas merge per call, keep argument order, and assemble a name
/// split across chunks without duplicating a repeated cumulative value.
#[test]
fn split_tool_deltas_merge_indexes_and_fragments() {
    let mut calls: HashMap<usize, (String, String, String)> = HashMap::new();
    merge_tool_call_delta(&mut calls, 1, Some("call_b".into()), Some("wr".into()), "{\"path\":");
    merge_tool_call_delta(&mut calls, 0, Some("call_a".into()), Some("read".into()), "{\"filePath\":\"a\"}");
    merge_tool_call_delta(&mut calls, 1, Some("call_b".into()), Some("ite".into()), "\"b\"}");
    merge_tool_call_delta(&mut calls, 1, None, Some("write".into()), "");
    let ordered = ordered_tool_calls(&mut calls);
    assert_eq!(ordered.len(), 2);
    assert_eq!((ordered[0].id.as_str(), ordered[0].name.as_str()), ("call_a", "read"));
    assert_eq!((ordered[1].id.as_str(), ordered[1].name.as_str()), ("call_b", "write"));
    assert_eq!(ordered[1].args, "{\"path\":\"b\"}");
    assert!(calls.is_empty(), "ordered calls consume the accumulator");
}

#[test]
fn system_prompt_includes_described_reference_guidance() {
    let root = std::env::temp_dir().join(format!("opencode-rust-session-refs-{}-{}", std::process::id(), now_ms()));
    let docs = root.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(
        root.join("opencode.json"),
        serde_json::json!({
            "references": {
                "docs": {"path": "./docs", "description": "Use for docs"},
                "plain": {"path": "./plain"}
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("AGENTS.md"), "Base rules\n").unwrap();
    let prompt = super::system_prompt(&root.display().to_string());
    let _ = std::fs::remove_dir_all(&root);
    assert!(prompt.starts_with("Base rules"), "prompt: {prompt}");
    let expected = format!(
        "<available_references>\n  <reference>\n    <name>docs</name>\n    <path>{}</path>\n    <description>Use for docs</description>\n  </reference>\n</available_references>",
        docs.display()
    );
    assert!(prompt.contains(&expected), "prompt: {prompt}");
    assert!(!prompt.contains("<name>plain</name>"), "prompt: {prompt}");
}

#[derive(Clone)]
struct PluginLoopProvider {
    responses: Arc<Mutex<Vec<Vec<StreamEvent>>>>,
    requests: Arc<Mutex<Vec<(Vec<ChatMessage>, Vec<ToolDef>)>>>,
}

impl Provider for PluginLoopProvider {
    fn id(&self) -> &str {
        "mock"
    }

    fn stream_chat<'a>(
        &'a self,
        _model: &'a ModelInfo,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
        _session_id: &'a str,
        _trace_headers: &'a [(String, String)],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<BoxStream>> + Send + 'a>> {
        self.requests
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push((messages.to_vec(), tools.to_vec()));
        let mut responses = self.responses.lock().unwrap_or_else(|err| err.into_inner());
        let events = if responses.is_empty() {
            vec![
                StreamEvent::TextDelta("done".to_string()),
                StreamEvent::Done {
                    finish_reason: Some("stop".to_string()),
                },
            ]
        } else {
            responses.remove(0)
        };
        Box::pin(async move { Ok(Box::pin(futures_util::stream::iter(events.into_iter().map(Ok))) as BoxStream) })
    }
}

#[tokio::test]
async fn codemode_execute_runs_nested_builtin_tools_and_input_blocks() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let root = std::env::temp_dir().join(format!("opencode-rust-session-codemode-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("opencode.json"), r#"{"experimental":{"full_codemode":true}}"#).unwrap();
    let code = [
        "// @input: note <<'END'",
        "hello from input",
        "END",
        "const w = await tools.write({ path: \"out.txt\", content: inputs.note });",
        "const rd = await tools.read({ path: \"out.txt\" });",
        "const sh = await tools.shell({ command: \"echo shell-ok\" });",
        "return { w, hasRead: rd.includes(\"hello from input\"), shell: sh.output };",
    ]
    .join("\n");
    let provider = PluginLoopProvider {
        responses: Arc::new(Mutex::new(vec![vec![
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_exec".to_string()),
                name: Some("execute".to_string()),
                args_delta: serde_json::json!({"code": code}).to_string(),
            },
            StreamEvent::Done {
                finish_reason: Some("tool-calls".to_string()),
            },
        ]])),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock", "modelID": "mock", "providerID": "mock", "type": "chat", "name": "Mock",
        "settings": {}, "headers": {}, "capabilities": {}, "variants": []
    }))
    .unwrap();
    let registry = Arc::new(Registry {
        providers: vec![Arc::new(provider.clone())],
        infos: Vec::new(),
        models: std::sync::RwLock::new(vec![model]),
    });
    let engine = Arc::new(Engine::new(
        registry,
        EventBus::new(),
        Arc::new(Db::in_memory().unwrap()),
        root.display().to_string(),
    ));
    engine.attach_runtime(&engine, Arc::new(crate::job::JobStore::new()));
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            permissions: Some(serde_json::json!([{"action":"*","resource":"*","effect":"allow"}])),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    engine.run_prompt(&id, "run code".to_string()).await.expect("prompt loop");
    assert!(
        !engine.sessions.lock().unwrap().get(&id).unwrap().messages_loaded,
        "finished prompt must release the cached transcript"
    );
    assert_eq!(std::fs::read_to_string(root.join("out.txt")).unwrap(), "hello from input");
    let messages = engine.messages(&id);
    let tool = messages
        .iter()
        .flat_map(|message| message.get("content").and_then(Value::as_array).cloned().unwrap_or_default())
        .find(|part| part.get("name").and_then(Value::as_str) == Some("execute"))
        .expect("execute tool part");
    assert_eq!(tool.pointer("/state/status").and_then(Value::as_str), Some("completed"), "{tool}");
    let text = tool.pointer("/state/content/0/text").and_then(Value::as_str).unwrap_or("");
    assert!(text.contains("\"hasRead\":true"), "output: {text}");
    assert!(text.contains("shell-ok"), "output: {text}");
    let calls = tool
        .pointer("/state/metadata/toolCalls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let names: Vec<&str> = calls.iter().filter_map(|call| call.get("tool").and_then(Value::as_str)).collect();
    assert_eq!(names, vec!["write", "read", "shell"], "calls: {calls:?}");
    assert!(
        calls
            .iter()
            .all(|call| call.get("status").and_then(Value::as_str) == Some("completed"))
    );
    let first_request = provider.requests.lock().unwrap();
    let tools = &first_request[0].1;
    assert!(tools.iter().any(|tool| tool.name == "execute"), "execute offered: {tools:?}");
    let execute_def = tools.iter().find(|tool| tool.name == "execute").unwrap();
    assert_eq!(
        execute_def.freeform.as_ref().and_then(|f| f.get("field")).and_then(Value::as_str),
        Some("code")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn codemode_repl_persists_across_restart_scopes_inputs_and_resets_on_mode_change() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let root = std::env::temp_dir().join(format!("opencode-rust-session-repl-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("opencode.json"),
        r#"{"experimental":{"full_codemode":true,"codemode_repl":true,"codemode_agents":false}}"#,
    )
    .unwrap();
    let execute_response = |code: &str| {
        vec![
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_exec".to_string()),
                name: Some("execute".to_string()),
                args_delta: serde_json::json!({"code": code}).to_string(),
            },
            StreamEvent::Done {
                finish_reason: Some("tool-calls".to_string()),
            },
        ]
    };
    let done_response = || {
        vec![
            StreamEvent::TextDelta("done".to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ]
    };
    let code1 = [
        "// @input: note <<'END'",
        "hello",
        "END",
        "const x = inputs.note; const f = () => x + '!'; return { x, f: f() };",
    ]
    .join("\n");
    let responses = Arc::new(Mutex::new(vec![
        execute_response(&code1),
        done_response(),
        execute_response("return [x, f(), typeof inputs];"),
        done_response(),
        execute_response("return [x, f()];"),
        done_response(),
        execute_response("return [typeof x, typeof f];"),
        done_response(),
    ]));
    let provider = PluginLoopProvider {
        responses,
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock", "modelID": "mock", "providerID": "mock", "type": "chat", "name": "Mock",
        "settings": {}, "headers": {}, "capabilities": {}, "variants": []
    }))
    .unwrap();
    let db = Arc::new(Db::in_memory().unwrap());
    let make_engine = |provider: PluginLoopProvider, db: Arc<Db>| {
        let registry = Arc::new(Registry {
            providers: vec![Arc::new(provider)],
            infos: Vec::new(),
            models: std::sync::RwLock::new(vec![model.clone()]),
        });
        let engine = Arc::new(Engine::new(registry, EventBus::new(), db, root.display().to_string()));
        engine.attach_runtime(&engine, Arc::new(crate::job::JobStore::new()));
        engine
    };
    let last_execute_value = |engine: &Engine, id: &str| -> Value {
        let messages = engine.messages(id);
        let text = messages
            .iter()
            .rev()
            .flat_map(|message| message.get("content").and_then(Value::as_array).cloned().unwrap_or_default())
            .find(|part| part.get("name").and_then(Value::as_str) == Some("execute"))
            .and_then(|part| part.pointer("/state/content/0/text").and_then(Value::as_str).map(str::to_string))
            .expect("execute text");
        serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text))
    };

    let engine = make_engine(provider.clone(), Arc::clone(&db));
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            title: Some("REPL".to_string()),
            permissions: Some(serde_json::json!([{"action":"*","resource":"*","effect":"allow"}])),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    engine.run_prompt(&id, "one".to_string()).await.expect("prompt one");
    assert_eq!(last_execute_value(&engine, &id), serde_json::json!({"x": "hello", "f": "hello!"}));
    engine.run_prompt(&id, "two".to_string()).await.expect("prompt two");
    assert_eq!(
        last_execute_value(&engine, &id),
        serde_json::json!(["hello", "hello!", "undefined"]),
        "inputs does not leak into the next cell"
    );
    drop(engine);

    // Simulated process restart: warm interpreter gone, DB snapshot remains.
    crate::codemode::forget_repl_session(&id);
    let engine = make_engine(provider, Arc::clone(&db));
    assert!(engine.hydrate_session(&id));
    engine.run_prompt(&id, "three".to_string()).await.expect("prompt three");
    assert_eq!(
        last_execute_value(&engine, &id),
        serde_json::json!(["hello", "hello!"]),
        "bindings persist across restart"
    );

    // Mode change (codemode_agents flag) empties the REPL and emits the notice.
    std::fs::write(
        root.join("opencode.json"),
        r#"{"experimental":{"full_codemode":true,"codemode_repl":true,"codemode_agents":true}}"#,
    )
    .unwrap();
    engine.run_prompt(&id, "four".to_string()).await.expect("prompt four");
    assert_eq!(last_execute_value(&engine, &id), serde_json::json!(["undefined", "undefined"]));
    assert!(
        engine.messages(&id).iter().any(|message| {
            message.get("type").and_then(Value::as_str) == Some("synthetic")
                && message.pointer("/metadata/notice").and_then(Value::as_str) == Some("repl-reset")
        }),
        "missing empty-REPL notice: {:?}",
        engine.messages(&id)
    );
    crate::codemode::forget_repl_session(&id);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn plugin_tools_hooks_and_permissions_wire_into_prompt_loop() {
    let _ = tracing_subscriber::fmt().with_env_filter("warn").try_init();
    let root = std::env::temp_dir().join(format!("opencode-rust-session-plugin-loop-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(root.join("loop-plugin")).unwrap();
    std::fs::write(root.join("opencode.json"), r#"{"plugins":["./loop-plugin"]}"#).unwrap();
    std::fs::write(
        root.join("loop-plugin/index.js"),
        r#"
import { Plugin } from "@opencode/plugin";
export default Plugin.define({
  id: "loop-plugin",
  async setup(ctx) {
    await ctx.session.hook("prompt", (event) => {
      event.prompt.text += " [prompt-hook]";
    });
    await ctx.session.hook("context", (event) => {
      event.system.push({ type: "text", text: "CTX-HOOK" });
      if (event.tools.plugin_echo) event.tools.plugin_echo.description = "Hooked echo";
    });
    await ctx.permission.hook("evaluate", (event) => {
      if (event.action === "forbidden") {
        event.effect = "deny";
        event.message = "plugin denied this tool";
      }
    });
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "plugin_echo",
        description: "Echo",
        input: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
        execute: async (input, toolCtx) => "echo:" + input.value + ":" + toolCtx.sessionID,
      });
      editor.add({
        name: "blocked_tool",
        description: "Blocked",
        input: {},
        options: { permission: "forbidden" },
        execute: async () => "should not run",
      });
    });
    await ctx.tool.hook("execute.before", (event) => {
      if (event.tool === "plugin_echo" && event.input && event.input.value === "mutate") {
        event.input.value = "mutated";
      }
    });
  },
});
"#,
    )
    .unwrap();

    let provider = PluginLoopProvider {
        responses: Arc::new(Mutex::new(vec![vec![
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_echo".to_string()),
                name: Some("plugin_echo".to_string()),
                args_delta: r#"{"value":"mutate"}"#.to_string(),
            },
            StreamEvent::ToolCallDelta {
                index: 1,
                id: Some("call_blocked".to_string()),
                name: Some("blocked_tool".to_string()),
                args_delta: "{}".to_string(),
            },
            StreamEvent::Done {
                finish_reason: Some("tool-calls".to_string()),
            },
        ]])),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock",
        "modelID": "mock",
        "providerID": "mock",
        "type": "chat",
        "name": "Mock",
        "settings": {},
        "headers": {},
        "capabilities": {},
        "variants": []
    }))
    .unwrap();
    let registry = Arc::new(Registry {
        providers: vec![Arc::new(provider.clone())],
        infos: Vec::new(),
        models: std::sync::RwLock::new(vec![model]),
    });
    let engine = Engine::new(
        registry,
        EventBus::new(),
        Arc::new(Db::in_memory().unwrap()),
        root.display().to_string(),
    );
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            permissions: Some(serde_json::json!([{"action":"*","resource":"*","effect":"allow"}])),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();

    engine.run_prompt(&id, "hi".to_string()).await.expect("prompt loop");

    let requests = provider.requests.lock().unwrap_or_else(|err| err.into_inner());
    assert!(!requests.is_empty(), "provider was called");
    let (messages, tools) = &requests[0];
    assert_eq!(messages[0].role, "system", "messages: {messages:?}");
    assert!(
        messages[0]
            .content
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|content| content.ends_with("CTX-HOOK")),
        "context hook system part applied: {messages:?}"
    );
    let user_text = messages
        .iter()
        .find(|message| message.role == "user")
        .and_then(|message| message.content.as_ref())
        .and_then(Value::as_str)
        .unwrap_or("");
    assert_eq!(user_text, "hi [prompt-hook]");
    let echo_def = tools.iter().find(|tool| tool.name == "plugin_echo").expect("plugin tool offered");
    assert_eq!(echo_def.description, "Hooked echo");
    assert!(tools.iter().any(|tool| tool.name == "blocked_tool"));
    drop(requests);

    let messages = engine.messages(&id);
    let assistant = messages
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        .expect("assistant message");
    let parts = assistant.get("content").and_then(Value::as_array).unwrap();
    let echo_part = parts
        .iter()
        .find(|part| part.get("name").and_then(Value::as_str) == Some("plugin_echo"))
        .expect("echo tool part");
    assert_eq!(echo_part.pointer("/state/status").and_then(Value::as_str), Some("completed"));
    let echo_text = echo_part.pointer("/state/content/0/text").and_then(Value::as_str).unwrap_or("");
    assert_eq!(echo_text, format!("echo:mutated:{id}"));
    let blocked_part = parts
        .iter()
        .find(|part| part.get("name").and_then(Value::as_str) == Some("blocked_tool"))
        .expect("blocked tool part");
    assert_eq!(blocked_part.pointer("/state/status").and_then(Value::as_str), Some("error"));
    assert_eq!(
        blocked_part.pointer("/state/error/message").and_then(Value::as_str),
        Some("plugin denied this tool")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn side_threads_fork_hide_metadata_and_handoff_to_main() {
    let root = move_temp_root("side");
    let engine = engine_at(&root.display().to_string());
    let parent = engine
        .create_session_with(CreateSessionInput {
            title: Some("Main".to_string()),
            ..Default::default()
        })
        .expect("create parent");
    let parent_id = parent["id"].as_str().unwrap().to_string();
    engine
        .add_synthetic_full(None, &parent_id, "main context".to_string(), None, None)
        .unwrap();

    let thread = engine.create_side(&parent_id, "  How   does   it work? ").expect("create side");
    let thread_id = thread["id"].as_str().unwrap().to_string();
    assert_eq!(thread["title"], "How does it work?");
    assert_eq!(thread["fork"]["sessionID"], parent_id);
    assert_eq!(thread["fork"]["boundary"]["type"], "through");
    assert_eq!(thread["metadata"][side::METADATA_KEY], true);
    assert!(engine.is_side_session(&thread_id));
    assert_eq!(engine.side_parent(&thread_id).as_deref(), Some(parent_id.as_str()));

    let wire = crate::types::session_info_wire(&thread);
    assert!(wire.get("metadata").is_none(), "hidden side marker stripped: {wire}");
    let list = engine.list_sides(&parent_id).expect("list sides");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], thread_id);

    let messages = engine.messages(&thread_id);
    assert!(
        messages
            .iter()
            .any(|m| m.get("text").and_then(Value::as_str) == Some("main context"))
    );
    let notice = messages
        .iter()
        .find(|m| m.pointer("/metadata/notice").and_then(Value::as_str) == Some(side::NOTICE_KIND))
        .expect("side notice");
    assert_eq!(notice["description"], side::NOTICE_DESCRIPTION);
    assert_eq!(side::own_start(messages.iter()), messages.iter().position(|m| m == notice).unwrap());

    let question_created = now_ms() + 1;
    engine
        .db
        .insert_message(
            &thread_id,
            &serde_json::json!({
                "id": "msg_side_question",
                "sessionID": thread_id,
                "type": "user",
                "role": "user",
                "text": "Rename it to render",
                "time": {"created": question_created}
            }),
        )
        .unwrap();
    engine
        .execute_handoff_tool(&parent_id, &serde_json::json!({"message": "nope"}))
        .expect_err("handoff outside side thread fails");
    assert_eq!(
        engine.execute_handoff_tool(&thread_id, &serde_json::json!({"message": "Rename foo to render"})),
        Ok("Sent to the main agent. It reads the message once it finishes its current work.".to_string())
    );
    let main_messages = engine.messages(&parent_id);
    let handoff = main_messages
        .iter()
        .rev()
        .find(|m| m.pointer("/metadata/source").and_then(Value::as_str) == Some("btw"))
        .expect("handoff synthetic on main");
    assert_eq!(handoff["metadata"]["sideID"], thread_id);
    assert_eq!(handoff["description"], "/btw · Rename foo to render");
    let text = handoff["text"].as_str().unwrap();
    assert!(text.contains("<user-messages>\nRename it to render\n</user-messages>"), "{text}");
    assert!(text.contains("<handoff>\nRename foo to render\n</handoff>"), "{text}");
    assert!(!text.contains("main context"));

    let dest = move_temp_root("side-dest");
    engine.move_session(&parent_id, dest.display().to_string()).expect("move parent");
    let moved_side = engine.get(&thread_id).expect("side moved");
    assert_eq!(
        location_of(&engine, &thread_id),
        std::fs::canonicalize(&dest).unwrap().display().to_string()
    );
    assert_eq!(moved_side["projectID"], engine.get(&parent_id).unwrap()["projectID"]);

    assert_eq!(engine.delete(&parent_id).unwrap(), true);
    assert!(!engine.exists(&thread_id), "parent delete removes side thread");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&dest);
}

#[tokio::test]
async fn location_reload_cancels_pending_permission_and_continues_turn() {
    let root = std::env::temp_dir().join(format!("opencode-rust-session-reload-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    let responses = Arc::new(Mutex::new(vec![
        vec![
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_shell".to_string()),
                name: Some("bash".to_string()),
                args_delta: serde_json::json!({"command": "echo reload-marker"}).to_string(),
            },
            StreamEvent::Done {
                finish_reason: Some("tool-calls".to_string()),
            },
        ],
        vec![
            StreamEvent::TextDelta("continued".to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ],
    ]));
    let provider = PluginLoopProvider {
        responses,
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock", "modelID": "mock", "providerID": "mock", "type": "chat", "name": "Mock",
        "settings": {}, "headers": {}, "capabilities": {}, "variants": []
    }))
    .unwrap();
    let registry = Arc::new(Registry {
        providers: vec![Arc::new(provider.clone())],
        infos: Vec::new(),
        models: std::sync::RwLock::new(vec![model]),
    });
    let engine = Arc::new(Engine::new(
        registry,
        EventBus::new(),
        Arc::new(Db::in_memory().unwrap()),
        root.display().to_string(),
    ));
    engine.attach_runtime(&engine, Arc::new(crate::job::JobStore::new()));
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            permissions: Some(serde_json::json!([{"action": "shell", "resource": "*", "effect": "ask"}])),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    let run_engine = Arc::clone(&engine);
    let run_id = id.clone();
    let task = tokio::spawn(async move { run_engine.run_prompt(&run_id, "run it".to_string()).await });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pending = crate::routes_misc::lock_permission_requests()
            .iter()
            .any(|entry| entry.get("sessionID").and_then(Value::as_str) == Some(id.as_str()));
        if pending {
            break;
        }
        assert!(Instant::now() < deadline, "permission request was never published");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    engine.cancel_pending_interactions_for_directories(&[root.display().to_string()]);
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("prompt loop timed out after reload")
        .expect("prompt task panicked");
    assert!(result.is_ok(), "prompt run failed: {result:?}");

    let messages = engine.messages(&id);
    let tool_part = messages
        .iter()
        .flat_map(|message| message.get("content").and_then(Value::as_array).cloned().unwrap_or_default())
        .find(|part| part.get("name").and_then(Value::as_str) == Some("bash"))
        .expect("bash tool part");
    assert_eq!(tool_part.pointer("/state/status").and_then(Value::as_str), Some("error"));
    assert_eq!(
        tool_part.pointer("/state/error/type").and_then(Value::as_str),
        Some("tool.interrupted")
    );
    assert_eq!(
        tool_part.pointer("/state/error/message").and_then(Value::as_str),
        Some("Permission request cancelled because the location shut down.")
    );
    let notice = messages
        .iter()
        .find(|message| message.pointer("/metadata/notice").and_then(Value::as_str) == Some("reload"))
        .expect("reload continuation notice");
    assert_eq!(notice["description"], "Continuing after reload");
    assert_eq!(notice["text"], CONTINUE_AFTER_RELOAD);

    let requests = provider.requests.lock().unwrap_or_else(|err| err.into_inner());
    assert_eq!(requests.len(), 2, "loaded model request continues after reload");
    let second = &requests[1].0;
    assert!(second.iter().any(|message| message.role == "tool"
        && message.content.as_ref().is_some_and(|content| {
            content
                .to_string()
                .contains("Permission request cancelled because the location shut down.")
        })));
    assert!(second.iter().any(|message| {
        message
            .content
            .as_ref()
            .is_some_and(|content| content.to_string().contains(CONTINUE_AFTER_RELOAD))
    }));
    assert!(engine.list_inbox(&id).is_empty());
    drop(requests);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn location_reload_cancels_pending_question_and_continues_turn() {
    let root = std::env::temp_dir().join(format!("opencode-rust-session-reload-question-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    let responses = Arc::new(Mutex::new(vec![
        vec![
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_question".to_string()),
                name: Some("question".to_string()),
                args_delta: serde_json::json!({
                    "questions": [{
                        "question": "Pick one?",
                        "header": "Choice",
                        "options": [{"label": "Yes", "description": "Affirmative"}]
                    }]
                })
                .to_string(),
            },
            StreamEvent::Done {
                finish_reason: Some("tool-calls".to_string()),
            },
        ],
        vec![
            StreamEvent::TextDelta("continued after question".to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ],
    ]));
    let provider = PluginLoopProvider {
        responses,
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock", "modelID": "mock", "providerID": "mock", "type": "chat", "name": "Mock",
        "settings": {}, "headers": {}, "capabilities": {}, "variants": []
    }))
    .unwrap();
    let registry = Arc::new(Registry {
        providers: vec![Arc::new(provider.clone())],
        infos: Vec::new(),
        models: std::sync::RwLock::new(vec![model]),
    });
    let engine = Arc::new(Engine::new(
        registry,
        EventBus::new(),
        Arc::new(Db::in_memory().unwrap()),
        root.display().to_string(),
    ));
    engine.attach_runtime(&engine, Arc::new(crate::job::JobStore::new()));
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            permissions: Some(serde_json::json!([{"action": "question", "resource": "*", "effect": "allow"}])),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    let run_engine = Arc::clone(&engine);
    let run_id = id.clone();
    let task = tokio::spawn(async move { run_engine.run_prompt(&run_id, "ask me".to_string()).await });

    let deadline = Instant::now() + Duration::from_secs(5);
    let form_id = loop {
        let pending = crate::routes_misc::lock_forms()
            .iter()
            .find(|entry| {
                entry.get("sessionID").and_then(Value::as_str) == Some(id.as_str())
                    && entry.pointer("/state/status").and_then(Value::as_str) == Some("pending")
            })
            .and_then(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string));
        if let Some(form_id) = pending {
            break form_id;
        }
        assert!(Instant::now() < deadline, "question form was never published");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    engine.cancel_pending_interactions_for_directories(&[root.display().to_string()]);
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("prompt loop timed out after reload")
        .expect("prompt task panicked");
    assert!(result.is_ok(), "prompt run failed: {result:?}");

    let form = crate::routes_misc::find_owned_form(&id, &form_id).expect("form retained");
    assert_eq!(form.pointer("/state/status").and_then(Value::as_str), Some("cancelled"));
    assert!(
        form.pointer("/state/message").is_none(),
        "reload must not leak a shutdown message into form state: {form}"
    );
    let messages = engine.messages(&id);
    let tool_part = messages
        .iter()
        .flat_map(|message| message.get("content").and_then(Value::as_array).cloned().unwrap_or_default())
        .find(|part| part.get("name").and_then(Value::as_str) == Some("question"))
        .expect("question tool part");
    assert_eq!(tool_part.pointer("/state/status").and_then(Value::as_str), Some("error"));
    assert_eq!(
        tool_part.pointer("/state/error/type").and_then(Value::as_str),
        Some("tool.interrupted")
    );
    assert_eq!(
        tool_part.pointer("/state/error/message").and_then(Value::as_str),
        Some("Interaction cancelled because the location shut down")
    );
    assert!(
        messages
            .iter()
            .any(|message| message.pointer("/metadata/notice").and_then(Value::as_str) == Some("reload")),
        "reload continuation notice missing"
    );
    let requests = provider.requests.lock().unwrap_or_else(|err| err.into_inner());
    assert_eq!(requests.len(), 2, "question turn should continue after reload");
    drop(requests);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn empty_tool_calls_finish_triggers_empty_response_continuation() {
    let root = std::env::temp_dir().join(format!("opencode-rust-session-empty-toolcalls-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    let responses = Arc::new(Mutex::new(vec![
        vec![StreamEvent::Done {
            finish_reason: Some("tool-calls".to_string()),
        }],
        vec![
            StreamEvent::TextDelta("visible reply".to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ],
    ]));
    let provider = PluginLoopProvider {
        responses,
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock", "modelID": "mock", "providerID": "mock", "type": "chat", "name": "Mock",
        "settings": {}, "headers": {}, "capabilities": {}, "variants": []
    }))
    .unwrap();
    let registry = Arc::new(Registry {
        providers: vec![Arc::new(provider.clone())],
        infos: Vec::new(),
        models: std::sync::RwLock::new(vec![model]),
    });
    let engine = Arc::new(Engine::new(
        registry,
        EventBus::new(),
        Arc::new(Db::in_memory().unwrap()),
        root.display().to_string(),
    ));
    engine.attach_runtime(&engine, Arc::new(crate::job::JobStore::new()));
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();
    let result = engine.run_prompt(&id, "say something".to_string()).await;
    assert!(result.is_ok(), "prompt run failed: {result:?}");
    let requests = provider.requests.lock().unwrap_or_else(|err| err.into_inner());
    assert_eq!(requests.len(), 2, "empty tool-calls finish must continue once");
    assert!(requests[1].0.iter().any(|message| {
        message
            .content
            .as_ref()
            .is_some_and(|content| content.to_string().contains(EMPTY_RESPONSE_CONTINUATION))
    }));
    drop(requests);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn tool_updates_session_records_marker_and_replays_baseline() {
    let root = std::env::temp_dir().join(format!("opencode-rust-session-tool-updates-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("opencode.json"), r#"{"experimental":{"tool_updates":true}}"#).unwrap();
    let provider = PluginLoopProvider {
        responses: Arc::new(Mutex::new(Vec::new())),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let model: ModelInfo = serde_json::from_value(serde_json::json!({
        "id": "mock", "modelID": "mock", "providerID": "mock", "type": "chat", "name": "Mock",
        "settings": {"compatibility": {"supportsToolUpdates": ["add", "remove", "replace"]}},
        "headers": {}, "capabilities": {}, "variants": []
    }))
    .unwrap();
    let registry = Arc::new(Registry {
        providers: vec![Arc::new(provider.clone())],
        infos: Vec::new(),
        models: std::sync::RwLock::new(vec![model]),
    });
    let db = Arc::new(Db::in_memory().unwrap());
    let engine = Arc::new(Engine::new(registry, EventBus::new(), Arc::clone(&db), root.display().to_string()));
    engine.attach_runtime(&engine, Arc::new(crate::job::JobStore::new()));
    let info = engine
        .create_session_with(CreateSessionInput {
            location: Some(serde_json::json!({"directory": root.display().to_string()})),
            model: Some(serde_json::json!({"providerID": "mock", "id": "mock"})),
            permissions: Some(serde_json::json!([{"action":"*","resource":"*","effect":"allow"}])),
            ..Default::default()
        })
        .unwrap();
    let id = info["id"].as_str().unwrap().to_string();

    engine.run_prompt(&id, "first".to_string()).await.expect("first prompt");
    let (stored_model, epoch_start, baseline_json, changes_json) =
        db.load_tool_state(&id).expect("load tool state").expect("tool state persisted");
    assert_eq!(stored_model, "mock/mock");
    assert_eq!(changes_json, "[]");
    let baseline: Vec<Value> = serde_json::from_str(&baseline_json).expect("baseline JSON");
    let first_tools = provider.requests.lock().unwrap()[0].1.clone();
    let mut entries: Vec<Value> = Vec::new();
    let mut removed_tool: Option<ToolDef> = None;
    for tool in &first_tools {
        if tool.name == "question" && removed_tool.is_none() {
            removed_tool = Some(tool.clone());
            continue;
        }
        let encoded = serde_json::to_string(&serde_json::to_value(tool).expect("tool value")).expect("serialize tool");
        let hash = crate::storage::sha256_hex(encoded.as_bytes());
        entries.push(serde_json::json!([tool.name, hash]));
    }
    let removed_tool = removed_tool.expect("question tool offered");
    assert_eq!(entries.len() + 1, baseline.len(), "baseline tracked every offered tool");
    db.save_tool_state(&id, &stored_model, epoch_start, &Value::Array(entries).to_string(), "[]", &[])
        .expect("rewrite baseline without list");

    engine.run_prompt(&id, "second".to_string()).await.expect("second prompt");
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "second prompt issued a request");
        let (messages, tools) = &requests[1];
        assert!(
            tools.iter().all(|tool| tool.name != "question"),
            "requested tools replay the recorded baseline: {tools:?}"
        );
        let marker = messages
            .iter()
            .find_map(|message| crate::providers::tool_updates::parse_marker(message).map(|changes| (message.clone(), changes)))
            .expect("tool update marker injected");
        assert!(marker.0.content.is_some());
        assert_eq!(marker.1.add.len(), 1, "marker adds the new tool");
        assert_eq!(marker.1.add[0].name, removed_tool.name);
        assert!(marker.1.remove.is_empty());
    }
    let (_, _, _, changes_json) = db.load_tool_state(&id).expect("load state").expect("state kept");
    let changes: Value = serde_json::from_str(&changes_json).expect("changes JSON");
    assert_eq!(changes.as_array().map(Vec::len), Some(1), "one change recorded: {changes}");
    assert_eq!(changes[0]["add"][0][0], json!("question"));

    engine.run_prompt(&id, "third".to_string()).await.expect("third prompt");
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let (messages, tools) = &requests[2];
        assert!(tools.iter().all(|tool| tool.name != "question"));
        let marker = messages
            .iter()
            .find_map(crate::providers::tool_updates::parse_marker)
            .expect("recorded marker replayed");
        assert_eq!(marker.add.len(), 1);
        assert_eq!(marker.add[0].name, "question");
    }
    let _ = std::fs::remove_dir_all(&root);
}

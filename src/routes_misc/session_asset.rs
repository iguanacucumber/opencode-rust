use super::*;
use std::collections::HashSet;

struct AssetListQuery {
    types: Option<HashSet<String>>,
    desc: bool,
    counts: bool,
    source: Option<String>,
    message_id: Option<String>,
    distinct: bool,
    limit: usize,
    cursor: Option<(i64, i64)>,
}

fn invalid_query(field: &str, message: impl Into<String>) -> axum::response::Response {
    err_status(
        StatusCode::BAD_REQUEST,
        crate::types::err_body(
            "InvalidRequestError",
            &message.into(),
            vec![("kind", json!("Query")), ("field", json!(field))],
        ),
    )
}

fn query_single_value(pairs: &[(String, String)], key: &str) -> Result<Option<String>, axum::response::Response> {
    let values = crate::query_vals(pairs, key);
    if values.len() > 1 {
        return Err(invalid_query(key, format!("duplicate query parameter: {key}")));
    }
    Ok(values.into_iter().next())
}

fn boolean_query(pairs: &[(String, String)], key: &str) -> Result<bool, axum::response::Response> {
    match query_single_value(pairs, key)? {
        None => Ok(false),
        Some(value) if value == "true" => Ok(true),
        Some(value) if value == "false" => Ok(false),
        Some(value) => Err(invalid_query(key, format!("invalid {key}: {value:?}"))),
    }
}

fn parse_asset_query(pairs: &[(String, String)]) -> Result<AssetListQuery, axum::response::Response> {
    let mut types: Option<HashSet<String>> = None;
    for value in crate::query_vals(pairs, "type") {
        if !matches!(value.as_str(), "image" | "video" | "audio" | "document") {
            return Err(invalid_query("type", format!("unexpected session asset type: {value:?}")));
        }
        types.get_or_insert_with(HashSet::new).insert(value);
    }
    let desc = match query_single_value(pairs, "order")? {
        None => false,
        Some(value) if value == "asc" => false,
        Some(value) if value == "desc" => true,
        Some(value) => return Err(invalid_query("order", format!("invalid order: {value:?}"))),
    };
    let source = query_single_value(pairs, "source")?;
    if let Some(source) = &source
        && !matches!(source.as_str(), "user" | "tool" | "generated" | "reply" | "written")
    {
        return Err(invalid_query("source", format!("invalid source: {source:?}")));
    }
    let message_id = query_single_value(pairs, "messageID")?;
    if let Some(message_id) = &message_id
        && !message_id.starts_with("msg_")
    {
        return Err(invalid_query("messageID", format!("invalid messageID: {message_id:?}")));
    }
    let limit = match query_single_value(pairs, "limit")? {
        None => 100,
        Some(value) => match value.parse::<u64>() {
            Ok(parsed) if parsed > 0 && parsed <= i64::MAX as u64 => parsed as usize,
            _ => return Err(invalid_query("limit", format!("invalid limit: {value:?}"))),
        },
    };
    let cursor = match query_single_value(pairs, "cursor")? {
        None => None,
        Some(value) => {
            let valid = !value.is_empty() && value.chars().all(|c| c.is_ascii_digit() || c == '.') && value.matches('.').count() == 1;
            let parsed = if valid {
                let (seq, position) = value.split_once('.').unwrap_or(("", ""));
                if seq.is_empty() || position.is_empty() {
                    None
                } else {
                    seq.parse::<i64>().ok().zip(position.parse::<i64>().ok())
                }
            } else {
                None
            };
            match parsed {
                Some(pair) => Some(pair),
                None => return Err(invalid_query("cursor", "Invalid cursor")),
            }
        }
    };
    Ok(AssetListQuery {
        types,
        desc,
        counts: boolean_query(pairs, "counts")?,
        source,
        message_id,
        distinct: boolean_query(pairs, "distinct")?,
        limit,
        cursor,
    })
}

pub(crate) async fn session_asset_list(
    State(s): State<crate::AppState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> impl IntoResponse {
    let pairs = crate::parse_raw_query(raw.as_deref().unwrap_or(""));
    let query = match parse_asset_query(&pairs) {
        Ok(query) => query,
        Err(response) => return response,
    };
    if !crate::config::feature_flag_enabled(&s.directory, "session_asset") {
        return err_status(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::types::err_body(
                "ServiceUnavailableError",
                "Session assets are off. Turn on the session_asset flag.",
                vec![("service", json!("session_asset"))],
            ),
        );
    }
    match s.engine.db.session_asset_context(&id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return err_status(
                StatusCode::NOT_FOUND,
                crate::types::not_found("SessionNotFoundError", "sessionID", &id),
            );
        }
        Err(error) => {
            return err_status(StatusCode::INTERNAL_SERVER_ERROR, crate::types::db_error_body(&error.to_string()));
        }
    }
    if let Err(error) = crate::session_asset::follow_and_sync_session_assets(&s.engine, &id) {
        return err_status(StatusCode::INTERNAL_SERVER_ERROR, crate::types::db_error_body(&error.to_string()));
    }
    let mut rows = match crate::session_asset::visible_session_assets(&s.engine, &id) {
        Ok(rows) => rows,
        Err(error) => {
            return err_status(StatusCode::INTERNAL_SERVER_ERROR, crate::types::db_error_body(&error.to_string()));
        }
    };
    if let Some(source) = &query.source {
        rows.retain(|row| &row.source == source);
    }
    if let Some(message_id) = &query.message_id {
        rows.retain(|row| &row.message_id == message_id);
    }
    if query.distinct {
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.key.clone()));
    }
    let counts = query.counts.then(|| {
        let count = |kind: &str| rows.iter().filter(|row| row.kind == kind).count();
        json!({
            "image": count("image"),
            "video": count("video"),
            "audio": count("audio"),
            "document": count("document"),
        })
    });
    if let Some(types) = &query.types {
        rows.retain(|row| types.contains(&row.kind));
    }
    if query.desc {
        rows.reverse();
    }
    let start = match query.cursor {
        None => Some(0),
        Some((cursor_seq, cursor_position)) => rows.iter().position(|row| {
            if row.seq != cursor_seq {
                if query.desc { row.seq < cursor_seq } else { row.seq > cursor_seq }
            } else if row.position != cursor_position {
                if query.desc {
                    row.position < cursor_position
                } else {
                    row.position > cursor_position
                }
            } else {
                false
            }
        }),
    };
    let page: Vec<_> = match start {
        Some(index) => rows.iter().skip(index).take(query.limit).collect(),
        None => Vec::new(),
    };
    let more = start.is_some_and(|index| index + page.len() < rows.len());
    let next_cursor = more
        .then(|| page.last().map(|row| format!("{}.{}", row.seq, row.position)))
        .flatten();
    let data: Vec<Value> = page.iter().map(|row| crate::session_asset::asset_info(row)).collect();
    let cursor = match next_cursor {
        Some(next) => json!({"next": next}),
        None => json!({}),
    };
    let mut response = serde_json::Map::new();
    response.insert("data".into(), Value::Array(data));
    response.insert("cursor".into(), cursor);
    if let Some(counts) = counts {
        response.insert("counts".into(), counts);
    }
    Json(Value::Object(response)).into_response()
}

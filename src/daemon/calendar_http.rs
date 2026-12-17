//! Calendar frame handlers and camel/snake JSON routes.

use super::*;

pub(super) fn calendar_frame(
    shared: &Shared,
    from: &str,
    to: &str,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let conn = lock_db(&shared.db).map_err(proto_fail)?;
    let entries = calendar::month(&conn, from, to).map_err(proto_fail)?;
    Ok(keel_wire::Response::Calendar(
        entries.into_iter().map(calendar_snap).collect(),
    ))
}

fn calendar_snap(entry: calendar::CalendarEntry) -> keel_wire::CalendarEntry {
    keel_wire::CalendarEntry {
        id: entry.id,
        kind: entry.kind,
        title: entry.title,
        body: entry.body,
        date: entry.date,
        start_min: entry.start_min,
        end_min: entry.end_min,
        done: entry.done,
        meta: entry.meta,
        links: entry
            .links
            .into_iter()
            .map(|link| keel_wire::CalendarLink {
                item_id: link.item_id,
                title: link.title,
                state: link.state,
                pr_url: link.pr_url,
            })
            .collect(),
    }
}

fn calendar_draft(draft: &keel_wire::CalendarDraft) -> calendar::CalendarDraft {
    calendar::CalendarDraft {
        id: draft.id.clone(),
        kind: draft.kind.clone(),
        title: draft.title.clone(),
        body: draft.body.clone(),
        date: draft.date.clone(),
        start_min: draft.start_min,
        end_min: draft.end_min,
        done: draft.done,
        meta: if draft.meta.is_empty() {
            "{}".into()
        } else {
            draft.meta.clone()
        },
    }
}

pub(super) fn act_calendar_add(shared: &Arc<Shared>, draft: &keel_wire::CalendarDraft) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    let id = calendar::add(&mut conn, &calendar_draft(draft))?;
    Ok(ActDone {
        id,
        state: "calendar".into(),
        detail: "added".into(),
    })
}

pub(super) fn act_calendar_update(
    shared: &Arc<Shared>,
    id: &str,
    draft: &keel_wire::CalendarDraft,
) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::update(&mut conn, id, &calendar_draft(draft))?;
    Ok(ActDone {
        id: id.to_string(),
        state: "calendar".into(),
        detail: "updated".into(),
    })
}

pub(super) fn act_calendar_delete(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::delete(&mut conn, id)?;
    Ok(ActDone {
        id: id.to_string(),
        state: "calendar".into(),
        detail: "deleted".into(),
    })
}

pub(super) fn act_calendar_done(shared: &Arc<Shared>, id: &str, done: bool) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::set_done(&mut conn, id, done)?;
    Ok(ActDone {
        id: id.to_string(),
        state: "calendar".into(),
        detail: if done { "done".into() } else { "open".into() },
    })
}

pub(super) fn act_calendar_link(shared: &Arc<Shared>, entry_id: &str, item_id: &str) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::link(&mut conn, entry_id, item_id)?;
    Ok(ActDone {
        id: entry_id.to_string(),
        state: "calendar".into(),
        detail: "linked".into(),
    })
}

pub(super) fn act_calendar_unlink(shared: &Arc<Shared>, entry_id: &str, item_id: &str) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::unlink(&mut conn, entry_id, item_id)?;
    Ok(ActDone {
        id: entry_id.to_string(),
        state: "calendar".into(),
        detail: "unlinked".into(),
    })
}

fn calendar_path(path: &str) -> Option<(&str, Option<&str>)> {
    let rest = path.strip_prefix("/v1/calendar/")?;
    let mut parts = rest.split('/');
    let id = parts.next().filter(|id| !id.is_empty())?;
    let action = parts.next();
    if parts.next().is_some() {
        return None;
    }
    Some((id, action))
}

fn json_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|err| Error::Invalid(format!("json: {err}")))
}

pub(super) fn calendar_list_response(shared: &Shared, query: &[(String, String)]) -> Response {
    let today = calendar::today();
    let from = match http::query(query, "from") {
        Some(value) => value.to_string(),
        None => format!("{:04}-{:02}-01", today.year, today.month),
    };
    let to = match http::query(query, "to") {
        Some(value) => value.to_string(),
        None => format!(
            "{:04}-{:02}-{:02}",
            today.year,
            today.month,
            calendar::days_in_month(today.year, today.month)
        ),
    };
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::month(&conn, &from, &to).and_then(|entries| {
        serde_json::to_value(entries).map_err(|err| Error::Invalid(format!("json: {err}")))
    }) {
        Ok(value) => Response::json(200, value),
        Err(err) => fail(err),
    }
}

pub(super) fn calendar_get_response(shared: &Shared, path: &str) -> Response {
    let Some((id, action)) = calendar_path(path) else {
        return missing(path);
    };
    if action.is_some() || !render::safe_id(id) {
        return missing(path);
    }
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::get(&conn, id).and_then(|entry| {
        serde_json::to_value(entry).map_err(|err| Error::Invalid(format!("json: {err}")))
    }) {
        Ok(value) => Response::json(200, value),
        Err(err) => fail(err),
    }
}

pub(super) fn calendar_add_response(shared: &Shared, body: &[u8]) -> Response {
    let draft: calendar::CalendarDraft = match json_body(body) {
        Ok(draft) => draft,
        Err(err) => return fail(err),
    };
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::add(&mut conn, &draft) {
        Ok(id) => Response::json(201, json!({ "id": id })),
        Err(err) => fail(err),
    }
}

pub(super) fn calendar_delete_response(shared: &Shared, path: &str) -> Response {
    let Some((id, action)) = calendar_path(path) else {
        return missing(path);
    };
    if action.is_some() || !render::safe_id(id) {
        return missing(path);
    }
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::delete(&mut conn, id) {
        Ok(()) => Response::json(200, json!({ "id": id })),
        Err(err) => fail(err),
    }
}

pub(super) fn calendar_action_response(shared: &Shared, path: &str, body: &[u8]) -> Response {
    let Some((id, action)) = calendar_path(path) else {
        return missing(path);
    };
    if !render::safe_id(id) {
        return missing(path);
    }
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match action {
        None => {
            let draft: calendar::CalendarDraft = match json_body(body) {
                Ok(draft) => draft,
                Err(err) => return fail(err),
            };
            match calendar::update(&mut conn, id, &draft) {
                Ok(()) => Response::json(200, json!({ "id": id })),
                Err(err) => fail(err),
            }
        }
        Some("done") => {
            let value: Value = match json_body(body) {
                Ok(value) => value,
                Err(err) => return fail(err),
            };
            let Some(done) = value.get("done").and_then(Value::as_bool) else {
                return fail(Error::Invalid("done must be a boolean".into()));
            };
            match calendar::set_done(&mut conn, id, done) {
                Ok(()) => Response::json(200, json!({ "id": id, "done": done })),
                Err(err) => fail(err),
            }
        }
        Some(action @ ("link" | "unlink")) => {
            let value: Value = match json_body(body) {
                Ok(value) => value,
                Err(err) => return fail(err),
            };
            let Some(item_id) = value.get("item_id").and_then(Value::as_str) else {
                return fail(Error::Invalid("item_id is required".into()));
            };
            if !render::safe_id(item_id) {
                return fail(Error::Invalid("item_id is not usable".into()));
            }
            let result = if action == "link" {
                calendar::link(&mut conn, id, item_id)
            } else {
                calendar::unlink(&mut conn, id, item_id)
            };
            match result {
                Ok(()) => Response::json(200, json!({ "id": id, "item_id": item_id })),
                Err(err) => fail(err),
            }
        }
        Some(_) => missing(path),
    }
}

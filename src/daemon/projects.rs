//! Projects on the daemon: tagging cards from the project files, and the
//! `/v1/projects` reads. The files are read again on each call.

use super::*;
use crate::project::{self, CardFacts, Loaded, QUICK};

const AUTO: &str = "daemon";

fn loaded(shared: &Shared) -> Loaded {
    project::load_all(&shared.config.config_dir)
}

/// The tag for a new card that named none: the one matching project, then the
/// profile default. `None` leaves the card for a later match once it has a repo.
pub(super) fn initial_project(shared: &Shared, raw: &RawIntake) -> Option<String> {
    let projects = loaded(shared).projects;
    project::classify(
        &projects,
        &CardFacts {
            kind: &raw.kind,
            repo: raw.repo.as_deref().and_then(|path| path.to_str()),
            title: &raw.title,
            body: &raw.body,
        },
    )
    .or_else(|| shared.config.project.clone())
}

struct Untagged {
    id: String,
    kind: String,
    repo: Option<String>,
    title: String,
    body: String,
}

fn untagged(conn: &Connection, id: Option<&str>) -> Result<Vec<Untagged>> {
    let sql = "SELECT id, kind, repo, title, body FROM items
               WHERE project IS NULL AND state != 'dropped' AND (?1 IS NULL OR id = ?1)";
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![id], |row| {
            Ok(Untagged {
                id: row.get(0)?,
                kind: row.get(1)?,
                repo: row.get(2)?,
                title: row.get(3)?,
                body: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn tag_rows(shared: &Shared, id: Option<&str>) -> Result<usize> {
    let rows = {
        let conn = lock_db(&shared.db)?;
        untagged(&conn, id)?
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let projects = loaded(shared).projects;
    if projects.is_empty() {
        return Ok(0);
    }
    let mut tagged = 0;
    for row in rows {
        let Some(name) = project::classify(
            &projects,
            &CardFacts {
                kind: &row.kind,
                repo: row.repo.as_deref(),
                title: &row.title,
                body: &row.body,
            },
        ) else {
            continue;
        };
        let mut conn = lock_db(&shared.db)?;
        if state::set_project(&mut conn, &row.id, &name, AUTO, true)? {
            tagged += 1;
        }
    }
    Ok(tagged)
}

/// Before a card page is written: an untagged card that now matches one project gets its tag.
pub(super) fn auto_tag(shared: &Shared, id: &str) {
    if let Err(err) = tag_rows(shared, Some(id)) {
        eprintln!("keel: project tag for {id}: {err}");
    }
}

/// At start: every untagged card that matches a project gets its tag.
pub(super) fn tag_untagged(shared: &Shared) {
    match tag_rows(shared, None) {
        Ok(0) => {}
        Ok(count) => eprintln!("keel: tagged {count} cards from project files"),
        Err(err) => eprintln!("keel: project tagging: {err}"),
    }
}

/// One card in a project listing.
fn card_rows(conn: &Connection, name: &str) -> Result<Vec<Value>> {
    let quick = name == QUICK;
    let mut stmt = conn.prepare(
        "SELECT id, title, kind,
                CASE WHEN state = 'merged' AND pr_state = 'merged' THEN 'remote_merged'
                     WHEN state = 'merged' AND pr_state = 'closed' THEN 'pr_closed'
                     WHEN state = 'merged' AND pr_state = 'open' THEN 'pr_open'
                     ELSE state END,
                updated_at, pr_url, repo
         FROM items
         WHERE state != 'dropped'
           AND ((?2 AND (project IS NULL OR project = '' OR project = ?3)) OR (NOT ?2 AND project = ?1))
         ORDER BY updated_at DESC",
    )?;
    let rows = stmt
        .query_map(params![name, quick, QUICK], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "title": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?,
                "state": row.get::<_, String>(3)?,
                "updated_at": row.get::<_, String>(4)?,
                "pr_url": row.get::<_, Option<String>>(5)?,
                "repo": row.get::<_, Option<String>>(6)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn is_open(state: &str) -> bool {
    !matches!(state, "done" | "merged" | "remote_merged" | "pr_open" | "pr_closed")
}

fn counts(cards: &[Value]) -> Value {
    let state = |card: &Value| card["state"].as_str().unwrap_or("").to_string();
    let open = cards.iter().filter(|card| is_open(&state(card))).count();
    let pr_open = cards.iter().filter(|card| state(card) == "pr_open").count();
    let shipped = cards
        .iter()
        .filter(|card| matches!(state(card).as_str(), "done" | "merged" | "remote_merged"))
        .count();
    json!({ "open": open, "pr_open": pr_open, "shipped": shipped, "total": cards.len() })
}

fn quick_json() -> Value {
    json!({
        "name": QUICK,
        "title": "Quick tasks",
        "description": "Ops asks and small tasks: cards no project file claims.",
        "components": [],
        "builtin": true,
    })
}

/// `GET /v1/projects`: every project file, `quick`, and tags with no file.
pub(super) fn list_response(shared: &Shared) -> Response {
    let loaded = loaded(shared);
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    let mut out = Vec::new();
    for known in &loaded.projects {
        let cards = match card_rows(&conn, &known.name) {
            Ok(cards) => cards,
            Err(err) => return fail(err),
        };
        out.push(json!({
            "name": known.name,
            "title": known.title,
            "components": known.components.len(),
            "counts": counts(&cards),
            "file": true,
        }));
    }
    let tags: Vec<String> = match conn
        .prepare(
            "SELECT DISTINCT project FROM items
             WHERE project IS NOT NULL AND project != '' AND project != ?1 AND state != 'dropped'
             ORDER BY project",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![QUICK], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        }) {
        Ok(tags) => tags,
        Err(err) => return fail(err.into()),
    };
    for tag in tags {
        if loaded.get(&tag).is_some() {
            continue;
        }
        let cards = match card_rows(&conn, &tag) {
            Ok(cards) => cards,
            Err(err) => return fail(err),
        };
        out.push(json!({
            "name": tag,
            "title": tag,
            "components": 0,
            "counts": counts(&cards),
            "file": false,
        }));
    }
    let quick = match card_rows(&conn, QUICK) {
        Ok(cards) => cards,
        Err(err) => return fail(err),
    };
    out.push(json!({
        "name": QUICK,
        "title": "Quick tasks",
        "components": 0,
        "counts": counts(&quick),
        "file": false,
        "builtin": true,
    }));
    let errors: Vec<Value> = loaded
        .errors
        .iter()
        .map(|(path, err)| json!({ "file": path.display().to_string(), "error": err }))
        .collect();
    Response::json(200, json!({ "projects": out, "errors": errors }))
}

/// `GET /v1/projects/<name>`: the file, its counts, and its cards newest first.
pub(super) fn show_response(shared: &Shared, path: &str) -> Response {
    let name = &path["/v1/projects/".len()..];
    let name = match state::normalize_project(name) {
        Ok(Some(name)) if !name.contains('/') => name,
        _ => return missing(name),
    };
    let loaded = loaded(shared);
    let mut doc = match loaded.get(&name) {
        Some(known) => project::project_json(known),
        None if name == QUICK => quick_json(),
        None => json!({ "name": name, "title": name, "components": [], "file": null }),
    };
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    let cards = match card_rows(&conn, &name) {
        Ok(cards) => cards,
        Err(err) => return fail(err),
    };
    if cards.is_empty() && loaded.get(&name).is_none() && name != QUICK {
        return missing(&name);
    }
    doc["counts"] = counts(&cards);
    doc["cards"] = Value::Array(cards);
    Response::json(200, doc)
}

/// `POST /v1/items/<id>/project {"project": "name"}`. A person's move or clear.
pub(super) fn set_response(shared: &Arc<Shared>, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let tag = match json_object(&req.body).and_then(|obj| required_string(&obj, "project")) {
        Ok(tag) => tag,
        Err(err) => return fail(err),
    };
    let changed = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::set_project(&mut conn, id, &tag, "human", false) {
            Ok(changed) => changed,
            Err(err) => return fail(err),
        }
    };
    let _ = publish_card(shared, id);
    let shown = match state::normalize_project(&tag) {
        Ok(Some(name)) => name,
        _ => "cleared".into(),
    };
    let detail = if changed {
        format!("project {shown}")
    } else {
        format!("project already {shown}")
    };
    Response::json(200, json!({ "id": id, "state": "project", "detail": detail }))
}

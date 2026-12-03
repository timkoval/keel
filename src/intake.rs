//! Timed intake. Keel does not know Teams, Slack, or mail.
//! A config block names a skill and an interval. The skill files items.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::config::{Config, IntakeSource};
use crate::db::{Error, Result};
use crate::herdr;

const SKILL_TEAMS: &str = include_str!("../plugin/skills/teams-intake/SKILL.md");

pub(crate) fn bundled_skill(name: &str) -> Option<&'static str> {
    match name {
        "keel:teams-intake" => Some(SKILL_TEAMS),
        _ => None,
    }
}

pub(crate) fn build_prompt(
    keel_bin: &Path,
    profile: &str,
    skill_name: &str,
    skill: &str,
    cursor: &str,
    output: &Path,
) -> String {
    let cursor = if cursor.is_empty() {
        "(none)".to_string()
    } else {
        cursor.to_string()
    };
    format!(
        "You are Claude in the keel workspace. Do this intake yourself.\n\
         Do not spawn a subagent. Do not git checkout and do not git push.\n\
         Keel command: env KEEL_PROFILE={profile} {keel}\n\
         Skill: {skill_name}\n\
         Cursor: {cursor}\n\
         Write the result JSON to {out}. The object is {{\"cursor\":\"...\"}}.\n\
         A missing cursor keeps the previous one.\n\n\
         {skill}\n",
        keel = keel_bin.display(),
        out = output.display(),
    )
}

/// Cursor string from the skill's result. `None` means leave the stored cursor.
pub(crate) fn cursor_from_result(text: &str) -> Result<Option<String>> {
    if text.len() > 256 * 1024 {
        return Err(Error::Invalid("intake result exceeds 256 KiB".into()));
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|err| Error::Invalid(format!("intake result is not JSON: {err}")))?;
    let Some(object) = value.as_object() else {
        return Err(Error::Invalid("intake result must be a JSON object".into()));
    };
    match object.get("cursor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) => Ok(Some(cursor.clone())),
        Some(_) => Err(Error::Invalid("cursor must be a string".into())),
    }
}

pub(crate) fn tick(db: &Mutex<Connection>, config: &Config, source: &IntakeSource) -> Result<()> {
    let Some(skill) = bundled_skill(&source.skill) else {
        return Err(Error::Invalid(format!(
            "unknown intake skill {}",
            source.skill
        )));
    };
    if !due(db, &source.name, source.every)? {
        return Ok(());
    }
    let herdr_bin = herdr::ensure_herdr_on_path()?;
    let _claude = crate::adapters::claude::ensure_claude_on_path()?;
    let agent = herdr::agent_name(&format!("intake-{}", source.name), "auto");
    if herdr::agent_alive(&herdr_bin, &agent)? {
        return Ok(());
    }
    mark_ran(db, &source.name)?;
    let cursor = stored_cursor(db, &source.name)?;
    let scratch = config
        .data_dir
        .join("scratch")
        .join(format!("intake-{}", source.name));
    fs::create_dir_all(&scratch)?;
    let output = config
        .data_dir
        .join("results")
        .join(format!("intake-{}.json", source.name));
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::remove_file(&output) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let keel_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("keel"));
    let prompt = build_prompt(
        &keel_bin,
        &config.profile,
        &source.skill,
        skill,
        &cursor,
        &output,
    );
    herdr::prompt_claude(&herdr_bin, &agent, &scratch, "auto", &prompt, &[])?;
    let text = wait_for_result(&herdr_bin, &agent, &output)?;
    if let Some(next) = cursor_from_result(&text)? {
        save_cursor(db, &source.name, &next)?;
    }
    Ok(())
}

fn due(db: &Mutex<Connection>, name: &str, every: Duration) -> Result<bool> {
    let conn = lock(db)?;
    let seconds = i64::try_from(every.as_secs()).unwrap_or(i64::MAX);
    let recent: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM intake_cursors
             WHERE source = ?1
               AND ran_at IS NOT NULL
               AND ran_at > strftime('%Y-%m-%dT%H:%M:%SZ','now', printf('-%d seconds', ?2))",
            params![name, seconds],
            |row| row.get(0),
        )
        .optional()?;
    Ok(recent.is_none())
}

fn mark_ran(db: &Mutex<Connection>, name: &str) -> Result<()> {
    let conn = lock(db)?;
    conn.execute(
        "INSERT INTO intake_cursors (source, cursor, ran_at)
         VALUES (?1, '', strftime('%Y-%m-%dT%H:%M:%SZ','now'))
         ON CONFLICT(source) DO UPDATE SET ran_at = excluded.ran_at",
        params![name],
    )?;
    Ok(())
}

fn stored_cursor(db: &Mutex<Connection>, name: &str) -> Result<String> {
    let conn = lock(db)?;
    let cursor: Option<String> = conn
        .query_row(
            "SELECT cursor FROM intake_cursors WHERE source = ?1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(cursor.unwrap_or_default())
}

fn save_cursor(db: &Mutex<Connection>, name: &str, cursor: &str) -> Result<()> {
    let conn = lock(db)?;
    conn.execute(
        "UPDATE intake_cursors SET cursor = ?1 WHERE source = ?2",
        params![cursor, name],
    )?;
    Ok(())
}

fn wait_for_result(bin: &Path, agent: &str, output: &Path) -> Result<String> {
    loop {
        if output.is_file() {
            let text = fs::read_to_string(output)?;
            if !text.trim().is_empty() {
                return Ok(text);
            }
        }
        if !herdr::agent_alive(bin, agent)? {
            return Err(Error::Invalid(
                "intake session ended before the result".into(),
            ));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn lock(db: &Mutex<Connection>) -> Result<std::sync::MutexGuard<'_, Connection>> {
    db.lock()
        .map_err(|_| Error::Invalid("database lock poisoned".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_names_the_skill_and_a_missing_cursor_is_kept() {
        let prompt = build_prompt(
            Path::new("/usr/bin/keel"),
            "default",
            "keel:teams-intake",
            "search mentions",
            "",
            Path::new("/tmp/out.json"),
        );
        assert!(prompt.contains("env KEEL_PROFILE=default /usr/bin/keel"));
        assert!(prompt.contains("Cursor: (none)"));
        assert!(prompt.contains("search mentions"));
        assert!(prompt.contains("/tmp/out.json"));
        assert!(cursor_from_result(r#"{"note":"ok"}"#).unwrap().is_none());
        assert_eq!(
            cursor_from_result(r#"{"cursor":"2026-12-04T00:00:00Z"}"#)
                .unwrap()
                .as_deref(),
            Some("2026-12-04T00:00:00Z")
        );
        assert!(cursor_from_result(r#"{"cursor":1}"#).is_err());
        assert!(bundled_skill("keel:teams-intake")
            .unwrap()
            .contains("message id"));
        assert!(bundled_skill("keel:nope").is_none());
    }

    #[test]
    fn a_fresh_source_is_due_and_a_recent_run_is_not() {
        let db = Mutex::new(crate::db::open_in_memory().unwrap());
        assert!(due(&db, "teams", Duration::from_secs(60)).unwrap());
        mark_ran(&db, "teams").unwrap();
        assert!(!due(&db, "teams", Duration::from_secs(3600)).unwrap());
        save_cursor(&db, "teams", "2026-12-04T00:00:00Z").unwrap();
        assert_eq!(stored_cursor(&db, "teams").unwrap(), "2026-12-04T00:00:00Z");
        assert_eq!(stored_cursor(&db, "missing").unwrap(), "");
    }
}

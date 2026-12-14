//! A draft pull request after the local merge.
//! With no skill configured, `gh pr create --draft` uses the plan.
//! A configured skill is a Claude run. Its failure does not open a second request.

use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};

use crate::config::{Config, INTAKE_TIMEOUT};
use crate::db::{Error, Result};
use crate::herdr;
use crate::state::{self, PlanDocument};

const TITLE_MAX: usize = 72;
const FAIL_COOLDOWN: &str = "-15 minutes";

pub(crate) struct PrCopy {
    pub title: String,
    pub body: String,
    pub brief: String,
}

/// Title and body for the Rust draft. The title is the first code job, not the card.
pub(crate) fn copy_for(conn: &Connection, repo: &str, branch: &str) -> Result<PrCopy> {
    let mut stmt = conn.prepare(
        "SELECT plan_json FROM items
         WHERE state = 'merged' AND repo = ?1 AND target_branch = ?2
           AND plan_json IS NOT NULL AND plan_json != ''
         ORDER BY updated_at, id",
    )?;
    let rows = stmt.query_map(params![repo, branch], |row| row.get::<_, String>(0))?;
    let mut plans = Vec::new();
    for row in rows {
        plans.push(row?);
    }
    Ok(pr_text(branch, &plans))
}

pub(crate) fn pr_text(branch: &str, plan_jsons: &[String]) -> PrCopy {
    let mut summaries = Vec::new();
    let mut title = None;
    let mut brief = String::new();
    for json in plan_jsons {
        let Ok(doc) = state::validate_plan_json(json) else {
            continue;
        };
        if title.is_none() {
            title = first_code_title(&doc);
        }
        let summary = doc.summary.trim();
        if !summary.is_empty() {
            summaries.push(summary.to_string());
        }
        if !brief.is_empty() {
            brief.push_str("\n\n");
        }
        if !summary.is_empty() {
            brief.push_str(summary);
            brief.push('\n');
        }
        for job in code_titles(&doc) {
            brief.push_str("- ");
            brief.push_str(&job);
            brief.push('\n');
        }
    }
    let title = title
        .map(|text| clip_title(&text))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| branch.to_string());
    PrCopy {
        title,
        body: pr_body(&summaries),
        brief,
    }
}

fn first_code_title(doc: &PlanDocument) -> Option<String> {
    code_titles(doc).into_iter().next()
}

fn code_titles(doc: &PlanDocument) -> Vec<String> {
    let mut titles = Vec::new();
    for job in &doc.jobs {
        if job.subjobs.is_empty() {
            if job.kind == "code" {
                push_title(&mut titles, &job.title);
            }
        } else {
            for leaf in &job.subjobs {
                if leaf.kind == "code" {
                    push_title(&mut titles, &leaf.title);
                }
            }
        }
    }
    titles
}

fn push_title(titles: &mut Vec<String>, title: &str) {
    let title = title.trim();
    if !title.is_empty() {
        titles.push(title.to_string());
    }
}

fn clip_title(title: &str) -> String {
    let title = title.trim();
    if title.chars().count() > TITLE_MAX {
        title.chars().take(TITLE_MAX).collect()
    } else {
        title.to_string()
    }
}

fn pr_body(summaries: &[String]) -> String {
    let mut body = String::new();
    for (index, summary) in summaries.iter().enumerate() {
        if index > 0 {
            body.push_str("\n\n");
        }
        body.push_str(summary.trim());
    }
    if !body.is_empty() {
        body.push_str("\n\n");
    }
    body.push_str(
        "Keel merged this branch locally. This pull request is a draft and is not merged.\n",
    );
    body
}

pub(crate) fn url_from_result(text: &str) -> Result<String> {
    if text.len() > 256 * 1024 {
        return Err(Error::Invalid("pull request result exceeds 256 KiB".into()));
    }
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|err| Error::Invalid(format!("pull request result is not JSON: {err}")))?;
    let url = value
        .as_object()
        .and_then(|object| object.get("url"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Error::Invalid("pull request result needs a url string".into()))?;
    if !state::https_url(url) {
        return Err(Error::Invalid("pull request url is not https".into()));
    }
    Ok(url.to_string())
}

/// True when this item's pull-request skill failed in the last 15 minutes.
pub(crate) fn cooling_down(conn: &Connection, item_id: &str) -> Result<bool> {
    let recent: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM events
             WHERE item_id = ?1 AND kind = 'pr_fail'
               AND at > strftime('%Y-%m-%dT%H:%M:%SZ','now', ?2)
             LIMIT 1",
            params![item_id, FAIL_COOLDOWN],
            |row| row.get(0),
        )
        .optional()?;
    Ok(recent.is_some())
}

pub(crate) fn build_prompt(
    skill: &str,
    repo: &Path,
    branch: &str,
    output: &Path,
    brief: &str,
) -> String {
    format!(
        "You are Claude in the keel workspace. Follow the skill {skill}.\n\
         Do not spawn a subagent. Do not merge the pull request. Leave it a draft.\n\
         Repo: {repo}\n\
         Branch: {branch}\n\
         Base: main\n\
         The branch history is already the accepted job commits. Do not rebase, do not amend, \
         and do not add a merge commit. If the checkout is not already this branch, do not \
         switch it; read the branch with git.\n\
         If a draft is already open for this branch, keep that one. Do not open a second.\n\
         Write the title and the body from the plan and the diff, the way the skill says. \
         The title is one line, type(scope): subject, about 72 characters.\n\
         Watch CI the way the skill says. At most 3 fix attempts.\n\
         Run every command in the foreground, never in the background. Do not end your \
         turn until the result file is written.\n\
         Write the result JSON to {out}. The object is {{\"url\":\"https://...\"}} and nothing else.\n\n\
         {brief}\n",
        repo = repo.display(),
        out = output.display(),
    )
}

/// Push the branch, then ask Claude to follow `skill`. A session still running
/// is left alone. A finished session is read and closed. Missing Herdr is an error.
pub(crate) fn run_skill(
    db: &Mutex<Connection>,
    config: &Config,
    item_id: &str,
    repo: &Path,
    branch: &str,
    skill: &str,
) -> Result<()> {
    let herdr_bin = herdr::ensure_herdr_on_path()?;
    let _claude = crate::adapters::claude::ensure_claude_on_path()?;
    let agent = herdr::agent_name(&format!("pr-{item_id}"), "pr");
    let output = config
        .data_dir
        .join("results")
        .join(format!("pr-{item_id}.json"));
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    match herdr::agent_presence(&herdr_bin, &agent)? {
        herdr::AgentPresence::Busy => return Ok(()),
        herdr::AgentPresence::Finished => {
            let url = read_url(&output);
            let _ = fs::remove_file(&output);
            return match url {
                Some(url) => {
                    record(db, repo, branch, &url)?;
                    herdr::close_agent(&herdr_bin, &agent)
                }
                None => {
                    herdr::close_agent(&herdr_bin, &agent)?;
                    Err(Error::Invalid(
                        "pull request skill ended without a url".into(),
                    ))
                }
            };
        }
        herdr::AgentPresence::Absent => {
            if let Some(url) = read_url(&output) {
                let _ = fs::remove_file(&output);
                return record(db, repo, branch, &url);
            }
            let _ = fs::remove_file(&output);
        }
    }
    if crate::git::branch_needs_push(repo, branch)? {
        crate::git::push_feature_branch(repo, branch)?;
    }
    let brief = {
        let conn = lock(db)?;
        let repo_text = repo.to_string_lossy();
        copy_for(&conn, &repo_text, branch)?.brief
    };
    let scratch = crate::config::scratch_dir(&config.work_root).join(format!("pr-{item_id}"));
    fs::create_dir_all(&scratch)?;
    let prompt = build_prompt(skill, repo, branch, &output, &brief);
    herdr::prompt_claude(&herdr_bin, &agent, &scratch, "auto", &prompt, &[], None)?;
    let deadline = Instant::now() + INTAKE_TIMEOUT;
    match wait_for_result(&herdr_bin, &agent, &output, deadline)? {
        Waited::Result(text) => {
            let url = url_from_result(&text)?;
            record(db, repo, branch, &url)?;
            let _ = fs::remove_file(&output);
            herdr::close_agent(&herdr_bin, &agent)
        }
        Waited::TimedOut => {
            let _ = herdr::close_agent(&herdr_bin, &agent);
            Err(Error::Invalid(
                "pull request skill passed its timeout".into(),
            ))
        }
        Waited::Ended => Err(Error::Invalid(
            "pull request skill ended before the result".into(),
        )),
    }
}

fn record(db: &Mutex<Connection>, repo: &Path, branch: &str, url: &str) -> Result<()> {
    let mut conn = lock(db)?;
    let repo_text = repo.to_string_lossy();
    state::record_pr_url(&mut conn, &repo_text, branch, url)
}

fn read_url(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    url_from_result(&text).ok()
}

fn lock(db: &Mutex<Connection>) -> Result<std::sync::MutexGuard<'_, Connection>> {
    db.lock()
        .map_err(|_| Error::Invalid("database lock poisoned".into()))
}

enum Waited {
    Result(String),
    Ended,
    TimedOut,
}

fn wait_for_result(bin: &Path, agent: &str, output: &Path, deadline: Instant) -> Result<Waited> {
    loop {
        if let Some(text) = non_empty(output)? {
            return Ok(Waited::Result(text));
        }
        if !herdr::agent_alive(bin, agent)? {
            return Ok(Waited::Ended);
        }
        if Instant::now() >= deadline {
            return Ok(Waited::TimedOut);
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn non_empty(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_comes_from_the_code_job_not_the_card() {
        let plans = vec![
            r#"{"summary":"The row was dropped.\n\nKeep it.\n\nQuery the table.","jobs":[{"title":"Look first","kind":"findings"},{"title":"fix(store): keep the row","kind":"code"}]}"#
                .to_string(),
        ];
        let copy = pr_text("feat/keep", &plans);
        assert_eq!(copy.title, "fix(store): keep the row");
        assert!(copy.body.contains("The row was dropped."));
        assert!(copy.body.contains("This pull request is a draft"));
        assert!(!copy.body.contains("Look first"));
        assert!(copy.brief.contains("fix(store): keep the row"));
    }

    #[test]
    fn a_subjob_beats_the_container_and_a_long_title_is_clipped() {
        let long = format!("fix(store): {}", "n".repeat(80));
        let json = format!(
            r#"{{"summary":"","jobs":[{{"title":"container","kind":"code","subjobs":[{{"title":"{long}","kind":"code"}}]}}]}}"#
        );
        let copy = pr_text("feat/long", &[json]);
        assert_eq!(copy.title.chars().count(), 72);
        assert!(copy.title.starts_with("fix(store):"));
        assert!(!copy.title.contains("container"));
        assert!(copy
            .body
            .starts_with("Keel merged this branch locally. This pull request is a draft"));
    }

    #[test]
    fn no_plan_uses_the_branch_name() {
        let copy = pr_text("feat/bare", &[]);
        assert_eq!(copy.title, "feat/bare");
        assert!(copy.body.contains("draft"));
        assert!(copy.brief.is_empty());
    }

    #[test]
    fn two_summaries_are_separated_and_the_url_must_be_https() {
        let plans = vec![
            r#"{"summary":"First problem.","jobs":[{"title":"fix(a): one"}]}"#.to_string(),
            r#"{"summary":"Second change.","jobs":[{"title":"fix(b): two"}]}"#.to_string(),
        ];
        let copy = pr_text("feat/two", &plans);
        assert_eq!(copy.title, "fix(a): one");
        assert!(copy.body.contains("First problem.\n\nSecond change."));
        assert_eq!(
            url_from_result(r#"{"url":"https://github.com/acme/widget/pull/1"}"#).unwrap(),
            "https://github.com/acme/widget/pull/1"
        );
        assert!(url_from_result(r#"{"url":"http://github.com/acme/widget/pull/1"}"#).is_err());
    }

    #[test]
    fn prompt_names_the_skill_and_forbids_a_second_request() {
        let prompt = build_prompt(
            "name:pr",
            Path::new("/tmp/repo"),
            "feat/keep",
            Path::new("/tmp/out.json"),
            "Keep the row.\n- fix(store): keep the row\n",
        );
        assert!(prompt.contains("Follow the skill name:pr"));
        assert!(prompt.contains("Leave it a draft"));
        assert!(prompt.contains("Do not open a second"));
        assert!(prompt.contains("do not add a merge commit"));
        assert!(prompt.contains("At most 3 fix attempts"));
        assert!(prompt.contains("feat/keep"));
        assert!(!prompt.contains("SKILL.md"));
    }
}

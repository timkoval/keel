//! Item and job edges. Callers pass git and process facts in; this module only
//! writes the row. A conflict error carries the current state (HTTP 409).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::db::{Error, Result};

const BODY_MAX: usize = 32 * 1024;
const TITLE_MAX_CHARS: usize = 120;
const DOC_MAX: usize = 256 * 1024;
const MAX_LEASES: i64 = 4;

const CLEAR_CLAIM_COLS: &str = "\
claim_worker = NULL, claim_token = NULL, claim_role = NULL, claim_external = 0, \
claim_pid = NULL, claim_pgid = NULL, claim_starttime = NULL, lease_until = NULL, \
question_json = NULL";

/// Item rows also drop the claim-time git snapshot. Jobs do not have that column.
const CLEAR_ITEM_CLAIM_COLS: &str = "\
claim_snapshot = NULL, question_json = NULL, pane_wait = NULL, \
claim_worker = NULL, claim_token = NULL, claim_role = NULL, claim_external = 0, \
claim_pid = NULL, claim_pgid = NULL, claim_starttime = NULL, lease_until = NULL";

const CLEAR_JOB_LEASE_COLS: &str = "\
blocked_reason = NULL, pending_permit = NULL, question_json = NULL, \
claim_worker = NULL, claim_token = NULL, claim_role = NULL, claim_external = 0, \
claim_pid = NULL, claim_pgid = NULL, claim_starttime = NULL, lease_until = NULL";

const SET_CLAIM_COLS: &str = "\
claim_worker = ?3, claim_token = ?4, claim_role = ?5, claim_external = ?6, \
claim_pid = ?7, claim_pgid = ?8, claim_starttime = ?9, lease_until = ?10";

const HUMAN: &str = "human";
const DISPATCHER: &str = "dispatcher";
const WORKER: &str = "worker";
const REAPER: &str = "reaper";
const DAEMON: &str = "daemon";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemState {
    Inbox,
    Planning,
    AwaitingPlanReview,
    RevisionRequested,
    Revising,
    AwaitingImplementation,
    Implementing,
    AwaitingMerge,
    MergeConflict,
    Merged,
    /// Ops plan is approved. The prepare run has not finished.
    Preparing,
    /// Ops prepare wrote the diff. Nothing has been applied.
    AwaitingApproval,
    /// Ops apply is in progress.
    Applying,
    /// Ops change was applied. Not a git merge and not a pull request.
    Done,
    Dropped,
}

impl ItemState {
    fn as_str(self) -> &'static str {
        match self {
            ItemState::Inbox => "inbox",
            ItemState::Planning => "planning",
            ItemState::AwaitingPlanReview => "awaiting_plan_review",
            ItemState::RevisionRequested => "revision_requested",
            ItemState::Revising => "revising",
            ItemState::AwaitingImplementation => "awaiting_implementation",
            ItemState::Implementing => "implementing",
            ItemState::AwaitingMerge => "awaiting_merge",
            ItemState::MergeConflict => "merge_conflict",
            ItemState::Merged => "merged",
            ItemState::Preparing => "preparing",
            ItemState::AwaitingApproval => "awaiting_approval",
            ItemState::Applying => "applying",
            ItemState::Done => "done",
            ItemState::Dropped => "dropped",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "inbox" => ItemState::Inbox,
            "planning" => ItemState::Planning,
            "awaiting_plan_review" => ItemState::AwaitingPlanReview,
            "revision_requested" => ItemState::RevisionRequested,
            "revising" => ItemState::Revising,
            "awaiting_implementation" => ItemState::AwaitingImplementation,
            "implementing" => ItemState::Implementing,
            "awaiting_merge" => ItemState::AwaitingMerge,
            "merge_conflict" => ItemState::MergeConflict,
            "merged" => ItemState::Merged,
            "preparing" => ItemState::Preparing,
            "awaiting_approval" => ItemState::AwaitingApproval,
            "applying" => ItemState::Applying,
            "done" => ItemState::Done,
            "dropped" => ItemState::Dropped,
            other => {
                return Err(Error::Invalid(format!("unknown item state {other}")));
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    Queued,
    Implementing,
    ReadyForReview,
    InReview,
    FeedbackPending,
    /// A manual job finished its side work. A person accepts it. Not a review.
    AwaitingAccept,
    Accepted,
    Cancelled,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Implementing => "implementing",
            JobState::ReadyForReview => "ready_for_review",
            JobState::InReview => "in_review",
            JobState::FeedbackPending => "feedback_pending",
            JobState::AwaitingAccept => "awaiting_accept",
            JobState::Accepted => "accepted",
            JobState::Cancelled => "cancelled",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "queued" => JobState::Queued,
            "implementing" => JobState::Implementing,
            "ready_for_review" => JobState::ReadyForReview,
            "in_review" => JobState::InReview,
            "feedback_pending" => JobState::FeedbackPending,
            "awaiting_accept" => JobState::AwaitingAccept,
            "accepted" => JobState::Accepted,
            "cancelled" => JobState::Cancelled,
            other => {
                return Err(Error::Invalid(format!("unknown job state {other}")));
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Plan,
    Revise,
    Implement,
    Review,
    /// Resolve conflict markers. The integrate worktree, or the feature branch
    /// when the conflict is the open pull request. Not a job.
    Resolve,
    /// Review that resolution. A clean result continues the merge.
    ResolveReview,
    /// Ops. Show the change. Do not apply it.
    Prepare,
    /// Ops. Apply the prepared change.
    Apply,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Plan => "plan",
            Role::Revise => "revise",
            Role::Implement => "implement",
            Role::Review => "review",
            Role::Resolve => "resolve",
            Role::ResolveReview => "resolve_review",
            Role::Prepare => "prepare",
            Role::Apply => "apply",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "plan" => Role::Plan,
            "revise" => Role::Revise,
            "implement" => Role::Implement,
            "review" => Role::Review,
            "resolve" => Role::Resolve,
            "resolve_review" => Role::ResolveReview,
            "prepare" => Role::Prepare,
            "apply" => Role::Apply,
            other => return Err(Error::Invalid(format!("unknown role {other}"))),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseCause {
    Human,
    Expiry,
    /// The daemon restarted, or the lease expired with no process id.
    /// This is not a failed plan. Auto-plan may start the same step again.
    Restart,
    /// The worker ended without a usable result, or its result was refused.
    Failed,
}

/// One release or expiry. The pid fact, the optional MCP token, and the row
/// update run in the same immediate transaction.
#[derive(Clone, Debug)]
pub struct Release {
    pub cause: ReleaseCause,
    /// Human `keel release --force` for a live external pid. MCP has no force.
    pub force: bool,
    /// MCP release sends the token. A human release may omit it.
    pub claim_token: Option<String>,
    /// Caller observed the recorded pid is dead, or its starttime no longer matches.
    /// For a spawned child this is `kill(-pgid, 0) == ESRCH`.
    pub pid_gone: bool,
    /// When set, the expiry UPDATE matches these columns in the same transaction.
    /// A row that moved after the reaper decided is left leased.
    pub stamp: Option<LeaseStamp>,
    /// Why a `Failed` run ended. Stored on the event and shown on the card.
    pub reason: Option<String>,
}

impl Release {
    pub fn human() -> Self {
        Self {
            cause: ReleaseCause::Human,
            force: false,
            claim_token: None,
            pid_gone: false,
            stamp: None,
            reason: None,
        }
    }

    pub fn failed(reason: &str) -> Self {
        Self {
            cause: ReleaseCause::Failed,
            reason: Some(reason.to_string()),
            ..Self::human()
        }
    }

    pub fn expiry(pid_gone: bool) -> Self {
        Self {
            cause: ReleaseCause::Expiry,
            force: false,
            claim_token: None,
            pid_gone,
            stamp: None,
            reason: None,
        }
    }

    pub fn restart() -> Self {
        Self {
            cause: ReleaseCause::Restart,
            force: false,
            claim_token: None,
            pid_gone: false,
            stamp: None,
            reason: None,
        }
    }
}

/// Identity the reaper observed immediately before signaling.
/// The clear matches these values so a newer lease is not expired.
#[derive(Clone, Debug)]
pub struct LeaseStamp {
    pub external: bool,
    pub pid: Option<i64>,
    pub pgid: Option<i64>,
    pub starttime: Option<String>,
    pub lease_until: Option<String>,
    /// Periodic reap only. Startup and an explicit expiry do not require this.
    pub require_expired: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    Integrate,
    Primary,
    /// `origin/main` conflicts with the feature branch after the card is `merged`.
    Pr,
}

impl ConflictKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ConflictKind::Integrate => "integrate",
            ConflictKind::Primary => "primary",
            ConflictKind::Pr => "pr",
        }
    }
}

/// One captured request. Callers normalize into this; they do not write SQLite.
#[derive(Debug, Clone)]
pub struct RawIntake {
    pub source: String,
    pub external_id: Option<String>,
    pub title: String,
    pub body: String,
    pub repo: Option<PathBuf>,
    pub target_branch: Option<String>,
    /// `code` or `ops`. Empty is rejected.
    pub kind: String,
    /// When set, the item is created already `dropped` and never enters inbox.
    pub drop_reason: Option<String>,
    /// https link back to the source message. Not HTML.
    pub link: Option<String>,
    /// `grok` or `claude`. `None` stores Grok. A repeat of the same source and
    /// external id returns the existing row and does not change this.
    pub adapter: Option<String>,
    /// Canonical reply target JSON. A repeat of the same source and external
    /// id returns the existing row and does not change this.
    pub reply_target: Option<String>,
    /// Tag without a leading `#`. `None` or empty stores no tag. A repeat of
    /// the same source and external id does not change the stored tag.
    pub project: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClaimSpec {
    pub worker_id: String,
    pub role: Role,
    /// `true` when an MCP client owns the pid. The daemon does not signal it.
    pub external: bool,
    pub pid: Option<i64>,
    pub pgid: Option<i64>,
    pub starttime: Option<String>,
}

impl ClaimSpec {
    pub fn daemon(worker_id: impl Into<String>, role: Role) -> Self {
        Self {
            worker_id: worker_id.into(),
            role,
            external: false,
            pid: None,
            pgid: None,
            starttime: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub token: String,
    pub worker_id: String,
    pub role: Role,
    pub lease_until: String,
}

/// Detached plan, revise, or review worktree, as observed by the caller.
#[derive(Debug, Clone, Copy)]
pub struct DetachedWorktree {
    pub clean: bool,
    pub head_unchanged: bool,
}

impl DetachedWorktree {
    pub fn unchanged() -> Self {
        Self {
            clean: true,
            head_unchanged: true,
        }
    }
}

/// Implement worktree facts. `head_is_base` means HEAD still equals `base_sha`.
#[derive(Debug, Clone, Copy)]
pub struct ImplementWorktree {
    pub clean: bool,
    pub on_branch: bool,
    pub head_is_base: bool,
}

impl ImplementWorktree {
    pub fn ready() -> Self {
        Self {
            clean: true,
            on_branch: true,
            head_is_base: false,
        }
    }
}

/// A depth-2 leaf. It has no children. A non-empty `subjobs` array here is depth 3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLeaf {
    pub title: String,
    pub acceptance: String,
    /// `code`, `findings`, or `manual`. Omitted in the plan means `code`.
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanJob {
    pub title: String,
    pub acceptance: String,
    /// `code`, `findings`, or `manual`. Omitted in the plan means `code`.
    pub kind: String,
    /// Empty means this job is a leaf. Non-empty means it is a container.
    pub subjobs: Vec<PlanLeaf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanDocument {
    pub summary: String,
    pub jobs: Vec<PlanJob>,
    pub resolved_point_ids: Vec<String>,
    /// Absolute checkout, present only when the plan names one.
    pub repo: Option<String>,
    /// Feature branch, present only when the plan names one.
    pub branch: Option<String>,
}

struct Item {
    title: String,
    state: ItemState,
    kind: String,
    repo: Option<String>,
    target_branch: Option<String>,
    plan_json: Option<String>,
    claim_token: Option<String>,
    claim_external: bool,
    claim_pid: Option<i64>,
}

fn is_terminal(state: ItemState) -> bool {
    matches!(
        state,
        ItemState::Merged | ItemState::Dropped | ItemState::Done
    )
}

/// Merged here, but GitHub closed the pull request without merging it.
/// The card still takes notes and a drop, so a person can clear it.
fn closed_pr(conn: &Connection, item_id: &str, state: ItemState) -> Result<bool> {
    if state != ItemState::Merged {
        return Ok(false);
    }
    let pr_state: Option<String> = conn.query_row(
        "SELECT pr_state FROM items WHERE id = ?1",
        params![item_id],
        |row| row.get(0),
    )?;
    Ok(pr_state.as_deref() == Some("closed"))
}

/// Finished, and notes and drops no longer apply.
fn closed_to_people(conn: &Connection, item_id: &str, state: ItemState) -> Result<bool> {
    Ok(is_terminal(state) && !closed_pr(conn, item_id, state)?)
}

struct Job {
    item_id: String,
    state: JobState,
    claim_token: Option<String>,
    claim_external: bool,
    claim_pid: Option<i64>,
    implementer_worker: Option<String>,
    blocked_reason: Option<String>,
}

pub fn set_item_adapter(conn: &mut Connection, id: &str, adapter: &str) -> Result<()> {
    if !matches!(adapter, "grok" | "claude") {
        return Err(Error::Invalid("adapter must be grok or claude".into()));
    }
    let updated = conn.execute(
        "UPDATE items SET adapter = ?1 WHERE id = ?2",
        params![adapter, id],
    )?;
    if updated == 0 {
        return Err(Error::NotFound(id.to_string()));
    }
    Ok(())
}

/// The card's worker. A job uses its item. Anything else stays on Grok.
pub fn worker_adapter(conn: &Connection, job: bool, id: &str) -> Result<String> {
    let sql = if job {
        "SELECT i.adapter FROM items i JOIN jobs j ON j.item_id = i.id WHERE j.id = ?1"
    } else {
        "SELECT adapter FROM items WHERE id = ?1"
    };
    let adapter: Option<String> = conn
        .query_row(sql, params![id], |row| row.get(0))
        .optional()?;
    match adapter.as_deref() {
        Some("claude") => Ok("claude".into()),
        Some(_) | None => Ok("grok".into()),
    }
}

pub fn create_item(conn: &mut Connection, raw: RawIntake) -> Result<String> {
    let title = normalize_title(&raw.title)?;
    if raw.body.len() > BODY_MAX {
        return Err(Error::Invalid("body exceeds 32 KiB".into()));
    }
    if raw.source.is_empty() {
        return Err(Error::Invalid("source is empty".into()));
    }
    if raw.external_id.as_deref().is_some_and(str::is_empty) {
        return Err(Error::Invalid("external_id is empty".into()));
    }
    if !matches!(raw.kind.as_str(), "code" | "ops") {
        return Err(Error::Invalid("kind must be code or ops".into()));
    }
    let drop_reason = match raw.drop_reason.as_deref() {
        None => None,
        Some(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Err(Error::Invalid("drop reason is empty".into()));
            }
            if text.chars().count() > 500 {
                return Err(Error::Invalid("drop reason exceeds 500 characters".into()));
            }
            Some(text.to_string())
        }
    };
    if let Some(link) = raw.link.as_deref() {
        if !https_url(link) {
            return Err(Error::Invalid("link must be an https URL".into()));
        }
    }
    let adapter = match raw.adapter.as_deref() {
        None | Some("grok") => "grok",
        Some("claude") => "claude",
        Some(_) => return Err(Error::Invalid("adapter must be grok or claude".into())),
    };
    let initial = if drop_reason.is_some() {
        ItemState::Dropped
    } else {
        ItemState::Inbox
    };
    let repo = match &raw.repo {
        Some(path) => Some(path_to_utf8(path)?),
        None => None,
    };
    let target_branch = raw
        .target_branch
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
        .map(str::to_string);
    // A board card with no repo still needs a filing run. Everything else is filed.
    let filed = if raw.source == "board" && repo.is_none() && drop_reason.is_none() {
        0
    } else {
        1
    };
    // An explicit empty tag is stored as '' so automatic tagging leaves it alone.
    let project = match raw.project.as_deref() {
        None => None,
        Some(value) => Some(normalize_project(value)?.unwrap_or_default()),
    };
    with_tx(conn, |tx| {
        if let Some(external_id) = &raw.external_id {
            if let Some(existing) = find_external(tx, &raw.source, external_id)? {
                return Ok(existing);
            }
        }
        let id = new_id("k")?;
        let now = sql_now(tx)?;
        tx.execute(
            "INSERT INTO items (
                id, title, body, source, external_id, repo, target_branch,
                state, kind, drop_reason, link, adapter, reply_target, filed,
                project, plan_rev, summary, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, '', ?16, ?16)",
            params![
                id,
                title,
                raw.body,
                raw.source,
                raw.external_id,
                repo,
                target_branch,
                initial.as_str(),
                raw.kind,
                drop_reason,
                raw.link,
                adapter,
                raw.reply_target,
                filed,
                project,
                now
            ],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(&id),
            None,
            "create",
            None,
            Some(initial.as_str()),
            drop_reason.as_deref(),
        )?;
        Ok(id)
    })
}

/// One board card still waiting for its repo and branch.
#[derive(Debug, Clone)]
pub struct BoardDraft {
    pub id: String,
    pub body: String,
}

/// Take the oldest unfiled board card. A card left in progress by a dead run is taken again.
pub fn take_board_file(conn: &mut Connection) -> Result<Option<BoardDraft>> {
    with_tx(conn, |tx| {
        tx.execute(
            "UPDATE items SET filed = 0
             WHERE filed = 2 AND source = 'board' AND state = 'inbox' AND claim_token IS NULL",
            [],
        )?;
        let found: Option<(String, String)> = tx
            .query_row(
                "SELECT id, body FROM items
                 WHERE source = 'board' AND filed = 0 AND state = 'inbox' AND claim_token IS NULL
                 ORDER BY created_at, id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((id, body)) = found else {
            return Ok(None);
        };
        let now = sql_now(tx)?;
        let updated = tx.execute(
            "UPDATE items SET filed = 2, summary = 'Filling the card.', updated_at = ?1
             WHERE id = ?2 AND filed = 0",
            params![now, id],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        Ok(Some(BoardDraft { id, body }))
    })
}

/// `Ok(true)` when the card is ready to plan. `Ok(false)` leaves it in the inbox.
pub fn apply_board_file(conn: &mut Connection, item_id: &str, document: &str) -> Result<bool> {
    let value: serde_json::Value = serde_json::from_str(document)
        .map_err(|err| Error::Invalid(format!("board file is not JSON: {err}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| Error::Invalid("board file must be an object".into()))?;
    let title = normalize_title(json_str(object, "title")?)?;
    let kind = json_str(object, "kind")?.trim().to_string();
    if !matches!(kind.as_str(), "code" | "ops") {
        return Err(Error::Invalid("kind must be code or ops".into()));
    }
    let repo = optional_json_str(object, "repo")?;
    let branch = optional_json_str(object, "branch")?;
    let note = optional_json_str(object, "note")?.unwrap_or_default();
    let repo_ok = match repo.as_deref() {
        None => None,
        Some(path) => Some(checked_repo(path)?),
    };
    let branch = match branch.as_deref() {
        None => None,
        Some(branch) => Some(checked_branch(branch)?),
    };
    let ready = match (kind.as_str(), repo_ok.as_ref(), branch.as_ref()) {
        ("ops", None, None) => true,
        (_, Some(_), Some(_)) => true,
        _ => false,
    };
    let summary = if ready {
        String::new()
    } else if !note.is_empty() {
        note.clone()
    } else {
        "No repo matched. This stays in the inbox.".into()
    };
    with_tx(conn, |tx| {
        let (state_name, filed): (String, i64) = tx
            .query_row(
                "SELECT state, filed FROM items WHERE id = ?1",
                params![item_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(item_id.to_string()))?;
        if state_name != "inbox" || filed != 2 {
            return Err(conflict(
                state_name.as_str(),
                "board file is not in progress",
            ));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items
             SET title = ?1, kind = ?2, repo = ?3, target_branch = ?4,
                 summary = ?5, filed = 1, updated_at = ?6
             WHERE id = ?7",
            params![title, kind, repo_ok, branch, summary, now, item_id],
        )?;
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            "file",
            Some("inbox"),
            Some("inbox"),
            Some(if ready { "plan" } else { "stay" }),
        )?;
        Ok(ready)
    })
}

/// Record one failed filing run. `Ok(true)` means it has given up and the card stays.
pub fn note_board_file_failure(
    conn: &mut Connection,
    item_id: &str,
    message: &str,
) -> Result<bool> {
    let message: String = message.trim().chars().take(500).collect();
    if message.is_empty() {
        return Ok(false);
    }
    with_tx(conn, |tx| {
        let prior: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM events WHERE item_id = ?1 AND kind = 'file_fail'",
                params![item_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let give_up = prior >= 1;
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items
             SET filed = ?1, summary = ?2, updated_at = ?3
             WHERE id = ?4 AND source = 'board' AND state = 'inbox'",
            params![if give_up { 1 } else { 0 }, message, now, item_id],
        )?;
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            "file_fail",
            Some("inbox"),
            Some("inbox"),
            Some(&message),
        )?;
        Ok(give_up)
    })
}

fn json_str<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<&'a str> {
    match object.get(key) {
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => Ok(value),
        Some(_) => Err(Error::Invalid(format!("board file {key} must be a string"))),
        None => Err(Error::Invalid(format!("board file {key} is missing"))),
    }
}

fn optional_json_str(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                Ok(Some(value.to_string()))
            }
        }
        Some(_) => Err(Error::Invalid(format!("board file {key} must be a string"))),
    }
}

fn checked_repo(path: &str) -> Result<String> {
    let repo = Path::new(path);
    if !repo.is_absolute() || !repo.join(".git").exists() {
        return Err(Error::Invalid(format!(
            "repo is not a git checkout: {path}"
        )));
    }
    path_to_utf8(repo)
}

fn checked_branch(branch: &str) -> Result<String> {
    let ok = !branch.is_empty()
        && branch.len() <= 100
        && !branch.starts_with('-')
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && branch
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "/._-".contains(ch));
    if !ok {
        return Err(Error::Invalid(format!("branch is invalid: {branch}")));
    }
    Ok(branch.to_string())
}

pub fn claim_item(conn: &mut Connection, item_id: &str, spec: ClaimSpec) -> Result<Claim> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        ensure_can_claim(tx, item.claim_token.as_deref(), None, item.state.as_str())?;
        let next = match (spec.role, item.state) {
            (Role::Plan, ItemState::Inbox) => ItemState::Planning,
            (Role::Revise, ItemState::RevisionRequested) => ItemState::Revising,
            (Role::Resolve | Role::ResolveReview, ItemState::MergeConflict) => {
                ItemState::MergeConflict
            }
            (Role::Plan | Role::Revise, _) => {
                return Err(conflict(item.state, "claim role does not match item state"));
            }
            (Role::Resolve | Role::ResolveReview, _) => {
                return Err(conflict(
                    item.state,
                    "resolve claim requires merge_conflict",
                ));
            }
            (Role::Prepare, ItemState::Preparing) if item.kind == "ops" => ItemState::Preparing,
            (Role::Apply, ItemState::Applying) if item.kind == "ops" => ItemState::Applying,
            (Role::Prepare | Role::Apply, _) => {
                return Err(conflict(
                    item.state,
                    "ops claim requires preparing or applying",
                ));
            }
            (Role::Implement | Role::Review, _) => {
                return Err(Error::Invalid(
                    "item claim role must be plan, revise, resolve, prepare, or apply".into(),
                ));
            }
        };
        if spec.role == Role::ResolveReview {
            let worker: Option<String> = tx
                .query_row(
                    "SELECT merge_worker FROM items WHERE id = ?1",
                    params![item_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            match worker.as_deref() {
                Some(worker) if !worker.is_empty() && worker != spec.worker_id => {}
                _ => {
                    return Err(conflict(
                        item.state,
                        "resolution reviewer must differ from merge_worker",
                    ));
                }
            }
        }
        let now = sql_now(tx)?;
        let claim = write_item_claim(tx, item_id, &spec, next, &now)?;
        if spec.role == Role::Resolve {
            tx.execute(
                "UPDATE items SET merge_worker = ?1 WHERE id = ?2",
                params![spec.worker_id, item_id],
            )?;
        }
        event(
            tx,
            &now,
            DISPATCHER,
            Some(item_id),
            None,
            "claim",
            Some(item.state.as_str()),
            Some(next.as_str()),
            Some(spec.role.as_str()),
        )?;
        Ok(claim)
    })
}

pub fn claim_job(conn: &mut Connection, job_id: &str, spec: ClaimSpec) -> Result<Claim> {
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        let item = load_item(tx, &job.item_id)?;
        if is_container(tx, job_id)? {
            return Err(conflict(job.state, "container jobs are not claimed"));
        }
        // Dirty and a held token are the reasons a later claim is refused,
        // including while the row is still `implementing`.
        ensure_can_claim(
            tx,
            job.claim_token.as_deref(),
            job.blocked_reason.as_deref(),
            job.state.as_str(),
        )?;
        let next = match spec.role {
            Role::Implement => {
                if job.state != JobState::Queued {
                    return Err(conflict(job.state, "implement claim requires queued"));
                }
                match item.state {
                    ItemState::AwaitingImplementation | ItemState::Implementing => {}
                    _ => {
                        return Err(conflict(
                            item.state,
                            "item is not ready for an implement claim",
                        ));
                    }
                }
                JobState::Implementing
            }
            Role::Review => {
                if job.state != JobState::ReadyForReview {
                    return Err(conflict(
                        job.state,
                        "review claim requires ready_for_review",
                    ));
                }
                if item.state != ItemState::Implementing {
                    return Err(conflict(item.state, "item is not implementing"));
                }
                match &job.implementer_worker {
                    Some(implementer) if implementer == &spec.worker_id => {
                        return Err(conflict(
                            job.state,
                            "reviewer worker must differ from implementer_worker",
                        ));
                    }
                    Some(_) => {}
                    None => {
                        return Err(conflict(job.state, "implementer_worker is unset"));
                    }
                }
                JobState::InReview
            }
            Role::Plan
            | Role::Revise
            | Role::Resolve
            | Role::ResolveReview
            | Role::Prepare
            | Role::Apply => {
                return Err(Error::Invalid(
                    "job claim role must be implement or review".into(),
                ));
            }
        };
        let now = sql_now(tx)?;
        let claim = insert_claim_fields(tx, &spec)?;
        let implementer = if spec.role == Role::Implement {
            Some(spec.worker_id.as_str())
        } else {
            None
        };
        let reviewer = if spec.role == Role::Review {
            Some(spec.worker_id.as_str())
        } else {
            None
        };
        let sql = format!(
            "UPDATE jobs SET
                state = ?1,
                updated_at = ?2,
                {SET_CLAIM_COLS},
                blocked_reason = NULL,
                pending_permit = NULL,
                implementer_worker = COALESCE(?11, implementer_worker),
                reviewer_worker = COALESCE(?12, reviewer_worker)
             WHERE id = ?13"
        );
        tx.execute(
            &sql,
            params![
                next.as_str(),
                now,
                claim.worker_id,
                claim.token,
                spec.role.as_str(),
                if spec.external { 1 } else { 0 },
                spec.pid,
                if spec.external { None } else { spec.pgid },
                spec.starttime,
                claim.lease_until,
                implementer,
                reviewer,
                job_id,
            ],
        )?;
        if spec.role == Role::Implement && item.state == ItemState::AwaitingImplementation {
            set_item_state(tx, &job.item_id, ItemState::Implementing, &now)?;
            event(
                tx,
                &now,
                DAEMON,
                Some(&job.item_id),
                Some(job_id),
                "implementing",
                Some(item.state.as_str()),
                Some(ItemState::Implementing.as_str()),
                None,
            )?;
        }
        event(
            tx,
            &now,
            DISPATCHER,
            Some(&job.item_id),
            Some(job_id),
            "claim",
            Some(job.state.as_str()),
            Some(next.as_str()),
            Some(spec.role.as_str()),
        )?;
        Ok(claim)
    })
}

pub fn release_item(conn: &mut Connection, item_id: &str, release: Release) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        let held = held_lease(
            item.claim_token.as_deref(),
            item.claim_external,
            item.claim_pid,
        )
        .ok_or_else(|| conflict(item.state, "item is not claimed"))?;
        let (actor, kind) = authorize_release(&held, &release, item.state)?;
        let open = open_point_count(tx, item_id)?;
        let next = match item.state {
            ItemState::Planning => ItemState::Inbox,
            ItemState::Revising if open > 0 => ItemState::RevisionRequested,
            ItemState::Revising => ItemState::AwaitingPlanReview,
            // The conflict stays. Releasing the fixer or the reviewer does not merge.
            ItemState::MergeConflict => ItemState::MergeConflict,
            // A human release stays here. A restart is claimed again by the sweep.
            ItemState::Preparing => ItemState::Preparing,
            ItemState::Applying => ItemState::Applying,
            _ => {
                return Err(conflict(
                    item.state,
                    "item cannot be released from this state",
                ))
            }
        };
        let now = sql_now(tx)?;
        clear_item_claim(
            tx,
            item_id,
            next,
            &now,
            Some(held.token.as_str()),
            release.stamp.as_ref(),
        )?;
        event(
            tx,
            &now,
            actor,
            Some(item_id),
            None,
            kind,
            Some(item.state.as_str()),
            Some(next.as_str()),
            release_detail(&release).as_deref(),
        )?;
        Ok(())
    })
}

pub fn release_job(conn: &mut Connection, job_id: &str, release: Release) -> Result<()> {
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        let held = held_lease(
            job.claim_token.as_deref(),
            job.claim_external,
            job.claim_pid,
        )
        .ok_or_else(|| conflict(job.state, "job is not claimed"))?;
        let (actor, kind) = authorize_release(&held, &release, job.state)?;
        let next = match job.state {
            JobState::Implementing => JobState::Queued,
            JobState::InReview => JobState::ReadyForReview,
            _ => {
                return Err(conflict(
                    job.state,
                    "job cannot be released from this state",
                ))
            }
        };
        let now = sql_now(tx)?;
        clear_job_claim(
            tx,
            job_id,
            next,
            &now,
            Some(held.token.as_str()),
            release.stamp.as_ref(),
        )?;
        event(
            tx,
            &now,
            actor,
            Some(&job.item_id),
            Some(job_id),
            kind,
            Some(job.state.as_str()),
            Some(next.as_str()),
            release_detail(&release).as_deref(),
        )?;
        Ok(())
    })
}

/// Fills pid, pgid, and starttime on the unsupervised non-external row.
/// Does not rotate the token or slide `lease_until`.
pub fn attach_process(
    conn: &mut Connection,
    id: &str,
    claim_token: &str,
    pid: i64,
    pgid: i64,
    starttime: &str,
) -> Result<()> {
    if pid <= 0 || pgid <= 0 || pid != pgid || starttime.is_empty() {
        return Err(Error::Invalid(
            "pid and pgid must be equal and positive, with starttime".into(),
        ));
    }
    with_tx(conn, |tx| {
        let item_rows = tx.execute(
            "UPDATE items SET claim_pid = ?1, claim_pgid = ?2, claim_starttime = ?3
             WHERE id = ?4 AND claim_token = ?5 AND claim_external = 0 AND claim_pid IS NULL",
            params![pid, pgid, starttime, id, claim_token],
        )?;
        let job_rows = tx.execute(
            "UPDATE jobs SET claim_pid = ?1, claim_pgid = ?2, claim_starttime = ?3
             WHERE id = ?4 AND claim_token = ?5 AND claim_external = 0 AND claim_pid IS NULL",
            params![pid, pgid, starttime, id, claim_token],
        )?;
        if item_rows + job_rows == 1 {
            return Ok(());
        }
        if item_rows + job_rows > 1 {
            return Err(conflict(id, "id matches both an item and a job"));
        }
        match load_item(tx, id) {
            Ok(item) => {
                return Err(attach_miss(
                    item.state,
                    item.claim_token.as_deref(),
                    item.claim_external,
                    item.claim_pid,
                    claim_token,
                ));
            }
            Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
        match load_job(tx, id) {
            Ok(job) => {
                return Err(attach_miss(
                    job.state,
                    job.claim_token.as_deref(),
                    job.claim_external,
                    job.claim_pid,
                    claim_token,
                ));
            }
            Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
        Err(Error::NotFound(id.to_string()))
    })
}

/// Swap the recorded leader after the previous group was emptied. A release
/// that already cleared the row does not match, so the new child is not adopted
/// onto a lease the human gave up.
pub fn replace_attached_process(
    conn: &mut Connection,
    id: &str,
    claim_token: &str,
    old_pid: i64,
    pid: i64,
    pgid: i64,
    starttime: &str,
) -> Result<()> {
    if old_pid <= 0 || pid <= 0 || pgid <= 0 || pid != pgid || starttime.is_empty() {
        return Err(Error::Invalid(
            "pid and pgid must be equal and positive, with starttime".into(),
        ));
    }
    with_tx(conn, |tx| {
        let item_rows = tx.execute(
            "UPDATE items SET claim_pid = ?1, claim_pgid = ?2, claim_starttime = ?3
             WHERE id = ?4 AND claim_token = ?5 AND claim_external = 0 AND claim_pid = ?6",
            params![pid, pgid, starttime, id, claim_token, old_pid],
        )?;
        let job_rows = tx.execute(
            "UPDATE jobs SET claim_pid = ?1, claim_pgid = ?2, claim_starttime = ?3
             WHERE id = ?4 AND claim_token = ?5 AND claim_external = 0 AND claim_pid = ?6",
            params![pid, pgid, starttime, id, claim_token, old_pid],
        )?;
        if item_rows + job_rows == 1 {
            return Ok(());
        }
        if item_rows + job_rows > 1 {
            return Err(conflict(id, "id matches both an item and a job"));
        }
        Err(conflict(id, "claim_pid was not replaced"))
    })
}

pub fn heartbeat_item(conn: &mut Connection, item_id: &str, claim_token: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let updated = tx.execute(
            "UPDATE items
             SET lease_until = strftime('%Y-%m-%dT%H:%M:%SZ','now','+900 seconds')
             WHERE id = ?1 AND claim_token = ?2",
            params![item_id, claim_token],
        )?;
        if updated != 1 {
            let item = load_item(tx, item_id)?;
            return Err(conflict(item.state, "stale or missing claim_token"));
        }
        Ok(())
    })
}

/// The Grok transcript for this card. Later plan, revise, and job runs load it.
pub fn set_item_grok_session(conn: &mut Connection, item_id: &str, session_id: &str) -> Result<()> {
    if !valid_grok_session_id(session_id) {
        return Err(Error::Invalid("grok session id is not usable".into()));
    }
    with_tx(conn, |tx| {
        let updated = tx.execute(
            "UPDATE items SET grok_session_id = ?1 WHERE id = ?2",
            params![session_id, item_id],
        )?;
        if updated != 1 {
            return Err(Error::NotFound(item_id.to_string()));
        }
        Ok(())
    })
}

pub fn item_grok_session(conn: &Connection, item_id: &str) -> Result<Option<String>> {
    let found: Option<Option<String>> = conn
        .query_row(
            "SELECT grok_session_id FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.flatten().filter(|sid| valid_grok_session_id(sid)))
}

fn valid_grok_session_id(session_id: &str) -> bool {
    (8..=80).contains(&session_id.len())
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Stored when a Grok plan job still launches in ask mode.
/// Implement and review jobs record `auto`. There is no path that writes
/// `always-approve`.
pub fn set_job_permission_ask(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
) -> Result<()> {
    set_job_permission_mode(conn, job_id, claim_token, "ask")
}

/// Claude implement stores `auto` (or the item override). Review leaves that
/// value so a later review page still shows how the implementer was gated.
pub fn set_job_permission_mode(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    mode: &str,
) -> Result<()> {
    if !matches!(mode, "ask" | "plan" | "acceptEdits" | "auto") {
        return Err(Error::Invalid(format!("refusing permission_mode {mode}")));
    }
    with_tx(conn, |tx| {
        let updated = tx.execute(
            "UPDATE jobs SET permission_mode = ?1 WHERE id = ?2 AND claim_token = ?3",
            params![mode, job_id, claim_token],
        )?;
        if updated != 1 {
            let job = load_job(tx, job_id)?;
            return Err(conflict(job.state, "permission mode was not recorded"));
        }
        Ok(())
    })
}

/// The ACP task is blocked. The database mutex is not held while it waits.
pub fn arm_job_permit(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    pending: &str,
) -> Result<()> {
    if pending.len() > 64 * 1024 {
        return Err(Error::Invalid("permit request is too large".into()));
    }
    with_tx(conn, |tx| {
        let updated = tx.execute(
            "UPDATE jobs SET blocked_reason = 'permission', pending_permit = ?1
             WHERE id = ?2 AND claim_token = ?3",
            params![pending, job_id, claim_token],
        )?;
        if updated != 1 {
            let job = load_job(tx, job_id)?;
            return Err(conflict(job.state, "permit was not armed"));
        }
        Ok(())
    })
}

/// Human answer, stored on the row the waiter already armed. No claim token:
/// `keel permit` is the CLI, and the token is not printed.
pub fn write_permit_answer(conn: &mut Connection, job_id: &str, answer: &str) -> Result<()> {
    if answer.len() > 64 * 1024 {
        return Err(Error::Invalid("permit answer is too large".into()));
    }
    with_tx(conn, |tx| {
        let updated = tx.execute(
            "UPDATE jobs SET pending_permit = ?1
             WHERE id = ?2 AND claim_token IS NOT NULL AND blocked_reason = 'permission'",
            params![answer, job_id],
        )?;
        if updated != 1 {
            let job = load_job(tx, job_id)?;
            return Err(conflict(job.state, "no permission is waiting"));
        }
        Ok(())
    })
}

pub fn read_permit_blob(conn: &Connection, job_id: &str) -> Result<Option<String>> {
    let blob = conn
        .query_row(
            "SELECT pending_permit FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?;
    Ok(blob.flatten())
}

pub fn clear_job_permit(conn: &mut Connection, job_id: &str, claim_token: &str) -> Result<()> {
    with_tx(conn, |tx| {
        tx.execute(
            "UPDATE jobs SET
                blocked_reason = CASE WHEN blocked_reason = 'permission' THEN NULL ELSE blocked_reason END,
                pending_permit = NULL
             WHERE id = ?1 AND claim_token = ?2",
            params![job_id, claim_token],
        )?;
        Ok(())
    })
}

pub fn heartbeat_job(conn: &mut Connection, job_id: &str, claim_token: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let updated = tx.execute(
            "UPDATE jobs
             SET lease_until = strftime('%Y-%m-%dT%H:%M:%SZ','now','+900 seconds')
             WHERE id = ?1 AND claim_token = ?2",
            params![job_id, claim_token],
        )?;
        if updated != 1 {
            let job = load_job(tx, job_id)?;
            return Err(conflict(job.state, "stale or missing claim_token"));
        }
        Ok(())
    })
}

pub fn submit_plan(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    document: &str,
    tree: DetachedWorktree,
) -> Result<()> {
    submit_item_document(
        conn,
        item_id,
        claim_token,
        document,
        tree,
        ItemState::Planning,
        "submit_plan",
    )
}

pub fn submit_revision(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    document: &str,
    tree: DetachedWorktree,
) -> Result<()> {
    submit_item_document(
        conn,
        item_id,
        claim_token,
        document,
        tree,
        ItemState::Revising,
        "submit_revision",
    )
}

fn submit_item_document(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    document: &str,
    tree: DetachedWorktree,
    expected: ItemState,
    kind: &'static str,
) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != expected {
            return Err(conflict(
                item.state,
                format!("submit requires {}", expected.as_str()),
            ));
        }
        match_token(item.claim_token.as_deref(), claim_token, item.state)?;
        check_detached(tree, item.state)?;
        let plan = validate_plan_json(document).map_err(|err| depth_conflict(item.state, err))?;
        let drafts = message_drafts(document)?;
        let (repo, branch) = checkout_from_plan(&item, &plan)?;
        let now = sql_now(tx)?;
        resolve_points(tx, item_id, &plan.resolved_point_ids, &now)?;
        let next = ItemState::AwaitingPlanReview;
        let sql = format!(
            "UPDATE items SET
                state = ?1,
                plan_rev = plan_rev + 1,
                summary = ?2,
                plan_json = ?3,
                repo = ?4,
                target_branch = ?5,
                updated_at = ?6,
                {CLEAR_ITEM_CLAIM_COLS}
             WHERE id = ?7 AND claim_token = ?8"
        );
        let updated = tx.execute(
            &sql,
            params![
                next.as_str(),
                plan.summary,
                document,
                repo,
                branch,
                now,
                item_id,
                claim_token
            ],
        )?;
        if updated != 1 {
            return Err(conflict(item.state, "stale or missing claim_token"));
        }
        store_drafts(tx, item_id, None, "agent", &drafts, &now)?;
        event(
            tx,
            &now,
            WORKER,
            Some(item_id),
            None,
            kind,
            Some(item.state.as_str()),
            Some(next.as_str()),
            None,
        )?;
        Ok(())
    })
}

/// Inserts one open point. Moves `awaiting_plan_review` to `revision_requested`.
/// Any other non-terminal state keeps its state and still records the point.
pub fn note(conn: &mut Connection, item_id: &str, text: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Invalid("note text is empty".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if closed_to_people(tx, item_id, item.state)? {
            return Err(conflict(item.state, "cannot note a terminal item"));
        }
        let now = sql_now(tx)?;
        let id = new_id("p")?;
        tx.execute(
            "INSERT INTO open_points (id, item_id, text, status, created_at)
             VALUES (?1, ?2, ?3, 'open', ?4)",
            params![id, item_id, text, now],
        )?;
        let next = if item.state == ItemState::AwaitingPlanReview {
            ItemState::RevisionRequested
        } else {
            item.state
        };
        if next != item.state {
            set_item_state(tx, item_id, next, &now)?;
        } else {
            tx.execute(
                "UPDATE items SET updated_at = ?1 WHERE id = ?2",
                params![now, item_id],
            )?;
        }
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "note",
            Some(item.state.as_str()),
            Some(next.as_str()),
            Some(&id),
        )?;
        Ok(id)
    })
}

pub fn waive(conn: &mut Connection, item_id: &str, point_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if is_terminal(item.state) {
            return Err(conflict(item.state, "cannot waive a terminal item"));
        }
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM open_points WHERE id = ?1 AND item_id = ?2",
                params![point_id, item_id],
                |row| row.get(0),
            )
            .optional()?;
        match status.as_deref() {
            Some("open") => {}
            Some(_) => return Err(conflict(item.state, "point is not open")),
            None => return Err(Error::NotFound(point_id.to_string())),
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE open_points SET status = 'waived', resolved_at = ?1 WHERE id = ?2",
            params![now, point_id],
        )?;
        let open = open_point_count(tx, item_id)?;
        let next = if open == 0
            && item.state == ItemState::RevisionRequested
            && item.claim_token.is_none()
        {
            ItemState::AwaitingPlanReview
        } else {
            item.state
        };
        if next != item.state {
            set_item_state(tx, item_id, next, &now)?;
        } else {
            tx.execute(
                "UPDATE items SET updated_at = ?1 WHERE id = ?2",
                params![now, item_id],
            )?;
        }
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "waive",
            Some(item.state.as_str()),
            Some(next.as_str()),
            Some(point_id),
        )?;
        Ok(())
    })
}

/// Store a checkout on a code card that does not have one yet.
pub fn set_item_repo(conn: &mut Connection, item_id: &str, repo: &str, branch: &str) -> Result<()> {
    let repo = checked_repo(repo.trim())?;
    let branch = checked_branch(branch.trim())?;
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if is_terminal(item.state) {
            return Err(conflict(item.state, "cannot set a repo on a terminal item"));
        }
        if item.kind == "ops" {
            return Err(conflict(item.state, "ops cards have no repo"));
        }
        if item.repo.as_deref().is_some_and(|path| !path.is_empty()) {
            return Err(conflict(item.state, "repo is already set"));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET repo = ?1, target_branch = ?2, updated_at = ?3 WHERE id = ?4",
            params![repo, branch, now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "set_repo",
            Some(item.state.as_str()),
            Some(item.state.as_str()),
            Some(&repo),
        )?;
        Ok(())
    })
}

/// A plan names a checkout only to fill a blank. An existing repo or branch stays,
/// and what the plan says about it is not checked: a bad value there must not
/// throw away a finished plan.
fn checkout_from_plan(
    item: &Item,
    plan: &PlanDocument,
) -> Result<(Option<String>, Option<String>)> {
    let mut repo = item.repo.clone().filter(|path| !path.is_empty());
    let mut branch = item.target_branch.clone().filter(|name| !name.is_empty());
    if item.kind == "ops" {
        return Ok((repo, branch));
    }
    if repo.is_none() && branch.is_none() && plan.repo.is_some() != plan.branch.is_some() {
        return Err(Error::Invalid(
            "plan repo and branch are set together".into(),
        ));
    }
    if repo.is_none() {
        if let Some(path) = &plan.repo {
            repo = Some(checked_repo(path)?);
        }
    }
    if branch.is_none() {
        if let Some(name) = &plan.branch {
            branch = Some(checked_branch(name)?);
        }
    }
    Ok((repo, branch))
}

/// Pins `base_sha` and inserts the plan's jobs.
/// An empty `jobs` array becomes one leaf titled with the item title.
/// A job with subjobs is a container (depth 1) plus leaves (depth 2).
/// `base_sha` is resolved by the caller; this function does not run git.
pub fn approve(conn: &mut Connection, item_id: &str, base_sha: &str) -> Result<Vec<String>> {
    if base_sha.is_empty() {
        return Err(Error::Invalid("base_sha is empty".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::AwaitingPlanReview {
            return Err(conflict(
                item.state,
                "approve requires awaiting_plan_review",
            ));
        }
        if open_point_count(tx, item_id)? > 0 {
            return Err(conflict(item.state, "approve blocked by an open point"));
        }
        if item.kind == "ops" {
            return approve_ops(tx, item_id, &item);
        }
        if item.repo.as_deref().unwrap_or("").is_empty()
            || item.target_branch.as_deref().unwrap_or("").is_empty()
        {
            return Err(conflict(item.state, "repo and target_branch must be set"));
        }
        let Some(plan_json) = item.plan_json.as_deref() else {
            return Err(conflict(item.state, "plan_json is missing"));
        };
        let plan = validate_plan_json(plan_json).map_err(|err| depth_conflict(item.state, err))?;
        let jobs = if plan.jobs.is_empty() {
            vec![PlanJob {
                title: item.title.clone(),
                acceptance: String::new(),
                kind: "code".into(),
                subjobs: Vec::new(),
            }]
        } else {
            plan.jobs
        };
        let now = sql_now(tx)?;
        // One counter for every row. Leaf ords stay strictly increasing across
        // a container, because merge resumes with `ord > integrate_ord`.
        let mut ord = 0i64;
        let mut ids = Vec::new();
        for job in &jobs {
            let parent = insert_queued_job(
                tx,
                item_id,
                None,
                &job.title,
                &job.acceptance,
                &job.kind,
                1,
                &mut ord,
                base_sha,
                &now,
            )?;
            ids.push(parent.clone());
            for child in &job.subjobs {
                let leaf = insert_queued_job(
                    tx,
                    item_id,
                    Some(&parent),
                    &child.title,
                    &child.acceptance,
                    &child.kind,
                    2,
                    &mut ord,
                    base_sha,
                    &now,
                )?;
                ids.push(leaf);
            }
        }
        tx.execute(
            "UPDATE items SET
                state = 'awaiting_implementation',
                base_sha = ?1,
                updated_at = ?2
             WHERE id = ?3",
            params![base_sha, now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "approve",
            Some(item.state.as_str()),
            Some(ItemState::AwaitingImplementation.as_str()),
            Some(base_sha),
        )?;
        Ok(ids)
    })
}

fn approve_ops(tx: &Transaction, item_id: &str, item: &Item) -> Result<Vec<String>> {
    let Some(plan_json) = item.plan_json.as_deref() else {
        return Err(conflict(item.state, "plan_json is missing"));
    };
    let tools = plan_tools(plan_json)?;
    if tools.is_empty() {
        return Err(conflict(item.state, "ops plan must name tools"));
    }
    let now = sql_now(tx)?;
    set_item_state(tx, item_id, ItemState::Preparing, &now)?;
    event(
        tx,
        &now,
        HUMAN,
        Some(item_id),
        None,
        "approve",
        Some(item.state.as_str()),
        Some(ItemState::Preparing.as_str()),
        None,
    )?;
    Ok(Vec::new())
}

/// Store the dry-run diff and wait for a person. Does not apply the change.
/// `ready: false` still waits here, and approve is refused until a later
/// prepare says it is ready.
pub fn submit_prepare(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    document: &str,
) -> Result<()> {
    let object = result_object(document)?;
    let needs = result_needs(&object)?;
    let diff = if needs.is_empty() {
        result_text(&object, "diff")?
    } else {
        optional_result_str(&object, "diff")?
    };
    let ready = result_bool(&object, "ready")?;
    let summary = if ready && needs.is_empty() {
        None
    } else if needs.is_empty() {
        Some(result_text(&object, "summary")?)
    } else {
        let text = optional_result_str(&object, "summary")?;
        Some(if text.is_empty() {
            "waiting on a manual step".into()
        } else {
            text
        })
    };
    // Absent leaves the card's drafts alone. Present, including an empty
    // array, replaces unsent agent drafts with this list.
    let drafts = optional_message_drafts(&object)?;
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::Preparing {
            return Err(conflict(item.state, "prepare submit requires preparing"));
        }
        match_token(item.claim_token.as_deref(), claim_token, item.state)?;
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET prepare_json = ?1, apply_json = NULL, updated_at = ?2 WHERE id = ?3",
            params![document, now, item_id],
        )?;
        if let Some(drafts) = &drafts {
            discard_unsent_agent_drafts(tx, item_id)?;
            store_drafts(tx, item_id, None, "agent", drafts, &now)?;
        }
        clear_item_claim(
            tx,
            item_id,
            ItemState::AwaitingApproval,
            &now,
            Some(claim_token),
            None,
        )?;
        let detail = clip_detail(summary.as_deref().unwrap_or(&diff));
        event(
            tx,
            &now,
            WORKER,
            Some(item_id),
            None,
            "submit_prepare",
            Some(item.state.as_str()),
            Some(ItemState::AwaitingApproval.as_str()),
            Some(&detail),
        )?;
        Ok(())
    })
}

/// The person accepted the diff. The apply run has not started yet.
/// A dry run that is not `ready` cannot be approved.
pub fn approve_change(conn: &mut Connection, item_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::AwaitingApproval {
            return Err(conflict(item.state, "apply requires awaiting_approval"));
        }
        let prepare_json: Option<String> = tx.query_row(
            "SELECT prepare_json FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        let apply_json: Option<String> = tx.query_row(
            "SELECT apply_json FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        if !needs_steps(prepare_json.as_deref()).is_empty()
            || !needs_steps(apply_json.as_deref()).is_empty()
        {
            return Err(conflict(item.state, "resolve the needs step first"));
        }
        if !dry_run_view(prepare_json.as_deref()).ready {
            return Err(conflict(item.state, "dry run is not ready"));
        }
        let now = sql_now(tx)?;
        set_item_state(tx, item_id, ItemState::Applying, &now)?;
        // One click: the drafts on the card now are the messages this approval
        // covers. They are sent only after a verified apply.
        tx.execute(
            "UPDATE messages SET approved_at = ?1
             WHERE item_id = ?2 AND state = 'draft' AND file_name IS NULL
               AND EXISTS (SELECT 1 FROM items WHERE id = ?2 AND one_click = 1)",
            params![now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "approve_change",
            Some(item.state.as_str()),
            Some(ItemState::Applying.as_str()),
            None,
        )?;
        Ok(())
    })
}

/// `env` from an ops plan, lowercased. Absent or empty is `None`.
pub fn plan_env(document: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(document).ok()?;
    let env = value.get("env")?.as_str()?.trim().to_ascii_lowercase();
    (!env.is_empty()).then_some(env)
}

/// Ops cards in plan review that the daemon may approve on its own: no claim,
/// not already one click, no open point. Returns the id and the plan JSON.
pub fn one_click_candidates(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT id, plan_json FROM items
         WHERE kind = 'ops' AND state = 'awaiting_plan_review' AND one_click = 0
           AND claim_token IS NULL AND plan_json IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM open_points
               WHERE open_points.item_id = items.id AND open_points.status = 'open'
           )
         ORDER BY updated_at, id",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// The daemon approves an ops plan whose env is listed for one click. Prepare
/// only shows the change, so the one person approval is the dry run that follows.
pub fn approve_one_click(conn: &mut Connection, item_id: &str, env: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::AwaitingPlanReview {
            return Err(conflict(item.state, "one click requires ops in awaiting_plan_review"));
        }
        if open_point_count(tx, item_id)? > 0 {
            return Err(conflict(item.state, "one click blocked by an open point"));
        }
        let Some(plan_json) = item.plan_json.as_deref() else {
            return Err(conflict(item.state, "plan_json is missing"));
        };
        if plan_tools(plan_json)?.is_empty() {
            return Err(conflict(item.state, "ops plan must name tools"));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET one_click = 1 WHERE id = ?1",
            params![item_id],
        )?;
        set_item_state(tx, item_id, ItemState::Preparing, &now)?;
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            "one_click",
            Some(item.state.as_str()),
            Some(ItemState::Preparing.as_str()),
            Some(env),
        )?;
        Ok(())
    })
}

pub fn is_one_click(conn: &Connection, item_id: &str) -> Result<bool> {
    let flag: Option<i64> = conn
        .query_row(
            "SELECT one_click FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(flag.unwrap_or(0) != 0)
}

/// Drafts the person approved with the dry run, on one click cards whose apply
/// was verified. The daemon sends these. Oldest first.
pub fn approved_unsent(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.item_id FROM messages m JOIN items i ON i.id = m.item_id
         WHERE i.one_click = 1 AND i.state = 'done'
           AND m.state = 'draft' AND m.file_name IS NULL AND m.approved_at IS NOT NULL
         ORDER BY m.created_at, m.id",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Retry a blocked ops card after the person ran the requested command.
/// No typed note is required. The card returns to `preparing` or `applying`
/// based on which result carried the needs step.
pub fn retry_needs(conn: &mut Connection, item_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::AwaitingApproval {
            return Err(conflict(item.state, "retry needs requires awaiting_approval"));
        }
        if item.claim_token.is_some() {
            return Err(conflict(item.state, "item is claimed"));
        }
        let prepare_json: Option<String> = tx.query_row(
            "SELECT prepare_json FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        let apply_json: Option<String> = tx.query_row(
            "SELECT apply_json FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        let apply_needs = !needs_steps(apply_json.as_deref()).is_empty();
        let prepare_needs = !needs_steps(prepare_json.as_deref()).is_empty();
        if !apply_needs && !prepare_needs {
            return Err(conflict(item.state, "no needs step is waiting"));
        }
        let next = if apply_needs {
            ItemState::Applying
        } else {
            ItemState::Preparing
        };
        if apply_needs {
            tx.execute(
                "UPDATE items SET apply_json = NULL, updated_at = ?1 WHERE id = ?2",
                params![sql_now(tx)?, item_id],
            )?;
        } else {
            tx.execute(
                "UPDATE items SET prepare_json = NULL, updated_at = ?1 WHERE id = ?2",
                params![sql_now(tx)?, item_id],
            )?;
        }
        let now = sql_now(tx)?;
        set_item_state(tx, item_id, next, &now)?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "retry_needs",
            Some(item.state.as_str()),
            Some(next.as_str()),
            Some(if apply_needs { "apply" } else { "prepare" }),
        )?;
        Ok(())
    })
}

/// Send the diff back. The note is what the next prepare run reads.
pub fn reject_change(conn: &mut Connection, item_id: &str, text: &str) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Invalid("reject text is empty".into()));
    }
    if text.chars().count() > 4000 {
        return Err(Error::Invalid("reject text exceeds 4000 characters".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::AwaitingApproval {
            return Err(conflict(item.state, "reject requires awaiting_approval"));
        }
        let now = sql_now(tx)?;
        set_item_state(tx, item_id, ItemState::Preparing, &now)?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "reject_change",
            Some(item.state.as_str()),
            Some(ItemState::Preparing.as_str()),
            Some(text),
        )?;
        Ok(())
    })
}

pub fn submit_apply(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    document: &str,
) -> Result<()> {
    let object = result_object(document)?;
    let needs = result_needs(&object)?;
    let summary = if needs.is_empty() {
        result_text(&object, "summary")?
    } else {
        let text = optional_result_str(&object, "summary")?;
        if text.is_empty() {
            "waiting on a manual step".into()
        } else {
            text
        }
    };
    let applied = result_bool(&object, "applied")?;
    if applied && !needs.is_empty() {
        return Err(Error::Invalid(
            "applied true cannot carry needs steps".into(),
        ));
    }
    let verify = result_verify(&object)?;
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::Applying {
            return Err(conflict(item.state, "apply submit requires applying"));
        }
        match_token(item.claim_token.as_deref(), claim_token, item.state)?;
        let one_click: i64 = tx.query_row(
            "SELECT one_click FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        // A one click card is done only when apply read the change back and it
        // matched the approved dry run. Its approved drafts are sent after that.
        let mut summary = summary.clone();
        let verified = match &verify {
            Some((true, _)) => true,
            Some((false, detail)) => {
                summary = format!("verify failed: {detail}");
                false
            }
            None if one_click != 0 && applied => {
                summary = format!("apply did not verify the change: {summary}");
                false
            }
            None => true,
        };
        let landed = applied && needs.is_empty() && verified;
        let next = if landed {
            ItemState::Done
        } else {
            ItemState::AwaitingApproval
        };
        let drafts = apply_drafts(tx, item_id, landed, &object)?;
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET apply_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![document, now, item_id],
        )?;
        store_drafts(tx, item_id, None, "agent", &drafts, &now)?;
        clear_item_claim(tx, item_id, next, &now, Some(claim_token), None)?;
        let detail = clip_detail(&summary);
        event(
            tx,
            &now,
            WORKER,
            Some(item_id),
            None,
            "submit_apply",
            Some(item.state.as_str()),
            Some(next.as_str()),
            Some(&detail),
        )?;
        Ok(())
    })
}

/// `reply` or `messages` is required only when this apply landed and the item has a target.
/// Both become drafts. Nothing is written to the outbox here.
/// Optional `verify: {ok, detail}` on an apply result. `detail` is required when ok is false.
fn result_verify(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<(bool, String)>> {
    let Some(value) = object.get("verify") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(verify) = value.as_object() else {
        return Err(Error::Invalid("result verify must be an object".into()));
    };
    let ok = verify
        .get("ok")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| Error::Invalid("result verify.ok must be true or false".into()))?;
    let detail = verify
        .get("detail")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !ok && detail.is_empty() {
        return Err(Error::Invalid("result verify.detail is empty".into()));
    }
    Ok(Some((ok, detail)))
}

fn apply_drafts(
    tx: &Transaction,
    item_id: &str,
    applied: bool,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<MessageDraft>> {
    if !applied {
        return Ok(Vec::new());
    }
    let target: Option<String> = tx.query_row(
        "SELECT reply_target FROM items WHERE id = ?1",
        params![item_id],
        |row| row.get(0),
    )?;
    let reply = optional_result_str(object, "reply")?;
    let mut drafts = message_drafts_from(object)?;
    let approved: i64 = tx.query_row(
        "SELECT COUNT(*) FROM messages
         WHERE item_id = ?1 AND state = 'draft' AND approved_at IS NOT NULL",
        params![item_id],
        |row| row.get(0),
    )?;
    if target.is_some() && reply.is_empty() && drafts.is_empty() && approved == 0 {
        return Err(Error::Invalid("result reply is empty".into()));
    }
    if target.is_some() && !reply.is_empty() {
        drafts.insert(
            0,
            MessageDraft {
                text: reply,
                target_json: None,
                mentions: Vec::new(),
            },
        );
    }
    Ok(drafts)
}

#[derive(Clone)]
struct MessageDraft {
    text: String,
    target_json: Option<String>,
    mentions: Vec<(String, String)>,
}

pub(crate) struct CardMessage {
    pub id: String,
    pub text: String,
    pub state: String,
    pub target_json: String,
    pub mention_name: Option<String>,
    pub error: Option<String>,
}

pub struct NewMessage {
    pub text: String,
    pub target_json: Option<String>,
    /// Explicit people. Empty means the sender, when they are a person, at send time.
    pub mentions: Vec<(String, String)>,
}

pub(crate) struct PreparedSend {
    pub item_id: String,
    pub file_name: String,
    pub document: serde_json::Value,
    pub sent: String,
    /// Recipient and time live on the event. This string has no message body.
    pub detail: String,
}

const STUCK_BLOCK: &str = "a message to this conversation is stuck";

pub(crate) fn is_stuck_block(err: &Error) -> bool {
    matches!(err, Error::Conflict { message, .. } if message == STUCK_BLOCK)
}

fn message_drafts(document: &str) -> Result<Vec<MessageDraft>> {
    message_drafts_from(&result_object(document)?)
}

/// `None` when `messages` is omitted. An empty array is present and clears drafts.
fn optional_message_drafts(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<Vec<MessageDraft>>> {
    match object.get("messages") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(_) => Ok(Some(message_drafts_from(object)?)),
    }
}

/// Agent drafts still on the card, not yet handed to the outbox. A person's
/// draft, a queued message, and a job's own draft stay.
fn discard_unsent_agent_drafts(tx: &Transaction, item_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE messages SET state = 'discarded'
         WHERE item_id = ?1 AND job_id IS NULL AND author = 'agent'
           AND state = 'draft' AND file_name IS NULL",
        params![item_id],
    )?;
    Ok(())
}

/// `mentions` is the list the flow posts. `mention` is the older single person.
/// The list requires an Entra id. The single object does not, so a stored sender-shaped id still drafts.
/// A draft's `to`: a reply object, or a bare Teams chat id (`19:...`). When the
/// sender is missing, the first mention is the sender, so the label and the
/// default mention name the person the draft is for.
fn draft_to(value: &serde_json::Value, mentions: &[(String, String)]) -> Result<serde_json::Value> {
    let mut target = match value {
        serde_json::Value::String(chat) => {
            let chat = chat.trim();
            if !chat.starts_with("19:") {
                return Err(Error::Invalid(
                    "message to is a Teams chat id (19:...) or a reply object".into(),
                ));
            }
            serde_json::json!({ "kind": "chat", "chatId": chat })
        }
        serde_json::Value::Object(_) => value.clone(),
        _ => return Err(Error::Invalid("message to is a Teams chat id (19:...) or a reply object".into())),
    };
    let obj = target.as_object_mut().expect("object");
    if !obj.contains_key("senderId") {
        let Some((id, name)) = mentions.first() else {
            return Err(Error::Invalid(
                "a message to a new chat needs mentions naming who it is for".into(),
            ));
        };
        obj.insert("senderId".into(), serde_json::json!(id));
        obj.insert("senderName".into(), serde_json::json!(name));
        obj.insert("senderKind".into(), serde_json::json!("person"));
    }
    Ok(target)
}

fn draft_mentions(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<(String, String)>> {
    let has_one = match obj.get("mention") {
        None | Some(serde_json::Value::Null) => false,
        Some(_) => true,
    };
    let has_list = match obj.get("mentions") {
        None | Some(serde_json::Value::Null) => false,
        Some(_) => true,
    };
    if has_one && has_list {
        return Err(Error::Invalid("use mention or mentions, not both".into()));
    }
    if has_list {
        let entries = obj
            .get("mentions")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| Error::Invalid("mentions must be an array".into()))?;
        let mut mentions = Vec::with_capacity(entries.len());
        for entry in entries {
            let mention = entry
                .as_object()
                .ok_or_else(|| Error::Invalid("mention must be an object".into()))?;
            for key in mention.keys() {
                if key != "id" && key != "name" {
                    return Err(Error::Invalid(format!("unknown mention field {key}")));
                }
            }
            let id = mention
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let name = mention
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            crate::teams::mention_entra(&id, &name)?;
            crate::teams::push_mention(&mut mentions, id, name)?;
        }
        return Ok(mentions);
    }
    match obj.get("mention") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Object(mention)) => {
            let id = mention
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let name = mention
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            crate::teams::mention_pair(&id, &name)?;
            Ok(vec![(id, name)])
        }
        Some(_) => Err(Error::Invalid("mention must be an object".into())),
    }
}

fn message_drafts_from(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<MessageDraft>> {
    let Some(value) = object.get("messages") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value
        .as_array()
        .ok_or_else(|| Error::Invalid("messages must be an array".into()))?;
    let mut drafts = Vec::with_capacity(entries.len());
    for entry in entries {
        let obj = entry
            .as_object()
            .ok_or_else(|| Error::Invalid("message must be an object".into()))?;
        for key in obj.keys() {
            if !matches!(key.as_str(), "text" | "to" | "mention" | "mentions" | "why") {
                return Err(Error::Invalid(format!("unknown message field {key}")));
            }
        }
        let text = obj
            .get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| Error::Invalid("message text is required".into()))?
            .to_string();
        let mentions = draft_mentions(obj)?;
        let target_json = match obj.get("to") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let target = crate::teams::parse_reply_to(&draft_to(value, &mentions)?)?;
                Some(crate::teams::target_json(&target))
            }
        };
        drafts.push(MessageDraft {
            text,
            target_json,
            mentions,
        });
    }
    Ok(drafts)
}

fn draft_body(raw: &str) -> Result<String> {
    let text = raw.trim();
    let _ = crate::teams::sent_text(text)?;
    Ok(text.to_string())
}

fn store_drafts(
    tx: &Transaction,
    item_id: &str,
    job_id: Option<&str>,
    author: &str,
    drafts: &[MessageDraft],
    now: &str,
) -> Result<Vec<String>> {
    if drafts.is_empty() {
        return Ok(Vec::new());
    }
    let default_target: Option<String> = tx.query_row(
        "SELECT reply_target FROM items WHERE id = ?1",
        params![item_id],
        |row| row.get(0),
    )?;
    let mut ids = Vec::with_capacity(drafts.len());
    for draft in drafts {
        let target = match &draft.target_json {
            Some(json) => json.clone(),
            None => default_target
                .clone()
                .ok_or_else(|| Error::Invalid("message needs a recipient".into()))?,
        };
        crate::teams::parse_stored(&target)?;
        let text = draft_body(&draft.text)?;
        for (mention_id, mention_name) in &draft.mentions {
            crate::teams::mention_pair(mention_id, mention_name)?;
        }
        let (first_id, first_name) = match draft.mentions.first() {
            Some((id, name)) => (Some(id.clone()), Some(name.clone())),
            None => (None, None),
        };
        let mentions_json = mentions_column(&draft.mentions)?;
        let id = new_id("m")?;
        tx.execute(
            "INSERT INTO messages (
                id, item_id, job_id, target_json, text, state, author, created_at,
                mention_id, mention_name, mentions_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'draft', ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                item_id,
                job_id,
                target,
                text,
                author,
                now,
                first_id,
                first_name,
                mentions_json
            ],
        )?;
        ids.push(id);
    }
    Ok(ids)
}

pub fn create_message(conn: &mut Connection, item_id: &str, message: NewMessage) -> Result<String> {
    let draft = MessageDraft {
        text: message.text,
        target_json: message.target_json,
        mentions: message.mentions,
    };
    with_tx(conn, |tx| {
        let exists: Option<String> = tx
            .query_row(
                "SELECT id FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(Error::NotFound(item_id.to_string()));
        }
        let now = sql_now(tx)?;
        let ids = store_drafts(tx, item_id, None, HUMAN, &[draft], &now)?;
        ids.into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("message was not stored".into()))
    })
}

pub(crate) fn list_messages(conn: &Connection, item_id: &str) -> Result<Vec<CardMessage>> {
    let mut stmt = conn.prepare(
        "SELECT id, text, state, target_json, mention_name, error, mentions_json
         FROM messages
         WHERE item_id = ?1 AND state != 'discarded'
         ORDER BY created_at, id",
    )?;
    let mapped = stmt.query_map(params![item_id], |row| {
        let mention_name: Option<String> = row.get(4)?;
        let mentions_json: Option<String> = row.get(6)?;
        Ok(CardMessage {
            id: row.get(0)?,
            text: row.get(1)?,
            state: row.get(2)?,
            target_json: row.get(3)?,
            mention_name: mention_label(mentions_json.as_deref(), mention_name),
            error: row.get(5)?,
        })
    })?;
    let mut messages = Vec::new();
    for message in mapped {
        messages.push(message?);
    }
    Ok(messages)
}

pub(crate) fn job_has_open_messages(conn: &Connection, job_id: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM messages
         WHERE job_id = ?1 AND state IN ('draft', 'queued', 'stuck')",
        params![job_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Check a draft and build the file. The row stays a draft until [`commit_send`].
pub(crate) fn prepare_send(
    conn: &Connection,
    message_id: &str,
    text: Option<&str>,
) -> Result<PreparedSend> {
    let (
        item_id,
        state_name,
        stored,
        target_json,
        mention_id,
        mention_name,
        file_name,
        mentions_json,
    ): (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT item_id, state, text, target_json, mention_id, mention_name, file_name, mentions_json
             FROM messages WHERE id = ?1",
            params![message_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(message_id.to_string()))?;
    if state_name != "draft" || file_name.is_some() {
        return Err(conflict(state_name.as_str(), send_conflict(&state_name)));
    }
    let raw = text.unwrap_or(stored.as_str());
    let sent = crate::teams::sent_text(raw)?;
    let target = crate::teams::parse_stored(&target_json)?;
    let stored_mentions = stored_mentions(
        mentions_json.as_deref(),
        mention_id.as_deref(),
        mention_name.as_deref(),
    )?;
    let auto = if stored_mentions.is_empty() && target.sender_kind == "person" {
        vec![(target.sender_id.clone(), target.sender_name.clone())]
    } else {
        stored_mentions
    };
    let mention_refs: Vec<(&str, &str)> = auto
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str()))
        .collect();
    if conversation_blocked(conn, &target)? {
        return Err(conflict("draft", STUCK_BLOCK));
    }
    let file_name = crate::teams::message_file_name(&item_id, message_id)?;
    let document = crate::teams::outbox_document(&target, &sent, &mention_refs)?;
    let detail = format!("queued {}", crate::teams::conversation_key(&target));
    Ok(PreparedSend {
        item_id,
        file_name,
        document,
        sent,
        detail,
    })
}

fn send_conflict(state_name: &str) -> &'static str {
    match state_name {
        "queued" | "delivered" | "stuck" => "message already sent",
        "discarded" => "message was discarded",
        _ => "message is not a draft",
    }
}

fn mentions_column(mentions: &[(String, String)]) -> Result<Option<String>> {
    if mentions.is_empty() {
        return Ok(None);
    }
    let listed: Vec<serde_json::Value> = mentions
        .iter()
        .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
        .collect();
    serde_json::to_string(&listed)
        .map(Some)
        .map_err(|_| Error::Invalid("mentions are not JSON".into()))
}

fn mention_label(mentions_json: Option<&str>, mention_name: Option<String>) -> Option<String> {
    if let Some(raw) = mentions_json
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
            if let Some(entries) = value.as_array() {
                let names: Vec<&str> = entries
                    .iter()
                    .filter_map(|entry| entry.get("name").and_then(|name| name.as_str()))
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .collect();
                if !names.is_empty() {
                    return Some(names.join(", "));
                }
            }
        }
    }
    mention_name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

fn stored_mentions(
    mentions_json: Option<&str>,
    mention_id: Option<&str>,
    mention_name: Option<&str>,
) -> Result<Vec<(String, String)>> {
    if let Some(raw) = mentions_json
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|_| Error::Invalid("mentions are not JSON".into()))?;
        let entries = value
            .as_array()
            .ok_or_else(|| Error::Invalid("mentions must be an array".into()))?;
        let mut mentions = Vec::with_capacity(entries.len());
        for entry in entries {
            let obj = entry
                .as_object()
                .ok_or_else(|| Error::Invalid("mention must be an object".into()))?;
            let id = obj
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let name = obj
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            crate::teams::mention_pair(id, name)?;
            crate::teams::push_mention(&mut mentions, id.to_string(), name.to_string())?;
        }
        return Ok(mentions);
    }
    match mention_override(mention_id, mention_name)? {
        Some((id, name)) => Ok(vec![(id.to_string(), name.to_string())]),
        None => Ok(Vec::new()),
    }
}

fn mention_override<'a>(
    id: Option<&'a str>,
    name: Option<&'a str>,
) -> Result<Option<(&'a str, &'a str)>> {
    match (
        id.map(str::trim).filter(|value| !value.is_empty()),
        name.map(str::trim).filter(|value| !value.is_empty()),
    ) {
        (None, None) => Ok(None),
        (Some(id), Some(name)) => {
            crate::teams::mention_pair(id, name)?;
            Ok(Some((id, name)))
        }
        _ => Err(Error::Invalid("mention needs an id and a name".into())),
    }
}

fn conversation_blocked(conn: &Connection, target: &crate::teams::ReplyTarget) -> Result<bool> {
    let key = crate::teams::conversation_key(target);
    let mut stmt = conn.prepare("SELECT target_json FROM messages WHERE state = 'stuck'")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        let json = row?;
        if let Ok(other) = crate::teams::parse_stored(&json) {
            if crate::teams::conversation_key(&other) == key {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The file is already in the outbox. This only records that, and it does not rewrite the file.
pub(crate) fn commit_send(
    conn: &mut Connection,
    message_id: &str,
    prepared: &PreparedSend,
) -> Result<String> {
    with_tx(conn, |tx| {
        let (item_id, state_name, target_json, file_name): (
            String,
            String,
            String,
            Option<String>,
        ) = tx
            .query_row(
                "SELECT item_id, state, target_json, file_name FROM messages WHERE id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(message_id.to_string()))?;
        if item_id != prepared.item_id {
            return Err(Error::NotFound(message_id.to_string()));
        }
        if state_name != "draft" || file_name.is_some() {
            return Err(conflict(state_name.as_str(), send_conflict(&state_name)));
        }
        let target = crate::teams::parse_stored(&target_json)?;
        if conversation_blocked(tx, &target)? {
            return Err(conflict(state_name.as_str(), STUCK_BLOCK));
        }
        if !crate::teams::safe_file_name(&prepared.file_name) {
            return Err(Error::Invalid("message file name is invalid".into()));
        }
        let now = sql_now(tx)?;
        let updated = tx.execute(
            "UPDATE messages
             SET state = 'queued', text = ?1, file_name = ?2, queued_at = ?3, error = NULL
             WHERE id = ?4 AND state = 'draft' AND file_name IS NULL",
            params![prepared.sent, prepared.file_name, now, message_id],
        )?;
        if updated != 1 {
            return Err(conflict(state_name.as_str(), "message already sent"));
        }
        event(
            tx,
            &now,
            HUMAN,
            Some(&item_id),
            None,
            "reply",
            Some("draft"),
            Some("queued"),
            Some(&prepared.detail),
        )?;
        Ok(item_id)
    })
}

pub fn discard_message(conn: &mut Connection, message_id: &str) -> Result<String> {
    with_tx(conn, |tx| {
        let (item_id, state_name): (String, String) = tx
            .query_row(
                "SELECT item_id, state FROM messages WHERE id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(message_id.to_string()))?;
        if state_name != "draft" {
            return Err(conflict(state_name.as_str(), send_conflict(&state_name)));
        }
        let now = sql_now(tx)?;
        let updated = tx.execute(
            "UPDATE messages SET state = 'discarded' WHERE id = ?1 AND state = 'draft'",
            params![message_id],
        )?;
        if updated != 1 {
            return Err(conflict(state_name.as_str(), "message is not a draft"));
        }
        event(
            tx,
            &now,
            HUMAN,
            Some(&item_id),
            None,
            "discard",
            Some("draft"),
            Some("discarded"),
            Some("discarded"),
        )?;
        Ok(item_id)
    })
}

/// A queued or stuck file that is gone was posted. A queued file that is still there
/// after `stuck_after` is stuck. A stuck file that later disappears is delivered.
/// A missing outbox is not delivery.
pub fn sweep_delivery(
    conn: &mut Connection,
    outbox: &Path,
    stuck_after: Duration,
) -> Result<Vec<String>> {
    if !outbox.is_dir() {
        return Ok(Vec::new());
    }
    with_tx(conn, |tx| {
        let mut stmt = tx.prepare(
            "SELECT id, item_id, job_id, state, file_name, queued_at
             FROM messages
             WHERE state IN ('queued', 'stuck') AND file_name IS NOT NULL",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut rows = Vec::new();
        for row in mapped {
            rows.push(row?);
        }
        drop(stmt);
        let now = sql_now(tx)?;
        let mut items = BTreeSet::new();
        let mut jobs = BTreeSet::new();
        let limit = i64::try_from(stuck_after.as_secs()).unwrap_or(i64::MAX);
        for (id, item_id, job_id, state_name, file_name, queued_at) in rows {
            if !crate::teams::safe_file_name(&file_name) {
                continue;
            }
            let path = outbox.join(&file_name);
            if !path.exists() {
                tx.execute(
                    "UPDATE messages
                     SET state = 'delivered', delivered_at = ?1, error = NULL
                     WHERE id = ?2 AND state IN ('queued', 'stuck')",
                    params![now, id],
                )?;
                event(
                    tx,
                    &now,
                    DAEMON,
                    Some(&item_id),
                    job_id.as_deref(),
                    "delivered",
                    Some(&state_name),
                    Some("delivered"),
                    Some("delivered"),
                )?;
                items.insert(item_id);
                if let Some(job_id) = job_id {
                    jobs.insert(job_id);
                }
            } else if state_name == "queued" {
                if queued_age(tx, queued_at.as_deref())?.is_some_and(|age| age >= limit) {
                    tx.execute(
                        "UPDATE messages SET state = 'stuck', error = ?1
                         WHERE id = ?2 AND state = 'queued'",
                        params!["check the flow's run history", id],
                    )?;
                    event(
                        tx,
                        &now,
                        DAEMON,
                        Some(&item_id),
                        job_id.as_deref(),
                        "stuck",
                        Some("queued"),
                        Some("stuck"),
                        Some("check the flow's run history"),
                    )?;
                    items.insert(item_id);
                }
            }
        }
        for job_id in jobs {
            finish_delivered_job(tx, &job_id, &now)?;
        }
        Ok(items.into_iter().collect())
    })
}

fn queued_age(tx: &Transaction, queued_at: Option<&str>) -> Result<Option<i64>> {
    let Some(queued_at) = queued_at else {
        return Ok(None);
    };
    let age: Option<i64> = tx.query_row(
        "SELECT CAST(strftime('%s','now') AS INTEGER)
              - CAST(strftime('%s', replace(?1, 'Z', '')) AS INTEGER)",
        params![queued_at],
        |row| row.get(0),
    )?;
    Ok(age)
}

fn finish_delivered_job(tx: &Transaction, job_id: &str, now: &str) -> Result<()> {
    let job = match load_job(tx, job_id) {
        Ok(job) => job,
        Err(Error::NotFound(_)) => return Ok(()),
        Err(err) => return Err(err),
    };
    if job.state != JobState::AwaitingAccept || job_kind_of(tx, job_id)? != "manual" {
        return Ok(());
    }
    let open: i64 = tx.query_row(
        "SELECT COUNT(*) FROM messages
         WHERE job_id = ?1 AND state IN ('draft', 'queued', 'stuck')",
        params![job_id],
        |row| row.get(0),
    )?;
    if open != 0 {
        return Ok(());
    }
    let delivered: i64 = tx.query_row(
        "SELECT COUNT(*) FROM messages WHERE job_id = ?1 AND state = 'delivered'",
        params![job_id],
        |row| row.get(0),
    )?;
    if delivered == 0 {
        return Ok(());
    }
    set_job_state(tx, job_id, JobState::Accepted, now)?;
    event(
        tx,
        now,
        DAEMON,
        Some(&job.item_id),
        Some(job_id),
        "accept",
        Some(job.state.as_str()),
        Some(JobState::Accepted.as_str()),
        Some("delivered"),
    )?;
    promote_containers(tx, job_id, now)?;
    promote_item_if_all_accepted(tx, &job.item_id, now)?;
    Ok(())
}

/// Bring a finished ops item back to prepare. A code item that merged stays merged.
pub fn reopen_item(conn: &mut Connection, item_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.kind != "ops" || item.state != ItemState::Done {
            return Err(conflict(item.state, "reopen requires a done ops item"));
        }
        if item.claim_token.is_some() {
            return Err(conflict(item.state, "item is claimed"));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET apply_json = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, item_id],
        )?;
        set_item_state(tx, item_id, ItemState::Preparing, &now)?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "reopen",
            Some(item.state.as_str()),
            Some(ItemState::Preparing.as_str()),
            None,
        )?;
        Ok(())
    })
}

fn clip_detail(text: &str) -> String {
    let mut out: String = text.chars().take(500).collect();
    if text.chars().count() > 500 {
        out.push('…');
    }
    out
}

fn result_object(document: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    if document.len() > DOC_MAX {
        return Err(Error::Invalid("document exceeds 256 KiB".into()));
    }
    let value: serde_json::Value = serde_json::from_str(document)
        .map_err(|err| Error::Invalid(format!("result is not JSON: {err}")))?;
    match value {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(Error::Invalid("result must be a JSON object".into())),
    }
}

fn result_text(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Error::Invalid(format!("result {key} is empty")))
}

fn result_bool(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<bool> {
    match object.get(key) {
        Some(serde_json::Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(Error::Invalid(format!(
            "result {key} must be true or false"
        ))),
        None => Err(Error::Invalid(format!("result {key} is missing"))),
    }
}

/// What the board shows from a prepare result. Missing or non-boolean `ready`
/// is not ready, so an old dry run cannot be approved by accident.
pub struct DryRunView {
    pub diff: Option<String>,
    pub ready: bool,
    pub summary: Option<String>,
}

pub fn dry_run_view(document: Option<&str>) -> DryRunView {
    let Some(document) = document else {
        return DryRunView {
            diff: None,
            ready: false,
            summary: None,
        };
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(document) else {
        return DryRunView {
            diff: None,
            ready: false,
            summary: None,
        };
    };
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    DryRunView {
        diff: text("diff"),
        ready: value.get("ready").and_then(serde_json::Value::as_bool) == Some(true),
        summary: text("summary"),
    }
}

/// One manual step a prepare/apply result says is blocking it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsStep {
    pub label: String,
    pub command: String,
    pub check: String,
}

/// Parse the optional `needs` array from a result document.
pub fn needs_steps(document: Option<&str>) -> Vec<NeedsStep> {
    let Some(document) = document else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(document) else {
        return Vec::new();
    };
    let Some(entries) = value.get("needs").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let label = entry.get("label").and_then(serde_json::Value::as_str)?.trim();
            let command = entry
                .get("command")
                .and_then(serde_json::Value::as_str)?
                .trim();
            if label.is_empty() || command.is_empty() {
                return None;
            }
            let check = entry
                .get("check")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            Some(NeedsStep {
                label: label.to_string(),
                command: command.to_string(),
                check,
            })
        })
        .collect()
}

fn result_needs(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<NeedsStep>> {
    let Some(value) = object.get("needs") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value
        .as_array()
        .ok_or_else(|| Error::Invalid("result needs must be an array".into()))?;
    if entries.len() > 10 {
        return Err(Error::Invalid("result needs has more than 10 steps".into()));
    }
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let label = entry
            .get("label")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| Error::Invalid("needs label is empty".into()))?;
        let command = entry
            .get("command")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| Error::Invalid("needs command is empty".into()))?;
        if label.chars().count() > 200 || command.chars().count() > 2000 {
            return Err(Error::Invalid("needs step is too long".into()));
        }
        let check = match entry.get("check") {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(serde_json::Value::String(text)) => text.trim().to_string(),
            Some(_) => return Err(Error::Invalid("needs check must be a string".into())),
        };
        if check.chars().count() > 2000 {
            return Err(Error::Invalid("needs check is too long".into()));
        }
        out.push(NeedsStep {
            label: label.to_string(),
            command: command.to_string(),
            check,
        });
    }
    Ok(out)
}

/// Summary and optional skip reason from a findings or manual result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenResult {
    pub summary: String,
    pub skipped: String,
}

/// `findings` and a code job with no commit need a summary or a skip reason.
/// `manual` needs a summary. `skipped` does not close a manual job.
pub fn written_result(document: &str, kind: &str) -> Result<WrittenResult> {
    let object = result_object(document)?;
    let summary = optional_result_str(&object, "summary")?;
    let skipped = optional_result_str(&object, "skipped")?;
    match kind {
        "findings" | "code" => {
            if summary.is_empty() && skipped.is_empty() {
                let label = if kind == "code" {
                    "no-change result"
                } else {
                    "findings result"
                };
                return Err(Error::Invalid(format!(
                    "{label} needs a summary or skipped"
                )));
            }
        }
        "manual" => {
            if summary.is_empty() {
                return Err(Error::Invalid("manual result needs a summary".into()));
            }
        }
        _ => {
            return Err(Error::Invalid(
                "result is only for findings, code, or manual".into(),
            ));
        }
    }
    Ok(WrittenResult { summary, skipped })
}

/// One line for the card and the board. Empty when the JSON has neither field.
pub fn written_outcome(document: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(document).ok()?;
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("")
            .to_string()
    };
    let summary = text("summary");
    let skipped = text("skipped");
    let line = match (summary.is_empty(), skipped.is_empty()) {
        (true, true) => return None,
        (false, true) => summary,
        (true, false) => format!("skipped: {skipped}"),
        (false, false) => format!("{summary} — skipped: {skipped}"),
    };
    Some(clip_detail(&line))
}

fn optional_result_str(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(text)) => Ok(text.trim().to_string()),
        Some(_) => Err(Error::Invalid(format!("result {key} must be a string"))),
    }
}

/// The reason from an apply result that did not land. A missing flag is not a failure note.
pub fn apply_failure_summary(document: Option<&str>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(document?).ok()?;
    if value.get("applied").and_then(serde_json::Value::as_bool) == Some(true) {
        // Applied but held back: the read-back did not match the approved dry
        // run, or a one click apply did not check it.
        return match value.get("verify") {
            Some(verify) if verify.get("ok").and_then(serde_json::Value::as_bool) == Some(false) => {
                let detail = verify
                    .get("detail")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim();
                Some(format!("applied, but verify failed: {detail}"))
            }
            Some(verify) if verify.get("ok").and_then(serde_json::Value::as_bool) == Some(true) => None,
            _ => Some("applied, but the change was not verified".into()),
        };
    }
    if value.get("applied").and_then(serde_json::Value::as_bool) != Some(false) {
        return None;
    }
    value
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Tool names from a plan. Code plans may omit the array. Ops may not.
pub fn plan_tools(document: &str) -> Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(document)
        .map_err(|err| Error::Invalid(format!("plan is not JSON: {err}")))?;
    let Some(object) = value.as_object() else {
        return Err(Error::Invalid("plan must be a JSON object".into()));
    };
    match object.get("tools") {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(entries)) => {
            let mut tools = Vec::with_capacity(entries.len());
            for entry in entries {
                let tool = entry
                    .as_str()
                    .ok_or_else(|| Error::Invalid("tool must be a string".into()))?;
                if tool.is_empty()
                    || tool.chars().any(|ch| ch.is_control() || ch == '\'')
                    || tool.starts_with('-')
                {
                    return Err(Error::Invalid(format!("refusing tool {tool}")));
                }
                tools.push(tool.to_string());
            }
            Ok(tools)
        }
        Some(_) => Err(Error::Invalid("tools must be an array".into())),
    }
}

pub fn submit_implement(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    diff_ref: &str,
    tree: ImplementWorktree,
) -> Result<()> {
    if diff_ref.is_empty() {
        return Err(Error::Invalid("diff_ref is empty".into()));
    }
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Implementing {
            return Err(conflict(
                job.state,
                "implement submit requires implementing",
            ));
        }
        match_token(job.claim_token.as_deref(), claim_token, job.state)?;
        if !tree.clean {
            return Err(conflict(job.state, "worktree is dirty"));
        }
        if !tree.on_branch {
            return Err(conflict(job.state, "HEAD is not on the job branch"));
        }
        if tree.head_is_base {
            return Err(conflict(job.state, "HEAD equals base_sha"));
        }
        let now = sql_now(tx)?;
        let next = JobState::ReadyForReview;
        let sql = format!(
            "UPDATE jobs SET
                state = ?1,
                diff_ref = ?2,
                updated_at = ?3,
                {CLEAR_JOB_LEASE_COLS}
             WHERE id = ?4 AND claim_token = ?5"
        );
        let updated = tx.execute(
            &sql,
            params![next.as_str(), diff_ref, now, job_id, claim_token],
        )?;
        if updated != 1 {
            return Err(conflict(job.state, "stale or missing claim_token"));
        }
        event(
            tx,
            &now,
            WORKER,
            Some(&job.item_id),
            Some(job_id),
            "submit_implement",
            Some(job.state.as_str()),
            Some(next.as_str()),
            Some(diff_ref),
        )?;
        Ok(())
    })
}

fn unchanged_tree(tree: ImplementWorktree, state: JobState) -> Result<()> {
    if !tree.clean {
        return Err(conflict(state, "worktree is dirty"));
    }
    if !tree.on_branch {
        return Err(conflict(state, "HEAD is not on the job branch"));
    }
    if !tree.head_is_base {
        return Err(conflict(state, "HEAD moved"));
    }
    Ok(())
}

fn job_kind_of(tx: &Transaction, job_id: &str) -> Result<String> {
    let kind: String = tx.query_row(
        "SELECT COALESCE(kind, 'code') FROM jobs WHERE id = ?1",
        params![job_id],
        |row| row.get(0),
    )?;
    Ok(match kind.as_str() {
        "findings" | "manual" => kind,
        _ => "code".into(),
    })
}

/// A findings job wrote its result and did not commit. Accepted, not reviewed.
pub fn submit_findings(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    result_json: &str,
    tree: ImplementWorktree,
) -> Result<()> {
    let written = written_result(result_json, "findings")?;
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Implementing {
            return Err(conflict(job.state, "findings submit requires implementing"));
        }
        match_token(job.claim_token.as_deref(), claim_token, job.state)?;
        if job_kind_of(tx, job_id)? != "findings" {
            return Err(conflict(job.state, "job is not findings"));
        }
        unchanged_tree(tree, job.state)?;
        let now = sql_now(tx)?;
        let next = JobState::Accepted;
        let detail = if written.skipped.is_empty() {
            "no change".to_string()
        } else {
            clip_detail(&written.skipped)
        };
        let sql = format!(
            "UPDATE jobs SET
                state = ?1,
                result_json = ?2,
                updated_at = ?3,
                {CLEAR_JOB_LEASE_COLS}
             WHERE id = ?4 AND claim_token = ?5"
        );
        let updated = tx.execute(
            &sql,
            params![next.as_str(), result_json, now, job_id, claim_token],
        )?;
        if updated != 1 {
            return Err(conflict(job.state, "stale or missing claim_token"));
        }
        event(
            tx,
            &now,
            WORKER,
            Some(&job.item_id),
            Some(job_id),
            "submit_findings",
            Some(job.state.as_str()),
            Some(next.as_str()),
            Some(&detail),
        )?;
        promote_containers(tx, job_id, &now)?;
        promote_item_if_all_accepted(tx, &job.item_id, &now)?;
        Ok(())
    })
}

/// A code job looked and had nothing to commit. Accepted, not reviewed.
/// A commit still goes through [`submit_implement`].
pub fn submit_no_change(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    result_json: &str,
    tree: ImplementWorktree,
) -> Result<()> {
    let written = written_result(result_json, "code")?;
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Implementing {
            return Err(conflict(
                job.state,
                "no-change submit requires implementing",
            ));
        }
        match_token(job.claim_token.as_deref(), claim_token, job.state)?;
        if job_kind_of(tx, job_id)? != "code" {
            return Err(conflict(job.state, "job is not code"));
        }
        unchanged_tree(tree, job.state)?;
        let now = sql_now(tx)?;
        let next = JobState::Accepted;
        let detail = if written.skipped.is_empty() {
            "no change".to_string()
        } else {
            clip_detail(&written.skipped)
        };
        let sql = format!(
            "UPDATE jobs SET
                state = ?1,
                result_json = ?2,
                updated_at = ?3,
                {CLEAR_JOB_LEASE_COLS}
             WHERE id = ?4 AND claim_token = ?5"
        );
        let updated = tx.execute(
            &sql,
            params![next.as_str(), result_json, now, job_id, claim_token],
        )?;
        if updated != 1 {
            return Err(conflict(job.state, "stale or missing claim_token"));
        }
        event(
            tx,
            &now,
            WORKER,
            Some(&job.item_id),
            Some(job_id),
            "submit_no_change",
            Some(job.state.as_str()),
            Some(next.as_str()),
            Some(&detail),
        )?;
        promote_containers(tx, job_id, &now)?;
        promote_item_if_all_accepted(tx, &job.item_id, &now)?;
        Ok(())
    })
}

/// A manual job wrote its summary and did not commit. A person still accepts it,
/// unless the result left Teams drafts. Delivery of those drafts accepts the job.
pub fn submit_manual(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    result_json: &str,
    tree: ImplementWorktree,
) -> Result<()> {
    written_result(result_json, "manual")?;
    let drafts = message_drafts(result_json)?;
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Implementing {
            return Err(conflict(job.state, "manual submit requires implementing"));
        }
        match_token(job.claim_token.as_deref(), claim_token, job.state)?;
        if job_kind_of(tx, job_id)? != "manual" {
            return Err(conflict(job.state, "job is not manual"));
        }
        unchanged_tree(tree, job.state)?;
        let now = sql_now(tx)?;
        let next = JobState::AwaitingAccept;
        let sql = format!(
            "UPDATE jobs SET
                state = ?1,
                result_json = ?2,
                updated_at = ?3,
                {CLEAR_JOB_LEASE_COLS}
             WHERE id = ?4 AND claim_token = ?5"
        );
        let updated = tx.execute(
            &sql,
            params![next.as_str(), result_json, now, job_id, claim_token],
        )?;
        if updated != 1 {
            return Err(conflict(job.state, "stale or missing claim_token"));
        }
        store_drafts(tx, &job.item_id, Some(job_id), "agent", &drafts, &now)?;
        event(
            tx,
            &now,
            WORKER,
            Some(&job.item_id),
            Some(job_id),
            "submit_manual",
            Some(job.state.as_str()),
            Some(next.as_str()),
            None,
        )?;
        Ok(())
    })
}

pub fn fail_implement(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    dirty: bool,
    reason: Option<&str>,
) -> Result<()> {
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Implementing {
            return Err(conflict(job.state, "failure requires implementing"));
        }
        match_token(job.claim_token.as_deref(), claim_token, job.state)?;
        let now = sql_now(tx)?;
        let detail = failure_detail(reason, dirty);
        if dirty {
            let sql = format!(
                "UPDATE jobs SET
                    updated_at = ?1,
                    blocked_reason = 'dirty',
                    pending_permit = NULL,
                    {CLEAR_CLAIM_COLS}
                 WHERE id = ?2 AND claim_token = ?3"
            );
            let updated = tx.execute(&sql, params![now, job_id, claim_token])?;
            if updated != 1 {
                return Err(conflict(job.state, "stale or missing claim_token"));
            }
            event(
                tx,
                &now,
                WORKER,
                Some(&job.item_id),
                Some(job_id),
                "fail_dirty",
                Some(job.state.as_str()),
                Some(job.state.as_str()),
                detail.as_deref(),
            )?;
        } else {
            clear_job_claim(tx, job_id, JobState::Queued, &now, Some(claim_token), None)?;
            event(
                tx,
                &now,
                WORKER,
                Some(&job.item_id),
                Some(job_id),
                "fail_clean",
                Some(job.state.as_str()),
                Some(JobState::Queued.as_str()),
                detail.as_deref(),
            )?;
        }
        Ok(())
    })
}

/// The implementer never got a claim. The job stays queued and is not started
/// again until `keel retry`. A lease-cap miss is not this event.
pub fn note_implement_failure(conn: &mut Connection, job_id: &str, reason: &str) -> Result<()> {
    let Some(detail) = failure_detail(Some(reason), false) else {
        return Ok(());
    };
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Queued
            || job.claim_token.is_some()
            || job.blocked_reason.is_some()
            || is_container(tx, job_id)?
        {
            return Ok(());
        }
        let now = sql_now(tx)?;
        event(
            tx,
            &now,
            DAEMON,
            Some(&job.item_id),
            Some(job_id),
            "fail_clean",
            Some(job.state.as_str()),
            Some(job.state.as_str()),
            Some(&detail),
        )?;
        Ok(())
    })
}

fn failure_detail(reason: Option<&str>, dirty: bool) -> Option<String> {
    let text = reason
        .map(|reason| reason.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty());
    let Some(text) = text else {
        return if dirty { Some("dirty".into()) } else { None };
    };
    const MAX: usize = 500;
    if text.chars().count() <= MAX {
        return Some(text);
    }
    let mut out: String = text.chars().take(MAX - 1).collect();
    out.push('…');
    Some(out)
}

/// The only dirt was machine-local, and it is gone, but the branch did not move.
/// Queue the job without a `retry` event, so it is not started again.
pub fn queue_local_noise(conn: &mut Connection, job_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::Implementing
            || job.claim_token.is_some()
            || job.blocked_reason.as_deref() != Some("dirty")
        {
            return Err(conflict(
                job.state,
                "local noise requires implementing, unclaimed, blocked_reason=dirty",
            ));
        }
        let now = sql_now(tx)?;
        clear_job_claim(tx, job_id, JobState::Queued, &now, None, None)?;
        event(
            tx,
            &now,
            DAEMON,
            Some(&job.item_id),
            Some(job_id),
            "fail_clean",
            Some(job.state.as_str()),
            Some(JobState::Queued.as_str()),
            Some("local noise"),
        )?;
        Ok(())
    })
}

pub fn retry_job(conn: &mut Connection, job_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        let dirty = job.state == JobState::Implementing
            && job.claim_token.is_none()
            && job.blocked_reason.as_deref() == Some("dirty");
        let clean = job.state == JobState::Queued
            && job.claim_token.is_none()
            && job.blocked_reason.is_none()
            && !is_container(tx, job_id)?
            && has_clean_failure(tx, job_id)?;
        if !dirty && !clean {
            return Err(conflict(
                job.state,
                "retry requires a dirty tree or a clean failure",
            ));
        }
        let now = sql_now(tx)?;
        if dirty {
            clear_job_claim(tx, job_id, JobState::Queued, &now, None, None)?;
        }
        event(
            tx,
            &now,
            HUMAN,
            Some(&job.item_id),
            Some(job_id),
            "retry",
            Some(job.state.as_str()),
            Some(JobState::Queued.as_str()),
            None,
        )?;
        Ok(())
    })
}

fn has_clean_failure(tx: &Transaction, job_id: &str) -> Result<bool> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM events
         WHERE job_id = ?1 AND kind = 'fail_clean'",
        params![job_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn submit_review(
    conn: &mut Connection,
    job_id: &str,
    claim_token: &str,
    review_json: &str,
    tree: DetachedWorktree,
) -> Result<()> {
    if review_json.len() > DOC_MAX {
        return Err(Error::Invalid("document exceeds 256 KiB".into()));
    }
    let review_value: serde_json::Value = serde_json::from_str(review_json)
        .map_err(|err| Error::Invalid(format!("review is not JSON: {err}")))?;
    if review_value.as_object().is_none() {
        return Err(Error::Invalid(
            "review document must be a JSON object".into(),
        ));
    }
    let verdict = review_value
        .get("verdict")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if verdict.is_none() {
        return Err(Error::Invalid("review has no verdict".into()));
    }
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if job.state != JobState::InReview {
            return Err(conflict(job.state, "review submit requires in_review"));
        }
        match_token(job.claim_token.as_deref(), claim_token, job.state)?;
        check_detached(tree, job.state)?;
        let now = sql_now(tx)?;
        let next = JobState::FeedbackPending;
        let sql = format!(
            "UPDATE jobs SET
                state = ?1,
                review_rev = review_rev + 1,
                review_json = ?2,
                updated_at = ?3,
                {CLEAR_JOB_LEASE_COLS}
             WHERE id = ?4 AND claim_token = ?5"
        );
        let updated = tx.execute(
            &sql,
            params![next.as_str(), review_json, now, job_id, claim_token],
        )?;
        if updated != 1 {
            return Err(conflict(job.state, "stale or missing claim_token"));
        }
        event(
            tx,
            &now,
            WORKER,
            Some(&job.item_id),
            Some(job_id),
            "submit_review",
            Some(job.state.as_str()),
            Some(next.as_str()),
            None,
        )?;
        Ok(())
    })
}

pub fn accept_job(conn: &mut Connection, job_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        match job.state {
            JobState::FeedbackPending => {}
            JobState::AwaitingAccept if job_kind_of(tx, job_id)? == "manual" => {}
            _ => {
                return Err(conflict(
                    job.state,
                    "accept requires feedback_pending or a manual job awaiting_accept",
                ));
            }
        }
        let now = sql_now(tx)?;
        set_job_state(tx, job_id, JobState::Accepted, &now)?;
        event(
            tx,
            &now,
            HUMAN,
            Some(&job.item_id),
            Some(job_id),
            "accept",
            Some(job.state.as_str()),
            Some(JobState::Accepted.as_str()),
            None,
        )?;
        promote_containers(tx, job_id, &now)?;
        promote_item_if_all_accepted(tx, &job.item_id, &now)?;
        Ok(())
    })
}

pub fn reject_job(conn: &mut Connection, job_id: &str, text: &str) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Invalid("reject text is empty".into()));
    }
    with_tx(conn, |tx| {
        let job = load_job(tx, job_id)?;
        if !matches!(
            job.state,
            JobState::FeedbackPending | JobState::AwaitingAccept
        ) {
            return Err(conflict(
                job.state,
                "reject requires feedback_pending or awaiting_accept",
            ));
        }
        let now = sql_now(tx)?;
        let note_id = new_id("n")?;
        tx.execute(
            "INSERT INTO job_notes (id, job_id, text, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![note_id, job_id, text, now],
        )?;
        set_job_state(tx, job_id, JobState::Queued, &now)?;
        event(
            tx,
            &now,
            HUMAN,
            Some(&job.item_id),
            Some(job_id),
            "reject",
            Some(job.state.as_str()),
            Some(JobState::Queued.as_str()),
            Some(&note_id),
        )?;
        Ok(())
    })
}

fn drop_needs_force(state: ItemState, claimed: bool, jobs: &[JobFlag]) -> bool {
    claimed
        || jobs.iter().any(|job| {
            job.claimed || matches!(job.state, JobState::Implementing | JobState::InReview)
        })
        || matches!(
            state,
            ItemState::Planning
                | ItemState::Revising
                | ItemState::Implementing
                | ItemState::Preparing
                | ItemState::Applying
        )
}

/// The word the card asks for. None when the item is already finished.
pub fn drop_confirm_word(conn: &Connection, item_id: &str) -> Result<Option<&'static str>> {
    let (state_name, claimed): (String, i64) = conn
        .query_row(
            "SELECT state, claim_token IS NOT NULL FROM items WHERE id = ?1",
            params![item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(item_id.to_string()))?;
    let state = ItemState::parse(&state_name)?;
    if closed_to_people(conn, item_id, state)? {
        return Ok(None);
    }
    let hot: i64 = conn.query_row(
        "SELECT COUNT(*) FROM jobs
         WHERE item_id = ?1
           AND (claim_token IS NOT NULL OR state IN ('implementing', 'in_review'))",
        params![item_id],
        |row| row.get(0),
    )?;
    let needs = drop_needs_force(state, claimed != 0, &[]) || hot > 0;
    Ok(Some(if needs { "drop force" } else { "drop" }))
}

pub fn drop_item(conn: &mut Connection, item_id: &str, force: bool) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if closed_to_people(tx, item_id, item.state)? {
            return Err(conflict(item.state, "terminal items cannot be dropped"));
        }
        let jobs = job_flags(tx, item_id)?;
        let needs_force = drop_needs_force(item.state, item.claim_token.is_some(), &jobs);
        if needs_force && !force {
            return Err(conflict(item.state, "drop requires --force"));
        }
        let now = sql_now(tx)?;
        for job in &jobs {
            // On a merged card an accepted job stays accepted: a closed pull request does not undo it.
            if job.state == JobState::Cancelled
                || (item.state == ItemState::Merged && job.state == JobState::Accepted)
            {
                continue;
            }
            clear_job_claim(tx, &job.id, JobState::Cancelled, &now, None, None)?;
            event(
                tx,
                &now,
                HUMAN,
                Some(item_id),
                Some(&job.id),
                "cancel",
                Some(job.state.as_str()),
                Some(JobState::Cancelled.as_str()),
                None,
            )?;
        }
        clear_item_claim(tx, item_id, ItemState::Dropped, &now, None, None)?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "drop",
            Some(item.state.as_str()),
            Some(ItemState::Dropped.as_str()),
            if force { Some("force") } else { None },
        )?;
        Ok(())
    })
}

pub fn merge_item(conn: &mut Connection, item_id: &str, merged_sha: &str) -> Result<()> {
    if merged_sha.is_empty() {
        return Err(Error::Invalid("merged_sha is empty".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::AwaitingMerge {
            return Err(conflict(item.state, "merge requires awaiting_merge"));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET
                state = 'merged',
                merged_sha = ?1,
                conflict_kind = NULL,
                updated_at = ?2
             WHERE id = ?3",
            params![merged_sha, now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "merge",
            Some(item.state.as_str()),
            Some(ItemState::Merged.as_str()),
            Some(merged_sha),
        )?;
        Ok(())
    })
}

/// Remember the pull request for every item on this repo and branch.
/// A second item that lands on the same branch shares the one request.
pub fn record_pr_url(conn: &mut Connection, repo: &str, branch: &str, url: &str) -> Result<()> {
    if !https_url(url) {
        return Err(Error::Invalid("pull request url is not https".into()));
    }
    with_tx(conn, |tx| {
        let mut stmt = tx.prepare(
            "SELECT id FROM items
             WHERE repo = ?1 AND target_branch = ?2 AND pr_url IS NOT ?3",
        )?;
        let ids: Vec<String> = stmt
            .query_map(params![repo, branch, url], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        if ids.is_empty() {
            return Ok(());
        }
        tx.execute(
            "UPDATE items SET pr_url = ?1, pr_state = 'open', pr_merged_at = NULL, pr_merge_sha = NULL
             WHERE repo = ?2 AND target_branch = ?3",
            params![url, repo, branch],
        )?;
        let now = sql_now(tx)?;
        let draft = MessageDraft {
            text: format!("Opened {url}"),
            target_json: None,
            mentions: Vec::new(),
        };
        for id in &ids {
            let existing: i64 = tx.query_row(
                "SELECT COUNT(*) FROM messages WHERE item_id = ?1",
                params![id],
                |row| row.get(0),
            )?;
            let target: Option<String> = tx.query_row(
                "SELECT reply_target FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )?;
            if existing == 0 && target.is_some() {
                store_drafts(tx, id, None, "daemon", &[draft.clone()], &now)?;
            }
        }
        for id in &ids {
            event(
                tx,
                &now,
                DAEMON,
                Some(id),
                None,
                "pr",
                None,
                None,
                Some(url),
            )?;
        }
        Ok(())
    })
}

/// What `gh pr view` said about a feature pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrRemote {
    Open,
    Merged { at: String, sha: String },
    Closed,
}

/// Merged cards whose pull request GitHub has not closed yet, one row per url.
pub fn open_pull_requests(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT pr_url, MIN(repo) FROM items
         WHERE state = 'merged' AND pr_url IS NOT NULL AND repo IS NOT NULL
           AND COALESCE(pr_state, 'open') = 'open'
         GROUP BY pr_url ORDER BY MIN(updated_at)",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Merged cards whose pull request GitHub closed unmerged, and that raised an
/// earlier pull request from the same branch. That one may have merged instead.
pub fn closed_pull_requests(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT i.pr_url, MIN(i.repo) FROM items i
         WHERE i.state = 'merged' AND i.pr_url IS NOT NULL AND i.repo IS NOT NULL
           AND i.pr_state = 'closed'
           AND EXISTS (SELECT 1 FROM events e
                       WHERE e.item_id = i.id AND e.kind = 'pr' AND e.detail <> i.pr_url)
         GROUP BY i.pr_url ORDER BY MIN(i.updated_at)",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// The other pull requests the merged cards with this url raised, newest first.
pub fn earlier_pull_requests(conn: &Connection, url: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT e.detail FROM events e JOIN items i ON i.id = e.item_id
         WHERE i.pr_url = ?1 AND i.state = 'merged' AND e.kind = 'pr'
           AND e.detail <> ?1 AND e.detail LIKE 'https://%'
         GROUP BY e.detail ORDER BY MAX(e.id) DESC",
    )?;
    let rows = stmt.query_map(params![url], |row| row.get(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Store what GitHub says about every merged card with this url.
/// Open changes nothing. Merged or closed is stored once, with one event per card.
/// A merged card with a reply target gets one more draft. Nothing is sent.
pub fn record_pr_remote(
    conn: &mut Connection,
    url: &str,
    remote: &PrRemote,
) -> Result<Vec<String>> {
    record_pr_remote_via(conn, url, url, remote)
}

/// As [`record_pr_remote`], for the cards whose current pull request is `url`,
/// when GitHub's answer is about `via`, an earlier pull request of the same cards.
/// A merge also moves a card whose current pull request was closed, without a draft.
pub fn record_pr_remote_via(
    conn: &mut Connection,
    url: &str,
    via: &str,
    remote: &PrRemote,
) -> Result<Vec<String>> {
    let (pr_state, merged_at, sha) = match remote {
        PrRemote::Open => return Ok(Vec::new()),
        PrRemote::Merged { at, sha } => ("merged", Some(at.as_str()), Some(sha.as_str())),
        PrRemote::Closed => ("closed", None, None),
    };
    let from_closed = if pr_state == "merged" { "closed" } else { "open" };
    with_tx(conn, |tx| {
        let mut stmt = tx.prepare(
            "SELECT id, COALESCE(pr_state, 'open') FROM items
             WHERE pr_url = ?1 AND state = 'merged'
               AND COALESCE(pr_state, 'open') IN ('open', ?2)
             ORDER BY id",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map(params![url, from_closed], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
        if ids.is_empty() {
            return Ok(ids);
        }
        let now = sql_now(tx)?;
        for (id, before) in &rows {
            tx.execute(
                "UPDATE items SET pr_state = ?1, pr_merged_at = ?2, pr_merge_sha = ?3, updated_at = ?4
                 WHERE id = ?5",
                params![pr_state, merged_at, sha, now, id],
            )?;
            let target: Option<String> = tx.query_row(
                "SELECT reply_target FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )?;
            if pr_state == "merged" && before == "open" && target.is_some() {
                let draft = MessageDraft {
                    text: format!("Merged {via}"),
                    target_json: None,
                    mentions: Vec::new(),
                };
                store_drafts(tx, id, None, "daemon", &[draft], &now)?;
            }
            let detail = match remote {
                PrRemote::Merged { sha, .. } if !sha.is_empty() => format!("{via} {sha}"),
                _ => via.to_string(),
            };
            event(
                tx,
                &now,
                DAEMON,
                Some(id),
                None,
                if pr_state == "merged" {
                    "pr_merged"
                } else {
                    "pr_closed"
                },
                None,
                None,
                Some(&detail),
            )?;
        }
        Ok(ids)
    })
}

/// `Ok(true)` the first time this failure is seen. The same text is not logged again.
pub fn note_pr_failure(conn: &mut Connection, item_id: &str, message: &str) -> Result<bool> {
    note_latest(conn, item_id, "pr_fail", message)
}

/// `Ok(true)` the first time this wait is seen. The same text is not logged again.
/// Does not change the item row, so a retry does not move the card on the board.
pub fn note_merge_wait(conn: &mut Connection, item_id: &str, message: &str) -> Result<bool> {
    note_latest(conn, item_id, "merge_wait", message)
}

fn note_latest(conn: &mut Connection, item_id: &str, kind: &str, message: &str) -> Result<bool> {
    let message = message.trim();
    if message.is_empty() {
        return Ok(false);
    }
    let message: String = message.chars().take(500).collect();
    with_tx(conn, |tx| {
        let previous: Option<String> = tx
            .query_row(
                "SELECT detail FROM events
                 WHERE item_id = ?1 AND kind = ?2
                 ORDER BY id DESC LIMIT 1",
                params![item_id, kind],
                |row| row.get(0),
            )
            .optional()?;
        if previous.as_deref() == Some(message.as_str()) {
            return Ok(false);
        }
        let now = sql_now(tx)?;
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            kind,
            None,
            None,
            Some(&message),
        )?;
        Ok(true)
    })
}

/// One note per conflict episode. The daemon stops launching the fixer after
/// this, until `merge_abort` or a finished merge starts a new episode.
pub fn record_resolve_cap(conn: &mut Connection, item_id: &str, cap: i64) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::MergeConflict {
            return Err(conflict(item.state, "resolve cap requires merge_conflict"));
        }
        let now = sql_now(tx)?;
        let detail = cap.to_string();
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            "resolve_cap",
            Some(item.state.as_str()),
            Some(item.state.as_str()),
            Some(&detail),
        )?;
        Ok(())
    })
}

/// A merged card whose pull request conflicts. The local land stays recorded.
/// This does not accept `awaiting_merge`: that path is `mark_merge_conflict`.
pub fn mark_pr_conflict(conn: &mut Connection, item_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::Merged {
            return Err(conflict(
                item.state,
                "pull request conflict requires merged",
            ));
        }
        if item.claim_token.is_some() {
            return Err(conflict(item.state, "item is claimed"));
        }
        if item.repo.as_deref().unwrap_or("").is_empty()
            || item.target_branch.as_deref().unwrap_or("").is_empty()
        {
            return Err(conflict(item.state, "repo and target_branch must be set"));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET
                state = 'merge_conflict',
                conflict_kind = 'pr',
                merge_review_json = NULL,
                updated_at = ?1
             WHERE id = ?2",
            params![now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "merge_conflict",
            Some(item.state.as_str()),
            Some(ItemState::MergeConflict.as_str()),
            Some(ConflictKind::Pr.as_str()),
        )?;
        Ok(())
    })
}

pub fn mark_merge_conflict(conn: &mut Connection, item_id: &str, kind: ConflictKind) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        // A second primary conflict is already `merge_conflict`. The kind still changes.
        if !matches!(
            item.state,
            ItemState::AwaitingMerge | ItemState::MergeConflict
        ) {
            return Err(conflict(
                item.state,
                "merge conflict requires awaiting_merge",
            ));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET
                state = 'merge_conflict',
                conflict_kind = ?1,
                merge_review_json = NULL,
                updated_at = ?2
             WHERE id = ?3",
            params![kind.as_str(), now, item_id],
        )?;
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            "merge_conflict",
            Some(item.state.as_str()),
            Some(ItemState::MergeConflict.as_str()),
            Some(kind.as_str()),
        )?;
        Ok(())
    })
}

/// The integrate commit is in. The claim drops. The item stays `merge_conflict`
/// until a clean resolution review continues the merge.
pub fn submit_resolve(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    head: &str,
) -> Result<()> {
    if head.len() != 40 || !head.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Invalid("resolve head is not a commit".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::MergeConflict {
            return Err(conflict(
                item.state,
                "resolve submit requires merge_conflict",
            ));
        }
        match_token(item.claim_token.as_deref(), claim_token, item.state)?;
        let role: Option<String> = tx
            .query_row(
                "SELECT claim_role FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if role.as_deref() != Some("resolve") {
            return Err(conflict(
                item.state,
                "resolve submit requires a resolve claim",
            ));
        }
        let now = sql_now(tx)?;
        clear_item_claim(
            tx,
            item_id,
            ItemState::MergeConflict,
            &now,
            Some(claim_token),
            None,
        )?;
        event(
            tx,
            &now,
            WORKER,
            Some(item_id),
            None,
            "submit_resolve",
            Some(item.state.as_str()),
            Some(ItemState::MergeConflict.as_str()),
            Some(head),
        )?;
        Ok(())
    })
}

/// Stores the resolution review and drops the claim. `clean` is the daemon's
/// reading of verdict and residual risk. The merge itself is a later step.
pub fn submit_resolve_review(
    conn: &mut Connection,
    item_id: &str,
    claim_token: &str,
    review_json: &str,
    clean: bool,
    tree: DetachedWorktree,
) -> Result<()> {
    if review_json.len() > DOC_MAX {
        return Err(Error::Invalid("document exceeds 256 KiB".into()));
    }
    let review_value: serde_json::Value = serde_json::from_str(review_json)
        .map_err(|err| Error::Invalid(format!("review is not JSON: {err}")))?;
    if review_value.as_object().is_none() {
        return Err(Error::Invalid(
            "review document must be a JSON object".into(),
        ));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::MergeConflict {
            return Err(conflict(
                item.state,
                "resolution review requires merge_conflict",
            ));
        }
        match_token(item.claim_token.as_deref(), claim_token, item.state)?;
        check_detached(tree, item.state)?;
        let role: Option<String> = tx
            .query_row(
                "SELECT claim_role FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if role.as_deref() != Some("resolve_review") {
            return Err(conflict(
                item.state,
                "resolution review requires a resolve_review claim",
            ));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET merge_review_json = ?1 WHERE id = ?2 AND claim_token = ?3",
            params![review_json, item_id, claim_token],
        )?;
        clear_item_claim(
            tx,
            item_id,
            ItemState::MergeConflict,
            &now,
            Some(claim_token),
            None,
        )?;
        event(
            tx,
            &now,
            WORKER,
            Some(item_id),
            None,
            "submit_resolve_review",
            Some(item.state.as_str()),
            Some(ItemState::MergeConflict.as_str()),
            Some(if clean { "clean" } else { "risk" }),
        )?;
        Ok(())
    })
}

/// `origin/main` merged cleanly into the feature branch. The card stays `merged`.
pub fn record_feature_tip(conn: &mut Connection, item_id: &str, sha: &str) -> Result<()> {
    if sha.is_empty() {
        return Err(Error::Invalid("merged_sha is empty".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::Merged {
            return Err(conflict(item.state, "feature tip requires merged"));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET merged_sha = ?1, updated_at = ?2 WHERE id = ?3",
            params![sha, now, item_id],
        )?;
        event(
            tx,
            &now,
            DAEMON,
            Some(item_id),
            None,
            "pr_push",
            Some(item.state.as_str()),
            Some(ItemState::Merged.as_str()),
            Some(sha),
        )?;
        Ok(())
    })
}

pub fn merge_continue(conn: &mut Connection, item_id: &str, merged_sha: &str) -> Result<()> {
    if merged_sha.is_empty() {
        return Err(Error::Invalid("merged_sha is empty".into()));
    }
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::MergeConflict {
            return Err(conflict(
                item.state,
                "merge --continue requires merge_conflict",
            ));
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET
                state = 'merged',
                merged_sha = ?1,
                conflict_kind = NULL,
                updated_at = ?2
             WHERE id = ?3",
            params![merged_sha, now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "merge_continue",
            Some(item.state.as_str()),
            Some(ItemState::Merged.as_str()),
            Some(merged_sha),
        )?;
        Ok(())
    })
}

pub fn merge_abort(conn: &mut Connection, item_id: &str) -> Result<()> {
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        if item.state != ItemState::MergeConflict {
            return Err(conflict(
                item.state,
                "merge --abort requires merge_conflict",
            ));
        }
        let kind: Option<String> = tx
            .query_row(
                "SELECT conflict_kind FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let now = sql_now(tx)?;
        // A pull request conflict already landed locally. Abort returns there
        // and keeps the integrate record. It does not reopen the leaf merge.
        if kind.as_deref() == Some(ConflictKind::Pr.as_str()) {
            tx.execute(
                "UPDATE items SET
                    state = 'merged',
                    conflict_kind = NULL,
                    updated_at = ?1
                 WHERE id = ?2",
                params![now, item_id],
            )?;
            event(
                tx,
                &now,
                HUMAN,
                Some(item_id),
                None,
                "merge_abort",
                Some(item.state.as_str()),
                Some(ItemState::Merged.as_str()),
                Some(ConflictKind::Pr.as_str()),
            )?;
            return Ok(());
        }
        tx.execute(
            "UPDATE items SET
                state = 'awaiting_merge',
                integrate_sha = NULL,
                integrate_ord = NULL,
                conflict_kind = NULL,
                updated_at = ?1
             WHERE id = ?2",
            params![now, item_id],
        )?;
        event(
            tx,
            &now,
            HUMAN,
            Some(item_id),
            None,
            "merge_abort",
            Some(item.state.as_str()),
            Some(ItemState::AwaitingMerge.as_str()),
            None,
        )?;
        Ok(())
    })
}

/// Last integrate commit that finished. `ord` is set when a leaf merge committed;
/// `None` leaves `integrate_ord` so a primary-into-integrate merge does not rewind it.
/// `conflict_kind` is cleared: this sha is finished, so a later primary pre-check
/// failure must not look like a leaf merge the human aborted in place.
pub fn record_integrate(
    conn: &mut Connection,
    item_id: &str,
    sha: &str,
    ord: Option<i64>,
) -> Result<()> {
    if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::Invalid("integrate_sha is not a commit".into()));
    }
    with_tx(conn, |tx| {
        let now = sql_now(tx)?;
        let updated = if let Some(ord) = ord {
            tx.execute(
                "UPDATE items SET
                    integrate_sha = ?1,
                    integrate_ord = ?2,
                    conflict_kind = NULL,
                    updated_at = ?3
                 WHERE id = ?4 AND state IN ('awaiting_merge', 'merge_conflict')",
                params![sha, ord, now, item_id],
            )?
        } else {
            tx.execute(
                "UPDATE items SET integrate_sha = ?1, conflict_kind = NULL, updated_at = ?2
                 WHERE id = ?3 AND state IN ('awaiting_merge', 'merge_conflict')",
                params![sha, now, item_id],
            )?
        };
        if updated != 1 {
            let item = load_item(tx, item_id)?;
            return Err(conflict(
                item.state,
                "integrate progress requires awaiting_merge or merge_conflict",
            ));
        }
        Ok(())
    })
}

pub(crate) struct MergeFacts {
    pub state: String,
    pub repo: PathBuf,
    pub target_branch: String,
    pub base_sha: String,
    pub integrate_sha: Option<String>,
    pub integrate_ord: Option<i64>,
    pub conflict_kind: Option<String>,
    pub merged_sha: Option<String>,
}

pub(crate) struct MergeLeaf {
    pub id: String,
    pub ord: i64,
    pub branch: Option<String>,
    /// `code` is merged. `findings` and `manual` are not.
    pub kind: String,
    /// Empty when this code leaf closed with a result and no commit.
    pub diff_ref: Option<String>,
    /// Set by a no-change submit. A reviewed code leaf leaves this empty.
    pub result_json: Option<String>,
}

impl MergeLeaf {
    /// A code leaf is merged unless it was accepted from a no-change result.
    pub(crate) fn has_commit(&self) -> bool {
        if self.kind != "code" {
            return false;
        }
        let no_change = self
            .result_json
            .as_deref()
            .is_some_and(|text| !text.is_empty())
            && self.diff_ref.as_deref().unwrap_or("").is_empty();
        !no_change
    }
}

pub(crate) struct JobGit {
    pub ord: i64,
    pub branch: Option<String>,
    pub worktree: Option<PathBuf>,
}

pub(crate) fn merge_facts(
    conn: &mut Connection,
    item_id: &str,
) -> Result<(MergeFacts, Vec<MergeLeaf>)> {
    with_tx(conn, |tx| {
        let row = tx
            .query_row(
                "SELECT state, repo, target_branch, base_sha, integrate_sha, integrate_ord,
                        conflict_kind, merged_sha
                 FROM items WHERE id = ?1",
                params![item_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            state,
            repo,
            target_branch,
            base_sha,
            integrate_sha,
            integrate_ord,
            conflict_kind,
            merged_sha,
        )) = row
        else {
            return Err(Error::NotFound(item_id.to_string()));
        };
        let repo = required_text(repo, "repo")?;
        let target_branch = required_text(target_branch, "target_branch")?;
        let base_sha = required_text(base_sha, "base_sha")?;
        let mut stmt = tx.prepare(
            "SELECT id, ord, branch, COALESCE(kind, 'code'), diff_ref, result_json FROM jobs
             WHERE item_id = ?1 AND state = 'accepted'
               AND NOT EXISTS (
                   SELECT 1 FROM jobs child WHERE child.parent_job_id = jobs.id
               )
             ORDER BY ord ASC, id ASC",
        )?;
        let mapped = stmt.query_map(params![item_id], |row| {
            Ok(MergeLeaf {
                id: row.get(0)?,
                ord: row.get(1)?,
                branch: row.get(2)?,
                kind: row.get(3)?,
                diff_ref: row.get(4)?,
                result_json: row.get(5)?,
            })
        })?;
        let mut leaves = Vec::new();
        for leaf in mapped {
            leaves.push(leaf?);
        }
        Ok((
            MergeFacts {
                state,
                repo: PathBuf::from(repo),
                target_branch,
                base_sha,
                integrate_sha,
                integrate_ord,
                conflict_kind,
                merged_sha,
            },
            leaves,
        ))
    })
}

pub(crate) fn job_checkouts(conn: &Connection, item_id: &str) -> Result<Vec<JobGit>> {
    // Containers are not commits. Their ord must not look like a merged leaf.
    let mut stmt = conn.prepare(
        "SELECT ord, branch, worktree FROM jobs
         WHERE item_id = ?1
           AND NOT EXISTS (
               SELECT 1 FROM jobs child WHERE child.parent_job_id = jobs.id
           )
         ORDER BY ord ASC, id ASC",
    )?;
    let mapped = stmt.query_map(params![item_id], |row| {
        Ok(JobGit {
            ord: row.get(0)?,
            branch: row.get(1)?,
            worktree: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
        })
    })?;
    let mut jobs = Vec::new();
    for job in mapped {
        jobs.push(job?);
    }
    Ok(jobs)
}

fn required_text(value: Option<String>, name: &str) -> Result<String> {
    match value {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(Error::Invalid(format!("{name} is unset"))),
    }
}

pub fn validate_plan_json(document: &str) -> Result<PlanDocument> {
    if document.len() > DOC_MAX {
        return Err(Error::Invalid("document exceeds 256 KiB".into()));
    }
    let value: serde_json::Value = serde_json::from_str(document)
        .map_err(|err| Error::Invalid(format!("plan is not JSON: {err}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| Error::Invalid("plan must be a JSON object".into()))?;
    let summary = match object.get("summary") {
        None => String::new(),
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(_) => return Err(Error::Invalid("summary must be a string".into())),
    };
    let jobs_value = object.get("jobs");
    let jobs = match jobs_value {
        None => Vec::new(),
        Some(serde_json::Value::Array(entries)) => {
            let mut jobs = Vec::with_capacity(entries.len());
            for entry in entries {
                let job = entry
                    .as_object()
                    .ok_or_else(|| Error::Invalid("job must be an object".into()))?;
                jobs.push(parse_plan_job(job)?);
            }
            jobs
        }
        Some(_) => return Err(Error::Invalid("jobs must be an array".into())),
    };
    let repo = optional_plan_str(object, "repo")?;
    let branch = optional_plan_str(object, "branch")?;
    let mut resolved_point_ids = Vec::new();
    if let Some(ids) = object.get("resolved_point_ids") {
        let list = ids
            .as_array()
            .ok_or_else(|| Error::Invalid("resolved_point_ids must be an array".into()))?;
        for id in list {
            let id = id
                .as_str()
                .ok_or_else(|| Error::Invalid("resolved point id must be a string".into()))?;
            if resolved_point_ids.iter().any(|existing| existing == id) {
                return Err(Error::Invalid(format!("duplicate resolved point {id}")));
            }
            resolved_point_ids.push(id.to_string());
        }
    }
    Ok(PlanDocument {
        summary,
        jobs,
        resolved_point_ids,
        repo,
        branch,
    })
}

fn optional_plan_str(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                Ok(Some(value.to_string()))
            }
        }
        Some(_) => Err(Error::Invalid(format!("plan {key} must be a string"))),
    }
}

fn parse_plan_job(job: &serde_json::Map<String, serde_json::Value>) -> Result<PlanJob> {
    let (title, acceptance) = job_title_acceptance(job)?;
    let kind = plan_job_kind(job)?;
    let subjobs = match job.get("subjobs") {
        None => Vec::new(),
        Some(serde_json::Value::Array(nested)) => {
            let mut leaves = Vec::with_capacity(nested.len());
            for entry in nested {
                let child = entry
                    .as_object()
                    .ok_or_else(|| Error::Invalid("job must be an object".into()))?;
                leaves.push(parse_plan_leaf(child)?);
            }
            leaves
        }
        Some(_) => return Err(Error::Invalid("subjobs must be an array".into())),
    };
    Ok(PlanJob {
        title,
        acceptance,
        kind,
        subjobs,
    })
}

fn plan_job_kind(job: &serde_json::Map<String, serde_json::Value>) -> Result<String> {
    match job.get("kind") {
        None | Some(serde_json::Value::Null) => Ok("code".into()),
        Some(serde_json::Value::String(value)) => {
            let value = value.trim();
            if matches!(value, "code" | "findings" | "manual") {
                Ok(value.to_string())
            } else {
                Err(Error::Invalid(
                    "job kind must be code, findings, or manual".into(),
                ))
            }
        }
        Some(_) => Err(Error::Invalid(
            "job kind must be code, findings, or manual".into(),
        )),
    }
}

fn parse_plan_leaf(job: &serde_json::Map<String, serde_json::Value>) -> Result<PlanLeaf> {
    // A leaf is the bottom. Children of a leaf would be depth 3.
    match job.get("subjobs") {
        None => {}
        Some(serde_json::Value::Array(nested)) if nested.is_empty() => {}
        Some(serde_json::Value::Array(_)) => {
            return Err(Error::Invalid("depth 3 is not allowed".into()));
        }
        Some(_) => return Err(Error::Invalid("subjobs must be an array".into())),
    }
    let (title, acceptance) = job_title_acceptance(job)?;
    let kind = plan_job_kind(job)?;
    Ok(PlanLeaf {
        title,
        acceptance,
        kind,
    })
}

fn job_title_acceptance(
    job: &serde_json::Map<String, serde_json::Value>,
) -> Result<(String, String)> {
    let title = job
        .get("title")
        .and_then(serde_json::Value::as_str)
        .filter(|title| !title.is_empty())
        .ok_or_else(|| Error::Invalid("job title is required".into()))?
        .to_string();
    let acceptance = match job.get("acceptance") {
        None => String::new(),
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(_) => return Err(Error::Invalid("acceptance must be a string".into())),
    };
    Ok((title, acceptance))
}

fn insert_queued_job(
    tx: &Transaction,
    item_id: &str,
    parent: Option<&str>,
    title: &str,
    acceptance: &str,
    kind: &str,
    depth: i64,
    ord: &mut i64,
    base_sha: &str,
    now: &str,
) -> Result<String> {
    let job_id = new_id("j")?;
    let this_ord = *ord;
    *ord += 1;
    tx.execute(
        "INSERT INTO jobs (
            id, item_id, parent_job_id, title, acceptance, state, depth, ord,
            base_sha, kind, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7, ?8, ?9, ?10)",
        params![job_id, item_id, parent, title, acceptance, depth, this_ord, base_sha, kind, now],
    )?;
    Ok(job_id)
}

fn depth_conflict(state: impl AsState, err: Error) -> Error {
    match err {
        Error::Invalid(message) if message.contains("depth 3") => conflict(state, message),
        other => other,
    }
}

fn resolve_points(tx: &Transaction, item_id: &str, ids: &[String], now: &str) -> Result<()> {
    for id in ids {
        let updated = tx.execute(
            "UPDATE open_points
             SET status = 'resolved', resolved_at = ?1
             WHERE id = ?2 AND item_id = ?3 AND status = 'open'",
            params![now, id, item_id],
        )?;
        if updated != 1 {
            return Err(Error::Invalid(format!("resolved point {id} is not open")));
        }
    }
    Ok(())
}

struct JobFlag {
    id: String,
    state: JobState,
    claimed: bool,
}

fn job_flags(tx: &Transaction, item_id: &str) -> Result<Vec<JobFlag>> {
    let mut stmt = tx.prepare(
        "SELECT id, state, claim_token IS NOT NULL FROM jobs WHERE item_id = ?1 ORDER BY ord",
    )?;
    let rows = stmt.query_map(params![item_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut jobs = Vec::new();
    for row in rows {
        let (id, state, claimed) = row?;
        jobs.push(JobFlag {
            id,
            state: JobState::parse(&state)?,
            claimed: claimed != 0,
        });
    }
    Ok(jobs)
}

fn promote_containers(tx: &Transaction, job_id: &str, now: &str) -> Result<()> {
    // Depth is 2, so a leaf has one container. Do not walk past that parent.
    let parent: Option<String> = tx
        .query_row(
            "SELECT parent_job_id FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(parent) = parent else {
        return Ok(());
    };
    let pending: i64 = tx.query_row(
        "SELECT COUNT(*) FROM jobs WHERE parent_job_id = ?1 AND state != 'accepted'",
        params![parent],
        |row| row.get(0),
    )?;
    if pending != 0 {
        return Ok(());
    }
    let parent_job = load_job(tx, &parent)?;
    if parent_job.state != JobState::Queued {
        return Ok(());
    }
    clear_job_claim(tx, &parent, JobState::Accepted, now, None, None)?;
    event(
        tx,
        now,
        DAEMON,
        Some(&parent_job.item_id),
        Some(&parent),
        "accept",
        Some(parent_job.state.as_str()),
        Some(JobState::Accepted.as_str()),
        Some("container"),
    )?;
    Ok(())
}

fn promote_item_if_all_accepted(tx: &Transaction, item_id: &str, now: &str) -> Result<()> {
    let total: i64 = tx.query_row(
        "SELECT COUNT(*) FROM jobs WHERE item_id = ?1",
        params![item_id],
        |row| row.get(0),
    )?;
    let unaccepted: i64 = tx.query_row(
        "SELECT COUNT(*) FROM jobs WHERE item_id = ?1 AND state != 'accepted'",
        params![item_id],
        |row| row.get(0),
    )?;
    if total == 0 || unaccepted != 0 {
        return Ok(());
    }
    let item = load_item(tx, item_id)?;
    if item.state != ItemState::Implementing {
        return Ok(());
    }
    // A findings or manual leaf is not a commit. A code leaf that stored a
    // result and no diff is not one either. Anything else still merges.
    let code_leaves: i64 = tx.query_row(
        "SELECT COUNT(*) FROM jobs j
         WHERE j.item_id = ?1 AND COALESCE(j.kind, 'code') = 'code'
           AND NOT (
             j.result_json IS NOT NULL AND j.result_json != ''
             AND (j.diff_ref IS NULL OR j.diff_ref = '')
           )
           AND NOT EXISTS (
               SELECT 1 FROM jobs child WHERE child.parent_job_id = j.id
           )",
        params![item_id],
        |row| row.get(0),
    )?;
    let next = if code_leaves == 0 {
        ItemState::Done
    } else {
        ItemState::AwaitingMerge
    };
    set_item_state(tx, item_id, next, now)?;
    event(
        tx,
        now,
        DAEMON,
        Some(item_id),
        None,
        next.as_str(),
        Some(item.state.as_str()),
        Some(next.as_str()),
        None,
    )?;
    Ok(())
}

fn ensure_can_claim(
    tx: &Transaction,
    existing_token: Option<&str>,
    blocked_reason: Option<&str>,
    state: &str,
) -> Result<()> {
    if existing_token.is_some() {
        // Includes the pre-spawn window where claim_pid is still null.
        return Err(conflict(state, "claim still held"));
    }
    if blocked_reason == Some("dirty") {
        return Err(conflict(state, "blocked_reason=dirty; retry first"));
    }
    let leases = lease_count(tx)?;
    if leases >= MAX_LEASES {
        return Err(conflict(state, "lease cap is 4"));
    }
    Ok(())
}

fn lease_count(tx: &Transaction) -> Result<i64> {
    let count: i64 = tx.query_row(
        "SELECT
            (SELECT COUNT(*) FROM items WHERE claim_token IS NOT NULL) +
            (SELECT COUNT(*) FROM jobs WHERE claim_token IS NOT NULL)",
        [],
        |row| row.get(0),
    )?;
    Ok(count)
}

fn is_container(tx: &Transaction, job_id: &str) -> Result<bool> {
    let children: i64 = tx.query_row(
        "SELECT COUNT(*) FROM jobs WHERE parent_job_id = ?1",
        params![job_id],
        |row| row.get(0),
    )?;
    Ok(children > 0)
}

fn write_item_claim(
    tx: &Transaction,
    item_id: &str,
    spec: &ClaimSpec,
    next: ItemState,
    now: &str,
) -> Result<Claim> {
    let claim = insert_claim_fields(tx, spec)?;
    let sql =
        format!(
            "UPDATE items SET state = ?1, updated_at = ?2, claim_snapshot = NULL, {SET_CLAIM_COLS} WHERE id = ?11"
        );
    tx.execute(
        &sql,
        params![
            next.as_str(),
            now,
            claim.worker_id,
            claim.token,
            spec.role.as_str(),
            if spec.external { 1 } else { 0 },
            spec.pid,
            if spec.external { None } else { spec.pgid },
            spec.starttime,
            claim.lease_until,
            item_id,
        ],
    )?;
    Ok(claim)
}

fn insert_claim_fields(tx: &Transaction, spec: &ClaimSpec) -> Result<Claim> {
    check_claim_spec(spec)?;
    Ok(Claim {
        token: new_token()?,
        worker_id: spec.worker_id.clone(),
        role: spec.role,
        lease_until: sql_lease_until(tx)?,
    })
}

fn check_claim_spec(spec: &ClaimSpec) -> Result<()> {
    if spec.worker_id.is_empty() {
        return Err(Error::Invalid("worker_id is empty".into()));
    }
    if spec.external {
        if spec.pid.is_none_or(|pid| pid <= 0) {
            return Err(Error::Invalid(
                "external claim requires a positive pid".into(),
            ));
        }
        if spec.starttime.as_deref().unwrap_or("").is_empty() {
            return Err(Error::Invalid("external claim requires starttime".into()));
        }
        return Ok(());
    }
    let start_empty = spec.starttime.as_deref().unwrap_or("").is_empty();
    let unsupervised = spec.pid.is_none() && spec.pgid.is_none() && start_empty;
    let attached = matches!(
        (spec.pid, spec.pgid),
        (Some(pid), Some(pgid)) if pid > 0 && pid == pgid
    ) && !start_empty;
    if unsupervised || attached {
        return Ok(());
    }
    Err(Error::Invalid(
        "spawned claim must leave pid, pgid, and starttime unset, or set pid = pgid > 0 with starttime"
            .into(),
    ))
}

fn match_token(held: Option<&str>, given: &str, state: impl AsState) -> Result<()> {
    match held {
        Some(token) if token == given => Ok(()),
        _ => Err(conflict(state, "stale or missing claim_token")),
    }
}

fn check_detached(tree: DetachedWorktree, state: impl AsState) -> Result<()> {
    if !tree.clean {
        return Err(conflict(state, "detached worktree is dirty"));
    }
    if !tree.head_unchanged {
        return Err(conflict(state, "detached worktree HEAD moved"));
    }
    Ok(())
}

struct HeldLease {
    token: String,
    external: bool,
    pid: Option<i64>,
}

/// Starts the detail of a release that closed a failed run. It keeps any reason
/// apart from the exact `restart` that auto-start looks for.
pub const FAILED_RUN: &str = "failed: ";

fn release_detail(release: &Release) -> Option<String> {
    match release.cause {
        ReleaseCause::Restart => Some("restart".into()),
        ReleaseCause::Failed => failure_detail(release.reason.as_deref(), false)
            .map(|reason| format!("{FAILED_RUN}{reason}")),
        ReleaseCause::Human | ReleaseCause::Expiry => None,
    }
}

fn held_lease(token: Option<&str>, external: bool, pid: Option<i64>) -> Option<HeldLease> {
    token.map(|token| HeldLease {
        token: token.to_string(),
        external,
        pid,
    })
}

fn authorize_release(
    held: &HeldLease,
    release: &Release,
    state: impl AsState,
) -> Result<(&'static str, &'static str)> {
    if let Some(token) = &release.claim_token {
        if token != &held.token {
            return Err(conflict(state, "stale or missing claim_token"));
        }
    }
    match release.cause {
        ReleaseCause::Expiry => {
            if release.force {
                return Err(Error::Invalid("expiry has no --force".into()));
            }
            // A null pid is the pre-spawn window. Only a human release, or a
            // restart of a lost session, clears it. Expiry still refuses.
            if held.pid.is_none() {
                return Err(conflict(state, "null claim_pid is not expired"));
            }
            if !release.pid_gone {
                return Err(conflict(state, "lease pid is still live"));
            }
            Ok((REAPER, "expire"))
        }
        ReleaseCause::Human if release.claim_token.is_some() => {
            if release.force {
                return Err(Error::Invalid("MCP release has no --force".into()));
            }
            if held.pid.is_some() && !release.pid_gone {
                return Err(conflict(state, "lease pid is still live"));
            }
            Ok(("mcp", "release"))
        }
        ReleaseCause::Human => {
            if held.external && !release.pid_gone && !release.force {
                return Err(conflict(
                    state,
                    "external pid still matches; release needs --force",
                ));
            }
            Ok((HUMAN, "release"))
        }
        // Only the daemon builds this, for a run it started itself.
        ReleaseCause::Failed => {
            if held.external {
                return Err(conflict(state, "an external claim is not a failed run"));
            }
            Ok((DAEMON, "release"))
        }
        ReleaseCause::Restart => {
            if held.pid.is_some() {
                return Err(conflict(state, "restart is for a session with no pid"));
            }
            Ok((REAPER, "release"))
        }
    }
}

fn attach_miss(
    state: impl AsState,
    token: Option<&str>,
    external: bool,
    pid: Option<i64>,
    claim_token: &str,
) -> Error {
    if token != Some(claim_token) {
        return conflict(state, "stale or missing claim_token");
    }
    if external {
        return conflict(state, "external lease is not attached");
    }
    if pid.is_some() {
        return conflict(state, "claim_pid is already set");
    }
    conflict(state, "claim is not the unsupervised window")
}

fn clear_item_claim(
    tx: &Transaction,
    item_id: &str,
    state: ItemState,
    now: &str,
    token: Option<&str>,
    stamp: Option<&LeaseStamp>,
) -> Result<()> {
    let (sql, stamped) = claim_clear_sql(
        "items",
        CLEAR_ITEM_CLAIM_COLS,
        token.is_some(),
        stamp.is_some(),
    );
    let updated = exec_clear(
        tx,
        &sql,
        state.as_str(),
        now,
        item_id,
        token,
        stamp,
        stamped,
    )?;
    if updated != 1 {
        let message = if stamp.is_some() {
            "lease changed before expiry"
        } else {
            "stale or missing claim_token"
        };
        return Err(conflict(state, message));
    }
    Ok(())
}

fn clear_job_claim(
    tx: &Transaction,
    job_id: &str,
    state: JobState,
    now: &str,
    token: Option<&str>,
    stamp: Option<&LeaseStamp>,
) -> Result<()> {
    let (sql, stamped) = claim_clear_sql(
        "jobs",
        CLEAR_JOB_LEASE_COLS,
        token.is_some(),
        stamp.is_some(),
    );
    let updated = exec_clear(tx, &sql, state.as_str(), now, job_id, token, stamp, stamped)?;
    if updated != 1 {
        let message = if stamp.is_some() {
            "lease changed before expiry"
        } else {
            "stale or missing claim_token"
        };
        return Err(conflict(state, message));
    }
    Ok(())
}

/// `IS` so a null pid, pgid, starttime, or lease_until still matches.
fn claim_clear_sql(table: &str, cols: &str, token: bool, stamp: bool) -> (String, bool) {
    let mut sql = format!("UPDATE {table} SET state = ?1, updated_at = ?2, {cols} WHERE id = ?3");
    if token {
        sql.push_str(" AND claim_token = ?4");
    }
    if stamp {
        sql.push_str(
            " AND claim_external = ?5
              AND claim_pid IS ?6
              AND claim_pgid IS ?7
              AND claim_starttime IS ?8
              AND lease_until IS ?9
              AND (?10 = 0 OR (
                    lease_until IS NOT NULL
                    AND lease_until <= strftime('%Y-%m-%dT%H:%M:%SZ','now')
              ))",
        );
    }
    (sql, stamp)
}

fn exec_clear(
    tx: &Transaction,
    sql: &str,
    state: &str,
    now: &str,
    id: &str,
    token: Option<&str>,
    stamp: Option<&LeaseStamp>,
    stamped: bool,
) -> Result<usize> {
    let updated = match (token, stamp.filter(|_| stamped)) {
        (Some(token), Some(stamp)) => tx.execute(
            sql,
            params![
                state,
                now,
                id,
                token,
                if stamp.external { 1 } else { 0 },
                stamp.pid,
                stamp.pgid,
                stamp.starttime,
                stamp.lease_until,
                if stamp.require_expired { 1 } else { 0 },
            ],
        )?,
        (Some(token), None) => tx.execute(sql, params![state, now, id, token])?,
        (None, None) => tx.execute(sql, params![state, now, id])?,
        (None, Some(_)) => {
            return Err(Error::Invalid(
                "expiry stamp requires the claim token".into(),
            ));
        }
    };
    Ok(updated)
}

fn set_item_state(tx: &Transaction, item_id: &str, state: ItemState, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE items SET state = ?1, updated_at = ?2 WHERE id = ?3",
        params![state.as_str(), now, item_id],
    )?;
    Ok(())
}

fn set_job_state(tx: &Transaction, job_id: &str, state: JobState, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE jobs SET state = ?1, updated_at = ?2 WHERE id = ?3",
        params![state.as_str(), now, job_id],
    )?;
    Ok(())
}

fn open_point_count(tx: &Transaction, item_id: &str) -> Result<i64> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM open_points WHERE item_id = ?1 AND status = 'open'",
        params![item_id],
        |row| row.get(0),
    )?;
    Ok(count)
}

fn find_external(tx: &Transaction, source: &str, external_id: &str) -> Result<Option<String>> {
    let id = tx
        .query_row(
            "SELECT id FROM items WHERE source = ?1 AND external_id = ?2",
            params![source, external_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(id)
}

fn load_item(tx: &Transaction, item_id: &str) -> Result<Item> {
    let row = tx
        .query_row(
            "SELECT title, state, kind, repo, target_branch, plan_json, claim_token,
                    claim_external, claim_pid
             FROM items WHERE id = ?1",
            params![item_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((
        title,
        state,
        kind,
        repo,
        target_branch,
        plan_json,
        claim_token,
        claim_external,
        claim_pid,
    )) = row
    else {
        return Err(Error::NotFound(item_id.to_string()));
    };
    Ok(Item {
        title,
        state: ItemState::parse(&state)?,
        kind,
        repo,
        target_branch,
        plan_json,
        claim_token,
        claim_external: claim_external != 0,
        claim_pid,
    })
}

fn load_job(tx: &Transaction, job_id: &str) -> Result<Job> {
    let row = tx
        .query_row(
            "SELECT item_id, state, claim_token, claim_external, claim_pid,
                    implementer_worker, blocked_reason
             FROM jobs WHERE id = ?1",
            params![job_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        item_id,
        state,
        claim_token,
        claim_external,
        claim_pid,
        implementer_worker,
        blocked_reason,
    )) = row
    else {
        return Err(Error::NotFound(job_id.to_string()));
    };
    Ok(Job {
        item_id,
        state: JobState::parse(&state)?,
        claim_token,
        claim_external: claim_external != 0,
        claim_pid,
        implementer_worker,
        blocked_reason,
    })
}

#[allow(clippy::too_many_arguments)]
fn event(
    tx: &Transaction,
    now: &str,
    actor: &str,
    item_id: Option<&str>,
    job_id: Option<&str>,
    kind: &str,
    from_state: Option<&str>,
    to_state: Option<&str>,
    detail: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO events (at, actor, item_id, job_id, kind, from_state, to_state, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![now, actor, item_id, job_id, kind, from_state, to_state, detail],
    )?;
    Ok(())
}

fn with_tx<T>(
    conn: &mut Connection,
    body: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = body(&tx)?;
    tx.commit()?;
    Ok(value)
}

trait AsState {
    fn as_state(&self) -> String;
}

impl AsState for ItemState {
    fn as_state(&self) -> String {
        self.as_str().to_string()
    }
}

impl AsState for JobState {
    fn as_state(&self) -> String {
        self.as_str().to_string()
    }
}

impl AsState for &str {
    fn as_state(&self) -> String {
        (*self).to_string()
    }
}

fn conflict(state: impl AsState, message: impl Into<String>) -> Error {
    Error::Conflict {
        state: state.as_state(),
        message: message.into(),
    }
}

fn sql_now(tx: &Transaction) -> Result<String> {
    let now = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now')", [], |row| {
        row.get(0)
    })?;
    Ok(now)
}

fn sql_lease_until(tx: &Transaction) -> Result<String> {
    let until = tx.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now','+900 seconds')",
        [],
        |row| row.get(0),
    )?;
    Ok(until)
}

/// Set or clear a card's project tag. `only_if_unset` is the automatic path:
/// it writes only over NULL, never over a tag or an explicit clear (''), and
/// never on a dropped card. Returns whether the row changed.
pub(crate) fn set_project(
    conn: &mut Connection,
    item_id: &str,
    tag: &str,
    actor: &str,
    only_if_unset: bool,
) -> Result<bool> {
    let tag = normalize_project(tag)?.unwrap_or_default();
    with_tx(conn, |tx| {
        let item = load_item(tx, item_id)?;
        let current: Option<String> = tx.query_row(
            "SELECT project FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        if only_if_unset && (current.is_some() || item.state == ItemState::Dropped) {
            return Ok(false);
        }
        if current.as_deref() == Some(tag.as_str()) {
            return Ok(false);
        }
        let now = sql_now(tx)?;
        tx.execute(
            "UPDATE items SET project = ?1 WHERE id = ?2",
            params![tag, item_id],
        )?;
        let detail = if tag.is_empty() { "cleared".to_string() } else { tag.clone() };
        event(
            tx,
            &now,
            actor,
            Some(item_id),
            None,
            "project",
            Some(item.state.as_str()),
            Some(item.state.as_str()),
            Some(&detail),
        )?;
        Ok(true)
    })
}

/// Trim, drop one leading `#`, and store lowercase. Empty is no tag.
pub(crate) fn normalize_project(raw: &str) -> Result<Option<String>> {
    let trimmed = raw.trim();
    let text = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if text.is_empty() {
        return Ok(None);
    }
    let ok = text.chars().count() <= 32
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        return Err(Error::Invalid(
            "project must be 1 to 32 letters, digits, '-' or '_'".into(),
        ));
    }
    Ok(Some(text.to_ascii_lowercase()))
}

fn normalize_title(raw: &str) -> Result<String> {
    let line = raw.lines().next().unwrap_or("");
    let title = line.trim();
    if title.is_empty() {
        return Err(Error::Invalid("title is empty".into()));
    }
    if title.chars().count() > TITLE_MAX_CHARS {
        return Err(Error::Invalid("title exceeds 120 chars".into()));
    }
    Ok(title.to_string())
}

fn path_to_utf8(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::Invalid("repo path is not utf-8".into()))
}

/// The claim that is waiting on a Claude question.
pub struct QuestionHold {
    pub item_id: String,
    pub on_job: bool,
    pub id: String,
    pub role: Role,
    pub permission_mode: Option<String>,
    pub question: String,
}

/// A claimed Claude session the pane sweep should look at.
pub struct PaneWatch {
    pub item_id: String,
    pub role: Role,
    pub mode: String,
    pub has_question: bool,
}

/// The row a reused Claude hook should file a question on.
#[derive(Debug)]
pub struct HookTarget {
    pub on_job: bool,
    pub id: String,
}

/// The named row when it is claimed. Otherwise the card's only live claim.
/// Zero or several live claims are not guessed. `record_question` stays strict.
pub fn hook_ask_target(conn: &Connection, id: &str) -> Result<HookTarget> {
    let item_claimed: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM items WHERE id = ?1 AND claim_token IS NOT NULL",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    if item_claimed.is_some() {
        return Ok(HookTarget {
            on_job: false,
            id: id.to_string(),
        });
    }
    let job: Option<(String, bool)> = conn
        .query_row(
            "SELECT item_id, claim_token IS NOT NULL FROM jobs WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let item_id = match job {
        Some((_item_id, true)) => {
            return Ok(HookTarget {
                on_job: true,
                id: id.to_string(),
            });
        }
        Some((item_id, false)) => item_id,
        None => {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM items WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(Error::NotFound(id.to_string()));
            }
            id.to_string()
        }
    };
    only_live_claim(conn, &item_id)
}

fn only_live_claim(conn: &Connection, item_id: &str) -> Result<HookTarget> {
    let mut found = Vec::new();
    let item_live: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM items WHERE id = ?1 AND claim_token IS NOT NULL",
            params![item_id],
            |row| row.get(0),
        )
        .optional()?;
    if item_live.is_some() {
        found.push(HookTarget {
            on_job: false,
            id: item_id.to_string(),
        });
    }
    let mut stmt = conn.prepare(
        "SELECT id FROM jobs
         WHERE item_id = ?1 AND claim_token IS NOT NULL
         ORDER BY id",
    )?;
    let rows = stmt.query_map(params![item_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        found.push(HookTarget {
            on_job: true,
            id: row?,
        });
    }
    match found.len() {
        1 => Ok(found.pop().expect("one live claim")),
        0 => {
            let state = item_state_name(conn, item_id)?;
            Err(conflict(state.as_str(), "no live claim"))
        }
        _ => Err(conflict("ambiguous", "more than one live claim")),
    }
}

/// Store one question on the claim `id` names. An unclaimed row is refused.
pub fn record_question(
    conn: &mut Connection,
    on_job: bool,
    id: &str,
    question: &str,
) -> Result<String> {
    if question.len() > DOC_MAX {
        return Err(Error::Invalid("question exceeds 256 KiB".into()));
    }
    with_tx(conn, |tx| {
        let now = sql_now(tx)?;
        if on_job {
            let job = load_job(tx, id)?;
            let updated = tx.execute(
                "UPDATE jobs SET
                    question_json = ?1,
                    blocked_reason = CASE
                        WHEN blocked_reason IS NULL OR blocked_reason = 'question' THEN 'question'
                        ELSE blocked_reason
                    END,
                    updated_at = ?2
                 WHERE id = ?3 AND claim_token IS NOT NULL",
                params![question, now, id],
            )?;
            if updated != 1 {
                return Err(conflict(job.state, "no live claim"));
            }
            tx.execute(
                "UPDATE items SET pane_wait = NULL, updated_at = ?1 WHERE id = ?2",
                params![now, job.item_id],
            )?;
            return Ok(job.item_id);
        }
        let item = load_item(tx, id)?;
        let updated = tx.execute(
            "UPDATE items SET question_json = ?1, pane_wait = NULL, updated_at = ?2
             WHERE id = ?3 AND claim_token IS NOT NULL",
            params![question, now, id],
        )?;
        if updated != 1 {
            return Err(conflict(item.state, "no live claim"));
        }
        Ok(id.to_string())
    })
}

/// Item answers look at the item, then a claimed job of that card.
/// A job answer looks only at that job.
pub fn question_hold(conn: &Connection, on_job: bool, id: &str) -> Result<QuestionHold> {
    if on_job {
        return job_hold(conn, id);
    }
    let item_question: Option<String> = conn
        .query_row(
            "SELECT question_json FROM items
             WHERE id = ?1 AND claim_token IS NOT NULL AND question_json IS NOT NULL",
            params![id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if item_question.is_some() {
        return item_hold(conn, id);
    }
    let job_id: Option<String> = conn
        .query_row(
            "SELECT id FROM jobs
             WHERE item_id = ?1 AND claim_token IS NOT NULL AND question_json IS NOT NULL
             ORDER BY updated_at, id LIMIT 1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    match job_id {
        Some(job_id) => job_hold(conn, &job_id),
        None => {
            let state = item_state_name(conn, id)?;
            Err(conflict(state.as_str(), "no question is waiting"))
        }
    }
}

fn item_hold(conn: &Connection, id: &str) -> Result<QuestionHold> {
    conn.query_row(
        "SELECT claim_role, question_json FROM items
         WHERE id = ?1 AND claim_token IS NOT NULL AND question_json IS NOT NULL",
        params![id],
        |row| {
            let role: String = row.get(0)?;
            let question: String = row.get(1)?;
            Ok((role, question))
        },
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(id.to_string()))
    .and_then(|(role, question)| {
        Ok(QuestionHold {
            item_id: id.to_string(),
            on_job: false,
            id: id.to_string(),
            role: Role::parse(&role)?,
            permission_mode: None,
            question,
        })
    })
}

fn job_hold(conn: &Connection, id: &str) -> Result<QuestionHold> {
    let found = conn
        .query_row(
            "SELECT item_id, claim_role, permission_mode, question_json FROM jobs
             WHERE id = ?1 AND claim_token IS NOT NULL AND question_json IS NOT NULL",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((item_id, role, permission_mode, question)) = found else {
        let state = conn
            .query_row("SELECT state FROM jobs WHERE id = ?1", params![id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        return match state {
            Some(state) => Err(conflict(state.as_str(), "no question is waiting")),
            None => Err(Error::NotFound(id.to_string())),
        };
    };
    Ok(QuestionHold {
        item_id,
        on_job: true,
        id: id.to_string(),
        role: Role::parse(&role)?,
        permission_mode,
        question,
    })
}

/// Drop the question only when it is still the one that was answered.
pub fn clear_answered(conn: &mut Connection, hold: &QuestionHold) -> Result<()> {
    with_tx(conn, |tx| {
        let now = sql_now(tx)?;
        if hold.on_job {
            tx.execute(
                "UPDATE jobs SET
                    question_json = NULL,
                    blocked_reason = CASE
                        WHEN blocked_reason = 'question' THEN NULL
                        ELSE blocked_reason
                    END,
                    updated_at = ?1
                 WHERE id = ?2 AND question_json = ?3",
                params![now, hold.id, hold.question],
            )?;
        } else {
            tx.execute(
                "UPDATE items SET question_json = NULL, updated_at = ?1
                 WHERE id = ?2 AND question_json = ?3",
                params![now, hold.id, hold.question],
            )?;
        }
        Ok(())
    })
}

/// Question text and pane text for a card. A live question hides the pane text.
pub fn visible_ask(conn: &Connection, item_id: &str) -> Result<(Option<String>, Option<String>)> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT question_json, pane_wait FROM items WHERE id = ?1",
            params![item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((item_question, pane_wait)) = row else {
        return Err(Error::NotFound(item_id.to_string()));
    };
    let question = if item_question.is_some() {
        item_question
    } else {
        conn.query_row(
            "SELECT question_json FROM jobs
             WHERE item_id = ?1 AND claim_token IS NOT NULL AND question_json IS NOT NULL
             ORDER BY updated_at, id LIMIT 1",
            params![item_id],
            |row| row.get(0),
        )
        .optional()?
    };
    let pane_wait = pane_wait.filter(|text| !text.is_empty());
    Ok((question, pane_wait))
}

pub fn pane_watches(conn: &Connection) -> Result<Vec<PaneWatch>> {
    let mut watches = Vec::new();
    let mut items = conn.prepare(
        "SELECT i.id, i.claim_role,
                CASE WHEN i.question_json IS NOT NULL OR EXISTS (
                    SELECT 1 FROM jobs j
                    WHERE j.item_id = i.id AND j.claim_token IS NOT NULL
                      AND j.question_json IS NOT NULL
                ) THEN 1 ELSE 0 END
         FROM items i
         WHERE i.claim_token IS NOT NULL AND i.adapter = 'claude' AND i.claim_role IS NOT NULL",
    )?;
    let rows = items.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (item_id, role, has) = row?;
        let Ok(role) = Role::parse(&role) else {
            continue;
        };
        watches.push(PaneWatch {
            item_id,
            role,
            mode: "auto".into(),
            has_question: has != 0,
        });
    }
    let mut jobs = conn.prepare(
        "SELECT i.id, j.claim_role, COALESCE(NULLIF(j.permission_mode, ''), 'auto'),
                CASE WHEN j.question_json IS NOT NULL OR i.question_json IS NOT NULL
                     THEN 1 ELSE 0 END
         FROM jobs j JOIN items i ON i.id = j.item_id
         WHERE j.claim_token IS NOT NULL AND i.adapter = 'claude' AND j.claim_role IS NOT NULL",
    )?;
    let rows = jobs.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let (item_id, role, mode, has) = row?;
        let Ok(role) = Role::parse(&role) else {
            continue;
        };
        watches.push(PaneWatch {
            item_id,
            role,
            mode,
            has_question: has != 0,
        });
    }
    Ok(watches)
}

/// `None` clears the pane text. A live question is left alone.
pub fn note_pane(conn: &mut Connection, item_id: &str, text: Option<&str>) -> Result<()> {
    with_tx(conn, |tx| {
        let now = sql_now(tx)?;
        match text {
            Some(text) => {
                let clipped: String = text.chars().take(4000).collect();
                tx.execute(
                    "UPDATE items SET pane_wait = ?1, updated_at = ?2
                     WHERE id = ?3 AND claim_token IS NOT NULL AND question_json IS NULL
                       AND NOT EXISTS (
                         SELECT 1 FROM jobs
                         WHERE jobs.item_id = items.id AND jobs.claim_token IS NOT NULL
                           AND jobs.question_json IS NOT NULL
                       )",
                    params![clipped, now, item_id],
                )?;
            }
            None => {
                tx.execute(
                    "UPDATE items SET pane_wait = NULL, updated_at = ?1
                     WHERE id = ?2 AND pane_wait IS NOT NULL",
                    params![now, item_id],
                )?;
            }
        }
        Ok(())
    })
}

fn item_state_name(conn: &Connection, id: &str) -> Result<String> {
    conn.query_row(
        "SELECT state FROM items WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(id.to_string()))
}

pub(crate) fn new_id(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 16];
    fill_random(&mut bytes)?;
    let mut id = String::with_capacity(prefix.len() + 1 + 32);
    id.push_str(prefix);
    id.push('_');
    push_hex(&mut id, &bytes);
    Ok(id)
}

fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    fill_random(&mut bytes)?;
    let mut token = String::with_capacity(64);
    push_hex(&mut token, &bytes);
    Ok(token)
}

fn fill_random(buf: &mut [u8]) -> Result<()> {
    let mut file = std::fs::File::open("/dev/urandom")?;
    std::io::Read::read_exact(&mut file, buf)?;
    Ok(())
}

pub(crate) fn https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() > "https://".len()
        && url.len() <= 500
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c == '<' || c == '"' || c == '\'')
}

fn push_hex(out: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use rusqlite::params;

    const PLAN: &str = r#"{"summary":"One paragraph.","jobs":[{"title":"Pin the walk","acceptance":"doctor warns"}]}"#;
    const REVIEW: &str = r#"{"verdict":"comments"}"#;

    fn mem() -> Connection {
        open_in_memory().unwrap()
    }

    #[test]
    fn mentions_are_a_list_and_one_object_still_works() {
        let both = serde_json::json!({
            "messages": [{
                "text": "hi",
                "mention": {"id": "aad-1", "name": "Yuki"},
                "mentions": []
            }]
        });
        assert!(message_drafts_from(both.as_object().unwrap()).is_err());

        let ada = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let bea = "bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee";
        let list = serde_json::json!({
            "messages": [{
                "text": "hi @Ada",
                "mentions": [
                    {"id": ada, "name": "Ada"},
                    {"id": bea, "name": "Bea"}
                ]
            }]
        });
        let drafts = message_drafts_from(list.as_object().unwrap()).unwrap();
        assert_eq!(drafts[0].mentions.len(), 2);
        assert_eq!(drafts[0].mentions[0].1, "Ada");

        let again = serde_json::json!({
            "messages": [{
                "text": "hi",
                "mentions": [
                    {"id": ada, "name": "Ada"},
                    {"id": ada, "name": "Ada"}
                ]
            }]
        });
        assert!(message_drafts_from(again.as_object().unwrap()).is_err());

        let loose = serde_json::json!({
            "messages": [{"text": "hi", "mention": {"id": "aad-1", "name": "Yuki"}}]
        });
        let drafts = message_drafts_from(loose.as_object().unwrap()).unwrap();
        assert_eq!(drafts[0].mentions, vec![("aad-1".into(), "Yuki".into())]);

        let bad = serde_json::json!({
            "messages": [{"text": "hi", "mentions": [{"id": "aad-1", "name": "Yuki"}]}]
        });
        assert!(message_drafts_from(bad.as_object().unwrap()).is_err());
    }

    #[test]
    fn a_draft_to_a_bare_chat_id_names_its_first_mention() {
        let mention = vec![("00000000-0000-4000-8000-000000000001".to_string(), "Pat Example".to_string())];
        let to = draft_to(&serde_json::json!("19:abc_def@unq.gbl.spaces"), &mention).unwrap();
        let target = crate::teams::parse_reply_to(&to).unwrap();
        assert_eq!(target.kind, "chat");
        assert_eq!(target.chat_id.as_deref(), Some("19:abc_def@unq.gbl.spaces"));
        assert_eq!(target.sender_name, "Pat Example");
        assert_eq!(target.sender_kind, "person");
        // An object with no sender takes the mention too.
        let to = draft_to(&serde_json::json!({"kind": "chat", "chatId": "19:x@thread.v2"}), &mention).unwrap();
        assert!(crate::teams::parse_reply_to(&to).is_ok());
        let err = draft_to(&serde_json::json!("19:abc@unq.gbl.spaces"), &[]).unwrap_err();
        assert!(err.to_string().contains("needs mentions"), "{err}");
        assert!(draft_to(&serde_json::json!("Pat Example"), &mention).is_err());
        assert!(draft_to(&serde_json::json!(7), &mention).is_err());
        let mut object = serde_json::Map::new();
        object.insert("messages".into(), serde_json::json!([{
            "text": "Hi @Pat Example",
            "to": "19:abc_def@unq.gbl.spaces",
            "mentions": [{"id": "00000000-0000-4000-8000-000000000001", "name": "Pat Example"}],
            "why": "owner"
        }]));
        let drafts = message_drafts_from(&object).unwrap();
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].target_json.as_deref().unwrap().contains("19:abc_def@unq.gbl.spaces"));
    }

    #[test]
    fn automatic_tagging_writes_only_over_no_tag() {
        let mut conn = mem();
        let project_of = |conn: &Connection, id: &str| -> Option<String> {
            conn.query_row("SELECT project FROM items WHERE id = ?1", params![id], |row| row.get(0))
                .unwrap()
        };
        let mut raw = intake(false);
        raw.external_id = Some("m-auto".into());
        let id = create_item(&mut conn, raw.clone()).unwrap();
        assert_eq!(project_of(&conn, &id), None);
        assert!(set_project(&mut conn, &id, "homepage", "keel", true).unwrap());
        assert!(!set_project(&mut conn, &id, "salary", "keel", true).unwrap());
        assert_eq!(project_of(&conn, &id).as_deref(), Some("homepage"));
        // A person may move it, or clear it, and a clear stays.
        assert!(set_project(&mut conn, &id, "#Salary", HUMAN, false).unwrap());
        assert!(set_project(&mut conn, &id, "", HUMAN, false).unwrap());
        assert_eq!(project_of(&conn, &id).as_deref(), Some(""));
        assert!(!set_project(&mut conn, &id, "homepage", "keel", true).unwrap());
        // An explicit empty tag at create is a clear too.
        raw.external_id = Some("m-empty".into());
        raw.project = Some(String::new());
        let cleared = create_item(&mut conn, raw).unwrap();
        assert_eq!(project_of(&conn, &cleared).as_deref(), Some(""));
        assert!(set_project(&mut conn, &id, "bad tag", HUMAN, false).is_err());
    }

    #[test]
    fn project_tag_drops_one_hash_and_a_repeat_keeps_the_first() {
        assert_eq!(
            normalize_project("#Plant").unwrap().as_deref(),
            Some("plant")
        );
        assert_eq!(
            normalize_project("plant").unwrap().as_deref(),
            Some("plant")
        );
        assert_eq!(normalize_project("  ").unwrap(), None);
        assert_eq!(normalize_project("#").unwrap(), None);
        assert!(normalize_project("##plant").is_err());
        assert!(normalize_project("has space").is_err());
        assert!(normalize_project(&"a".repeat(33)).is_err());

        let mut conn = mem();
        let mut raw = intake(false);
        raw.external_id = Some("m-plant".into());
        raw.project = Some("#Plant".into());
        let id = create_item(&mut conn, raw.clone()).unwrap();
        let stored: Option<String> = conn
            .query_row(
                "SELECT project FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some("plant"));
        raw.project = Some("other".into());
        raw.title = "A different title".into();
        assert_eq!(create_item(&mut conn, raw).unwrap(), id);
        let stored: Option<String> = conn
            .query_row(
                "SELECT project FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some("plant"));
    }

    fn intake(repo: bool) -> RawIntake {
        RawIntake {
            source: "cli".into(),
            external_id: None,
            title: "Pin the walk".into(),
            body: "Say what happens at 400 files".into(),
            repo: repo.then(|| PathBuf::from("/tmp/repo")),
            target_branch: repo.then(|| "main".into()),
            kind: "code".into(),
            drop_reason: None,
            link: None,
            adapter: None,
            reply_target: None,
            project: None,
        }
    }

    fn item(conn: &mut Connection) -> String {
        create_item(conn, intake(true)).unwrap()
    }

    fn item_state(conn: &mut Connection, id: &str) -> String {
        conn.query_row(
            "SELECT state FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn job_state(conn: &mut Connection, id: &str) -> String {
        conn.query_row("SELECT state FROM jobs WHERE id = ?1", params![id], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn claim_token_item(conn: &mut Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT claim_token FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn claim_token_job(conn: &mut Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT claim_token FROM jobs WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn blocked(conn: &mut Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT blocked_reason FROM jobs WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn point_status(conn: &mut Connection, id: &str) -> String {
        conn.query_row(
            "SELECT status FROM open_points WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn conflict_of(err: Result<()>) -> (String, String) {
        match err {
            Err(Error::Conflict { state, message }) => (state, message),
            other => panic!("expected conflict, got {other:?}"),
        }
    }

    fn to_plan_review(conn: &mut Connection) -> String {
        let id = item(conn);
        let claim = claim_item(conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(conn, &id, &claim.token, PLAN, DetachedWorktree::unchanged()).unwrap();
        id
    }

    fn to_approved(conn: &mut Connection) -> (String, String) {
        let id = to_plan_review(conn);
        let jobs = approve(conn, &id, "abc123").unwrap();
        assert_eq!(jobs.len(), 1);
        (id, jobs[0].clone())
    }

    fn to_implementing(conn: &mut Connection) -> (String, String, Claim) {
        let (id, job) = to_approved(conn);
        let claim = claim_job(conn, &job, ClaimSpec::daemon("grok:impl", Role::Implement)).unwrap();
        (id, job, claim)
    }

    #[test]
    fn expiry_stamp_rejects_a_moved_or_unexpired_lease() {
        let mut conn = mem();
        let (_id, job, claim) = to_implementing(&mut conn);
        attach_process(&mut conn, &job, &claim.token, 50, 50, "start").unwrap();
        let lease_until: String = conn
            .query_row(
                "SELECT lease_until FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        let stamp = |pid: i64, require_expired: bool| LeaseStamp {
            external: false,
            pid: Some(pid),
            pgid: Some(pid),
            starttime: Some("start".into()),
            lease_until: Some(lease_until.clone()),
            require_expired,
        };
        let mut moved = Release::expiry(true);
        moved.stamp = Some(stamp(99, false));
        let err = release_job(&mut conn, &job, moved).unwrap_err();
        assert!(
            err.to_string().contains("lease changed before expiry"),
            "{err}"
        );
        assert_eq!(job_state(&mut conn, &job), "implementing");

        let mut unexpired = Release::expiry(true);
        unexpired.stamp = Some(stamp(50, true));
        let err = release_job(&mut conn, &job, unexpired).unwrap_err();
        assert!(
            err.to_string().contains("lease changed before expiry"),
            "{err}"
        );
        assert_eq!(job_state(&mut conn, &job), "implementing");

        let mut matched = Release::expiry(true);
        matched.stamp = Some(stamp(50, false));
        release_job(&mut conn, &job, matched).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
    }

    fn to_ready(conn: &mut Connection) -> (String, String) {
        let (id, job, claim) = to_implementing(conn);
        submit_implement(
            conn,
            &job,
            &claim.token,
            "def456",
            ImplementWorktree::ready(),
        )
        .unwrap();
        (id, job)
    }

    fn to_feedback(conn: &mut Connection) -> (String, String) {
        let (id, job) = to_ready(conn);
        let claim = claim_job(conn, &job, ClaimSpec::daemon("claude:rev", Role::Review)).unwrap();
        submit_review(
            conn,
            &job,
            &claim.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        (id, job)
    }

    fn to_awaiting_merge(conn: &mut Connection) -> (String, String) {
        let (id, job) = to_feedback(conn);
        accept_job(conn, &job).unwrap();
        (id, job)
    }

    #[test]
    fn create_lands_in_inbox_and_is_idempotent_per_external_id() {
        let mut conn = mem();
        let id = item(&mut conn);
        assert_eq!(item_state(&mut conn, &id), "inbox");
        let mut again = intake(true);
        again.external_id = None;
        let second = create_item(&mut conn, again).unwrap();
        assert_ne!(id, second);

        let mut keyed = intake(false);
        keyed.external_id = Some("ext-1".into());
        keyed.source = "cli".into();
        let first = create_item(&mut conn, keyed.clone()).unwrap();
        let repeat = create_item(&mut conn, keyed).unwrap();
        assert_eq!(first, repeat);

        let kinds: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT kind FROM events WHERE item_id = ?1 ORDER BY id")
                .unwrap();
            stmt.query_map(params![id], |row| row.get(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect()
        };
        assert_eq!(kinds, vec!["create".to_string()]);
    }

    #[test]
    fn create_stores_the_adapter_and_a_repeat_keeps_it() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.source = "teams".into();
        raw.external_id = Some("m-9".into());
        raw.adapter = Some("claude".into());
        let id = create_item(&mut conn, raw.clone()).unwrap();
        let stored = |conn: &Connection, id: &str| -> String {
            conn.query_row(
                "SELECT adapter FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(stored(&conn, &id), "claude");
        raw.adapter = Some("grok".into());
        raw.title = "A later title".into();
        assert_eq!(create_item(&mut conn, raw).unwrap(), id);
        assert_eq!(stored(&conn, &id), "claude");

        let bare = create_item(&mut conn, intake(false)).unwrap();
        assert_eq!(stored(&conn, &bare), "grok");
        let mut bad = intake(false);
        bad.adapter = Some("codex".into());
        assert!(matches!(
            create_item(&mut conn, bad),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn board_file_stores_a_repo_and_leaves_a_miss_in_the_inbox() {
        let mut conn = mem();
        let mut cli = intake(false);
        cli.source = "cli".into();
        let cli_id = create_item(&mut conn, cli).unwrap();
        let filed: i64 = conn
            .query_row(
                "SELECT filed FROM items WHERE id = ?1",
                params![cli_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(filed, 1);

        let root = std::env::temp_dir().join(format!(
            "keel-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let repo_text = repo.to_str().unwrap();

        let mut board = intake(false);
        board.source = "board".into();
        board.title = "Wait".into();
        board.body = "plain request".into();
        let id = create_item(&mut conn, board).unwrap();
        let draft = take_board_file(&mut conn).unwrap().unwrap();
        assert_eq!(draft.id, id);
        assert_eq!(draft.body, "plain request");
        let again = take_board_file(&mut conn).unwrap().unwrap();
        assert_eq!(again.id, id);
        let document = format!(
            r#"{{"title":"Flex the board","kind":"code","repo":"{repo}","branch":"feat/esp-flex","note":"eps"}}"#,
            repo = repo_text.replace('\\', "\\\\")
        );
        assert!(apply_board_file(&mut conn, &id, &document).unwrap());
        let (title, kind, stored_repo, branch, summary, filed, state_name): (
            String,
            String,
            String,
            String,
            String,
            i64,
            String,
        ) = conn
            .query_row(
                "SELECT title, kind, repo, target_branch, summary, filed, state FROM items WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(title, "Flex the board");
        assert_eq!(kind, "code");
        assert_eq!(stored_repo, repo_text);
        assert_eq!(branch, "feat/esp-flex");
        assert_eq!(summary, "");
        assert_eq!(filed, 1);
        assert_eq!(state_name, "inbox");

        let mut miss = intake(false);
        miss.source = "board".into();
        miss.title = "Miss".into();
        let miss_id = create_item(&mut conn, miss).unwrap();
        assert!(take_board_file(&mut conn).unwrap().is_some());
        assert!(!apply_board_file(
            &mut conn,
            &miss_id,
            r#"{"title":"Stay","kind":"code","repo":"","branch":"","note":"nothing matched"}"#,
        )
        .unwrap());
        let (summary, filed, state_name): (String, i64, String) = conn
            .query_row(
                "SELECT summary, filed, state FROM items WHERE id = ?1",
                params![miss_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(summary, "nothing matched");
        assert_eq!(filed, 1);
        assert_eq!(state_name, "inbox");

        let mut quiet = intake(false);
        quiet.source = "board".into();
        quiet.title = "Quiet".into();
        let quiet_id = create_item(&mut conn, quiet).unwrap();
        take_board_file(&mut conn).unwrap().unwrap();
        assert!(!apply_board_file(
            &mut conn,
            &quiet_id,
            r#"{"title":"Quiet","kind":"code","repo":"","branch":""}"#,
        )
        .unwrap());
        let summary: String = conn
            .query_row(
                "SELECT summary FROM items WHERE id = ?1",
                params![quiet_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(summary, "No repo matched. This stays in the inbox.");

        let mut ops = intake(false);
        ops.source = "board".into();
        ops.title = "Ops".into();
        ops.kind = "ops".into();
        let ops_id = create_item(&mut conn, ops).unwrap();
        take_board_file(&mut conn).unwrap().unwrap();
        assert!(apply_board_file(
            &mut conn,
            &ops_id,
            r#"{"title":"Rotate","kind":"ops","repo":"","branch":"","note":"outside git"}"#,
        )
        .unwrap());
        let (summary, kind): (String, String) = conn
            .query_row(
                "SELECT summary, kind FROM items WHERE id = ?1",
                params![ops_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "ops");
        assert_eq!(summary, "");

        let mut bad = intake(false);
        bad.source = "board".into();
        bad.title = "Bad".into();
        let bad_id = create_item(&mut conn, bad).unwrap();
        take_board_file(&mut conn).unwrap().unwrap();
        let err = apply_board_file(
            &mut conn,
            &bad_id,
            r#"{"title":"Bad","kind":"code","repo":"relative","branch":"feat/x"}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a git checkout"), "{err}");
        let err = apply_board_file(
            &mut conn,
            &bad_id,
            &format!(
                r#"{{"title":"Bad","kind":"code","repo":"{repo}","branch":"feat/../x"}}"#,
                repo = repo_text
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("branch is invalid"), "{err}");
        let filed: i64 = conn
            .query_row(
                "SELECT filed FROM items WHERE id = ?1",
                params![bad_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(filed, 2);
        assert!(!note_board_file_failure(&mut conn, &bad_id, "  ").unwrap());
        assert!(!note_board_file_failure(&mut conn, &bad_id, "herdr down").unwrap());
        let filed: i64 = conn
            .query_row(
                "SELECT filed FROM items WHERE id = ?1",
                params![bad_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(filed, 0);
        assert!(note_board_file_failure(&mut conn, &bad_id, "herdr down again").unwrap());
        let (filed, summary): (i64, String) = conn
            .query_row(
                "SELECT filed, summary FROM items WHERE id = ?1",
                params![bad_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(filed, 1);
        assert_eq!(summary, "herdr down again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn intake_rejects_oversize_title_and_body() {
        let mut conn = mem();
        let mut raw = intake(true);
        raw.title = "x".repeat(121);
        assert!(matches!(
            create_item(&mut conn, raw),
            Err(Error::Invalid(_))
        ));
        let mut raw = intake(true);
        raw.title = "  first line only  \nand more".into();
        let id = create_item(&mut conn, raw).unwrap();
        let title: String = conn
            .query_row(
                "SELECT title FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title, "first line only");
        let mut raw = intake(true);
        raw.body = "y".repeat(BODY_MAX + 1);
        assert!(matches!(
            create_item(&mut conn, raw),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn claim_plan_and_release_or_expiry_return_to_inbox() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        assert_eq!(claim.role, Role::Plan);
        assert_eq!(claim.token.len(), 64);
        assert!(!claim.lease_until.is_empty());
        assert_eq!(item_state(&mut conn, &id), "planning");
        assert!(claim_token_item(&mut conn, &id).is_some());
        let (state, message) = conflict_of(
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:other", Role::Plan)).map(|_| ()),
        );
        assert_eq!(state, "planning");
        assert!(message.contains("claim"), "{message}");

        release_item(&mut conn, &id, Release::human()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "inbox");
        assert!(claim_token_item(&mut conn, &id).is_none());

        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        assert!(!claim.token.is_empty());
        let (state, message) = conflict_of(release_item(&mut conn, &id, Release::expiry(true)));
        assert_eq!(state, "planning");
        assert!(message.contains("null claim_pid"), "{message}");
        assert_eq!(item_state(&mut conn, &id), "planning");
        release_item(&mut conn, &id, Release::human()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "inbox");
        let (state, _) = conflict_of(release_item(&mut conn, &id, Release::human()));
        assert_eq!(state, "inbox");

        claim_item(&mut conn, &id, ClaimSpec::daemon("claude:plan", Role::Plan)).unwrap();
        release_item(&mut conn, &id, Release::restart()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "inbox");
        let (kind, detail): (String, Option<String>) = conn
            .query_row(
                "SELECT kind, detail FROM events
                 WHERE item_id = ?1 AND kind = 'release'
                 ORDER BY id DESC LIMIT 1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "release");
        assert_eq!(detail.as_deref(), Some("restart"));
    }

    #[test]
    fn submit_plan_stores_json_and_rejects_depth_three_and_a_dirty_tree() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        let dirty = DetachedWorktree {
            clean: false,
            head_unchanged: true,
        };
        let (state, _) = conflict_of(submit_plan(&mut conn, &id, &claim.token, PLAN, dirty));
        assert_eq!(state, "planning");
        assert_eq!(item_state(&mut conn, &id), "planning");

        let moved = DetachedWorktree {
            clean: true,
            head_unchanged: false,
        };
        let (state, _) = conflict_of(submit_plan(&mut conn, &id, &claim.token, PLAN, moved));
        assert_eq!(state, "planning");

        let (state, _) = conflict_of(submit_plan(
            &mut conn,
            &id,
            "not-the-token",
            PLAN,
            DetachedWorktree::unchanged(),
        ));
        assert_eq!(state, "planning");

        let too_deep = r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child","subjobs":[{"title":"no"}]}]}]}"#;
        let err = submit_plan(
            &mut conn,
            &id,
            &claim.token,
            too_deep,
            DetachedWorktree::unchanged(),
        )
        .unwrap_err();
        match err {
            Error::Conflict { state, message } => {
                assert_eq!(state, "planning");
                assert!(message.contains("depth 3"), "{message}");
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(item_state(&mut conn, &id), "planning");

        let empty_sub = r#"{"summary":"s","jobs":[{"title":"t","acceptance":"a","subjobs":[]}]}"#;
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            empty_sub,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_plan_review");
        let stored: String = conn
            .query_row(
                "SELECT plan_json FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, empty_sub);
        assert!(claim_token_item(&mut conn, &id).is_none());
        let rev: i64 = conn
            .query_row(
                "SELECT plan_rev FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rev, 1);
        let jobs = approve(&mut conn, &id, "base").unwrap();
        assert_eq!(jobs.len(), 1);
        let (depth, parent): (i64, Option<String>) = conn
            .query_row(
                "SELECT depth, parent_job_id FROM jobs WHERE id = ?1",
                params![jobs[0]],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(depth, 1);
        assert!(parent.is_none());
    }

    #[test]
    fn validate_plan_json_allows_one_subjob_level_and_rejects_depth_three() {
        let err = validate_plan_json(
            r#"{"jobs":[{"title":"a","subjobs":[{"title":"b","subjobs":[{"title":"c"}]}]}]}"#,
        )
        .unwrap_err();
        match err {
            Error::Invalid(message) => assert!(message.contains("depth 3"), "{message}"),
            other => panic!("expected invalid, got {other:?}"),
        }
        let doc = validate_plan_json(
            r#"{"summary":"s","jobs":[{"title":"box","acceptance":"hold","subjobs":[{"title":"leaf","acceptance":"done"},{"title":"other"}]}]}"#,
        )
        .unwrap();
        assert_eq!(doc.jobs.len(), 1);
        assert_eq!(doc.jobs[0].title, "box");
        assert_eq!(doc.jobs[0].subjobs.len(), 2);
        assert_eq!(doc.jobs[0].subjobs[0].acceptance, "done");
        assert_eq!(doc.jobs[0].kind, "code");
        assert_eq!(doc.jobs[0].subjobs[1].title, "other");
        let doc = validate_plan_json(
            r#"{"jobs":[{"title":"look","kind":"findings","subjobs":[{"title":"ship","kind":"manual"}]}]}"#,
        )
        .unwrap();
        assert_eq!(doc.jobs[0].kind, "findings");
        assert_eq!(doc.jobs[0].subjobs[0].kind, "manual");
        assert!(validate_plan_json(r#"{"jobs":[{"title":"no","kind":"check"}]}"#).is_err());
        let doc = validate_plan_json(r#"{"summary":"s","jobs":[]}"#).unwrap();
        assert!(doc.jobs.is_empty());
        assert_eq!(doc.summary, "s");
        let err = validate_plan_json(r#"{"jobs":[{}]}"#).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        let err = validate_plan_json(r#"{"jobs":[{"title":"t","subjobs":{}}]}"#).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(validate_plan_json(&"x".repeat(DOC_MAX + 1)).is_err());
        let root = std::env::temp_dir().join(format!(
            "keel-plan-check-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let checkout = root.join("repo");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        let checkout_text = checkout.to_str().unwrap();
        let doc = validate_plan_json(&format!(
            r#"{{"summary":"s","repo":" {checkout_text} ","branch":" feat/x ","jobs":[]}}"#
        ))
        .unwrap();
        assert_eq!(doc.repo.as_deref(), Some(checkout_text));
        assert_eq!(doc.branch.as_deref(), Some("feat/x"));
        // The values are checked against the card, which may not need them.
        let slug =
            validate_plan_json(r#"{"summary":"s","repo":"owner/name","branch":"","jobs":[]}"#)
                .unwrap();
        assert_eq!(slug.repo.as_deref(), Some("owner/name"));
        assert!(slug.branch.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plan_fills_a_missing_repo_and_leaves_one_that_is_already_set() {
        let mut conn = mem();
        let root = std::env::temp_dir().join(format!(
            "keel-plan-repo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let repo_text = repo.to_str().unwrap();
        let document = format!(
            r#"{{"summary":"use this checkout","repo":"{repo}","branch":"feat/named","jobs":[]}}"#,
            repo = repo_text
        );

        let id = create_item(&mut conn, intake(false)).unwrap();
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            &document,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let (stored_repo, stored_branch): (String, String) = conn
            .query_row(
                "SELECT repo, target_branch FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_repo, repo_text);
        assert_eq!(stored_branch, "feat/named");

        let kept = item(&mut conn);
        let claim =
            claim_item(&mut conn, &kept, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &kept,
            &claim.token,
            &document,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let (stored_repo, stored_branch): (String, String) = conn
            .query_row(
                "SELECT repo, target_branch FROM items WHERE id = ?1",
                params![kept],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_repo, "/tmp/repo");
        assert_eq!(stored_branch, "main");

        // The card has its own checkout, so a slug or half a pair costs nothing.
        for ignored in [
            r#"{"summary":"s","repo":"owner/name","branch":"","jobs":[]}"#,
            r#"{"summary":"s","repo":"owner/name","branch":"main","jobs":[]}"#,
            r#"{"summary":"s","repo":"","branch":"bad..name","jobs":[]}"#,
        ] {
            let kept = item(&mut conn);
            let claim =
                claim_item(&mut conn, &kept, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
            submit_plan(
                &mut conn,
                &kept,
                &claim.token,
                ignored,
                DetachedWorktree::unchanged(),
            )
            .unwrap();
            let stored: (String, String) = conn
                .query_row(
                    "SELECT repo, target_branch FROM items WHERE id = ?1",
                    params![kept],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(stored, ("/tmp/repo".to_string(), "main".to_string()));
            assert_eq!(item_state(&mut conn, &kept), "awaiting_plan_review");
        }

        let mut ops = intake(false);
        ops.kind = "ops".into();
        let ops_id = create_item(&mut conn, ops).unwrap();
        let claim = claim_item(
            &mut conn,
            &ops_id,
            ClaimSpec::daemon("grok:plan", Role::Plan),
        )
        .unwrap();
        submit_plan(
            &mut conn,
            &ops_id,
            &claim.token,
            &document,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let stored: Option<String> = conn
            .query_row(
                "SELECT repo FROM items WHERE id = ?1",
                params![ops_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.is_none());

        let blank = create_item(&mut conn, intake(false)).unwrap();
        let claim = claim_item(
            &mut conn,
            &blank,
            ClaimSpec::daemon("grok:plan", Role::Plan),
        )
        .unwrap();
        let missing = r#"{"summary":"no checkout","repo":"/no/such","branch":"feat/x","jobs":[]}"#;
        let err = submit_plan(
            &mut conn,
            &blank,
            &claim.token,
            missing,
            DetachedWorktree::unchanged(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a git checkout"), "{err}");
        assert_eq!(item_state(&mut conn, &blank), "planning");
        let half = format!(r#"{{"summary":"half","repo":"{repo_text}","branch":"","jobs":[]}}"#);
        let err = submit_plan(
            &mut conn,
            &blank,
            &claim.token,
            &half,
            DetachedWorktree::unchanged(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("set together"), "{err}");

        set_item_repo(&mut conn, &blank, repo_text, "feat/from-card").unwrap();
        let (stored_repo, stored_branch): (String, String) = conn
            .query_row(
                "SELECT repo, target_branch FROM items WHERE id = ?1",
                params![blank],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_repo, repo_text);
        assert_eq!(stored_branch, "feat/from-card");
        let (state, message) =
            conflict_of(set_item_repo(&mut conn, &blank, repo_text, "feat/again"));
        assert_eq!(state, "planning");
        assert!(message.contains("already set"), "{message}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn needs_steps_block_approval_and_retry_without_a_note() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.kind = "ops".into();
        raw.title = "Touch prod".into();
        let id = create_item(&mut conn, raw).unwrap();
        let plan_claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &id,
            &plan_claim.token,
            r#"{"summary":"Touch prod.","jobs":[],"tools":["cms"]}"#,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        approve(&mut conn, &id, "unused").unwrap();
        let prepare = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"pending","ready":true,"needs":[{"label":"log in","command":"cms auth login","check":"cms auth status"}]}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        let needs = needs_steps(conn.query_row(
            "SELECT prepare_json FROM items WHERE id = ?1",
            params![id],
            |row| row.get::<_, Option<String>>(0),
        ).unwrap().as_deref());
        assert_eq!(needs.len(), 1);
        assert_eq!(needs[0].command, "cms auth login");
        assert!(approve_change(&mut conn, &id)
            .unwrap_err()
            .to_string()
            .contains("needs"));

        retry_needs(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "preparing");
        let prepare = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"ready","ready":true}"#,
        )
        .unwrap();
        approve_change(&mut conn, &id).unwrap();
        let apply = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"applied":false,"summary":"still blocked","needs":[{"label":"approve change","command":"change approve","check":""}]}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        assert!(approve_change(&mut conn, &id).is_err());
        retry_needs(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "applying");
        let apply = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        let err = submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"applied":true,"summary":"done","needs":[{"label":"still","command":"x","check":""}]}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("applied true"), "{err}");
        let err = submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"applied":false,"summary":"x","needs":[{"label":"x","command":"x","check":3}]}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("check must be a string"), "{err}");
    }

    #[test]
    fn one_click_approves_once_verifies_and_releases_only_approved_drafts() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.kind = "ops".into();
        raw.title = "Whitelist a member on UAT".into();
        raw.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, raw).unwrap();
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("claude:plan", Role::Plan)).unwrap();
        let plan = r#"{"summary":"Add the member.","jobs":[],"tools":["cmspp-cli"],"env":"UAT"}"#;
        submit_plan(&mut conn, &id, &claim.token, plan, DetachedWorktree::unchanged()).unwrap();
        assert_eq!(plan_env(plan).as_deref(), Some("uat"));
        assert_eq!(plan_env(r#"{"env":" "}"#), None);
        assert_eq!(
            one_click_candidates(&conn).unwrap(),
            vec![(id.clone(), plan.to_string())]
        );

        approve_one_click(&mut conn, &id, "uat").unwrap();
        assert_eq!(item_state(&mut conn, &id), "preparing");
        assert!(is_one_click(&conn, &id).unwrap());
        assert!(one_click_candidates(&conn).unwrap().is_empty());
        assert!(approve_one_click(&mut conn, &id, "uat").is_err());

        let prepare =
            claim_item(&mut conn, &id, ClaimSpec::daemon("claude:prepare", Role::Prepare)).unwrap();
        submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"orion.page.wallet.add_funds member_ids +100000000001","ready":true,"messages":[{"text":"Added 100000000001 on UAT."}]}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        // Nothing is sendable before the person approves.
        assert!(approved_unsent(&conn).unwrap().is_empty());

        approve_change(&mut conn, &id).unwrap();
        let approved: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE item_id = ?1 AND approved_at IS NOT NULL",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(approved, 1);
        // Approved, but apply has not landed: still nothing to send.
        assert!(approved_unsent(&conn).unwrap().is_empty());

        // Applied with no verify: held back, nothing sent.
        let apply = claim_item(&mut conn, &id, ClaimSpec::daemon("claude:apply", Role::Apply)).unwrap();
        submit_apply(&mut conn, &id, &apply.token, r#"{"summary":"added","applied":true}"#).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        assert!(approved_unsent(&conn).unwrap().is_empty());
        assert_eq!(
            apply_failure_summary(Some(r#"{"summary":"added","applied":true}"#)).as_deref(),
            Some("applied, but the change was not verified")
        );

        // Verify failed: held back with the reason.
        approve_change(&mut conn, &id).unwrap();
        let apply = claim_item(&mut conn, &id, ClaimSpec::daemon("claude:apply", Role::Apply)).unwrap();
        assert!(submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"added","applied":true,"verify":{"ok":false}}"#
        )
        .is_err());
        let failed = r#"{"summary":"added","applied":true,"verify":{"ok":false,"detail":"list is empty"}}"#;
        submit_apply(&mut conn, &id, &apply.token, failed).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        assert_eq!(
            apply_failure_summary(Some(failed)).as_deref(),
            Some("applied, but verify failed: list is empty")
        );
        assert!(approved_unsent(&conn).unwrap().is_empty());

        // Verified: done, and only the approved draft is released. No reply is required.
        approve_change(&mut conn, &id).unwrap();
        let apply = claim_item(&mut conn, &id, ClaimSpec::daemon("claude:apply", Role::Apply)).unwrap();
        submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"added","applied":true,"verify":{"ok":true,"detail":"read back"},"messages":[{"text":"extra"}]}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "done");
        let unsent = approved_unsent(&conn).unwrap();
        assert_eq!(unsent.len(), 1);
        let text: String = conn
            .query_row("SELECT text FROM messages WHERE id = ?1", params![unsent[0].0], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(text, "Added 100000000001 on UAT.");
        assert!(message_rows(&conn, &id)
            .iter()
            .any(|row| row.0 == "draft" && row.1 == "extra"));
    }

    #[test]
    fn a_manual_ops_card_does_not_stamp_or_release_drafts() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.kind = "ops".into();
        raw.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, raw).unwrap();
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        let plan = r#"{"summary":"s","jobs":[],"tools":["cms"],"env":"prod"}"#;
        submit_plan(&mut conn, &id, &claim.token, plan, DetachedWorktree::unchanged()).unwrap();
        approve(&mut conn, &id, "unused").unwrap();
        let prepare = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:prepare", Role::Prepare)).unwrap();
        submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"a=1","ready":true,"messages":[{"text":"done"}]}"#,
        )
        .unwrap();
        approve_change(&mut conn, &id).unwrap();
        let apply = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        submit_apply(&mut conn, &id, &apply.token, r#"{"summary":"set","applied":true,"reply":"set"}"#).unwrap();
        assert_eq!(item_state(&mut conn, &id), "done");
        assert!(approved_unsent(&conn).unwrap().is_empty());
    }

    #[test]
    fn ops_prepare_waits_for_approval_and_a_skip_stays_dropped() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.kind = "ops".into();
        raw.title = "Rotate the flag".into();
        let id = create_item(&mut conn, raw).unwrap();
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        let plan = r#"{"summary":"Show the flag, then set it.","jobs":[],"tools":["cms"]}"#;
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            plan,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "unused").unwrap();
        assert!(jobs.is_empty());
        assert_eq!(item_state(&mut conn, &id), "preparing");

        let bare = r#"{"summary":"no tools","jobs":[]}"#;
        conn.execute(
            "UPDATE items SET plan_json = ?1, state = 'awaiting_plan_review' WHERE id = ?2",
            params![bare, id],
        )
        .unwrap();
        assert!(approve(&mut conn, &id, "unused").is_err());
        conn.execute(
            "UPDATE items SET plan_json = ?1, state = 'preparing' WHERE id = ?2",
            params![plan, id],
        )
        .unwrap();

        assert!(plan_tools(r#"{"tools":["-rf"]}"#).is_err());
        assert!(plan_tools(r#"{"tools":["cms'"]}"#).is_err());
        assert!(plan_tools(r#"{"tools":[""]}"#).is_err());
        assert!(plan_tools(r#"{"summary":"s"}"#).unwrap().is_empty());

        let prepare = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        assert!(submit_prepare(&mut conn, &id, &prepare.token, r#"{"diff":""}"#).is_err());
        assert!(submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"would set flag=1"}"#
        )
        .is_err());
        assert!(submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"blocked","ready":false}"#
        )
        .is_err());
        submit_prepare(
            &mut conn,
            &id,
            &prepare.token,
            r#"{"diff":"NOT READY","ready":false,"summary":"prod would change"}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        assert!(claim_token_item(&mut conn, &id).is_none());
        assert!(approve_change(&mut conn, &id)
            .unwrap_err()
            .to_string()
            .contains("not ready"));

        reject_change(&mut conn, &id, "show the old value too").unwrap();
        assert_eq!(item_state(&mut conn, &id), "preparing");
        let again = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        release_item(&mut conn, &id, Release::human()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "preparing");
        assert!(claim_token_item(&mut conn, &id).is_none());
        let held = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        assert_ne!(held.token, again.token);
        submit_prepare(
            &mut conn,
            &id,
            &held.token,
            r#"{"diff":"old=0 new=1","ready":true}"#,
        )
        .unwrap();
        // messages was omitted, so a draft already on the card would stay.
        // A later prepare that sets messages replaces only unsent agent drafts.
        conn.execute(
            "UPDATE items SET state = 'preparing', reply_target = ?2 WHERE id = ?1",
            params![id, CHAT_TARGET],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (
                id, item_id, target_json, text, state, author, created_at
             ) VALUES
                ('m_agent', ?1, ?2, 'old draft', 'draft', 'agent', '2026-01-01T00:00:00Z'),
                ('m_human', ?1, ?2, 'keep mine', 'draft', 'human', '2026-01-01T00:00:01Z'),
                ('m_sent', ?1, ?2, 'already out', 'queued', 'agent', '2026-01-01T00:00:02Z')",
            params![id, CHAT_TARGET],
        )
        .unwrap();
        // The queued row needs a file name so it counts as handed off.
        conn.execute(
            "UPDATE messages SET file_name = 'keel-sent.json' WHERE id = 'm_sent'",
            [],
        )
        .unwrap();
        let drafting = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        submit_prepare(
            &mut conn,
            &id,
            &drafting.token,
            r#"{"diff":"old=0 new=1","ready":true,"messages":[{"text":"flag is about to change"}]}"#,
        )
        .unwrap();
        let rows = message_rows(&conn, &id);
        assert!(rows
            .iter()
            .any(|row| row.0 == "draft" && row.1 == "keep mine"));
        assert!(rows
            .iter()
            .any(|row| row.0 == "queued" && row.1 == "already out"));
        assert!(rows
            .iter()
            .any(|row| row.0 == "draft" && row.1 == "flag is about to change"));
        assert!(rows
            .iter()
            .any(|row| row.0 == "discarded" && row.1 == "old draft"));
        assert!(!rows
            .iter()
            .any(|row| row.0 == "draft" && row.1 == "old draft"));
        reject_change(&mut conn, &id, "leave the drafts").unwrap();
        let held_again = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:prepare", Role::Prepare),
        )
        .unwrap();
        submit_prepare(
            &mut conn,
            &id,
            &held_again.token,
            r#"{"diff":"old=0 new=1","ready":true,"messages":[]}"#,
        )
        .unwrap();
        let rows = message_rows(&conn, &id);
        assert!(rows
            .iter()
            .any(|row| { row.0 == "discarded" && row.1 == "flag is about to change" }));
        assert!(!rows
            .iter()
            .any(|row| row.0 == "draft" && row.1 == "flag is about to change"));
        assert!(rows
            .iter()
            .any(|row| row.0 == "draft" && row.1 == "keep mine"));
        conn.execute(
            "UPDATE items SET reply_target = NULL WHERE id = ?1",
            params![id],
        )
        .unwrap();

        approve_change(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "applying");
        let apply =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        assert!(submit_apply(&mut conn, &id, &apply.token, r#"{"summary":"flag is 1"}"#).is_err());
        submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"flag stayed 0","applied":false}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        assert_eq!(
            apply_failure_summary(Some(r#"{"summary":"flag stayed 0","applied":false}"#))
                .as_deref(),
            Some("flag stayed 0")
        );
        approve_change(&mut conn, &id).unwrap();
        let apply =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"flag is 1","applied":true}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "done");
        assert!(note(&mut conn, &id, "too late").is_err());
        assert!(reopen_item(&mut conn, &id).is_ok());
        assert_eq!(item_state(&mut conn, &id), "preparing");
        assert!(reopen_item(&mut conn, &id).is_err());

        let mut skip = intake(false);
        skip.external_id = Some("m-1".into());
        skip.source = "teams".into();
        skip.drop_reason = Some("chatter".into());
        skip.link = Some("https://teams.example/m/1".into());
        let skipped = create_item(&mut conn, skip.clone()).unwrap();
        assert_eq!(item_state(&mut conn, &skipped), "dropped");
        skip.title = "A different title".into();
        skip.drop_reason = None;
        let again_id = create_item(&mut conn, skip).unwrap();
        assert_eq!(again_id, skipped);
        assert_eq!(item_state(&mut conn, &skipped), "dropped");
        assert!(create_item(
            &mut conn,
            RawIntake {
                link: Some("http://teams.example/m".into()),
                ..intake(false)
            },
        )
        .is_err());
    }

    fn reply_target_of(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT reply_target FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn message_rows(conn: &Connection, id: &str) -> Vec<(String, String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT state, text, COALESCE(file_name, '') FROM messages
                 WHERE item_id = ?1 ORDER BY created_at, id",
            )
            .unwrap();
        stmt.query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
    }

    const CHAT_TARGET: &str = r#"{"kind":"chat","chatId":"19:abc@unq.gbl.spaces","senderId":"aad-1","senderName":"Yuki","senderKind":"person"}"#;

    #[test]
    fn an_applied_reply_is_drafted_only_when_a_target_is_stored() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.kind = "ops".into();
        raw.source = "teams".into();
        raw.external_id = Some("m-reply".into());
        raw.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, raw.clone()).unwrap();
        conn.execute(
            "UPDATE items SET state = 'applying' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        let apply =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        let err = submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"done","applied":true}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("reply"), "{err}");
        assert_eq!(item_state(&mut conn, &id), "applying");

        submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"not yet","applied":false,"reply":"ignore me"}"#,
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_approval");
        assert!(message_rows(&conn, &id).is_empty());

        conn.execute(
            "UPDATE items SET state = 'applying' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        let apply =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:apply", Role::Apply)).unwrap();
        submit_apply(
            &mut conn,
            &id,
            &apply.token,
            r#"{"summary":"landed","applied":true,"reply":"landed <x>"}"#,
        )
        .unwrap();
        let rows = message_rows(&conn, &id);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "draft");
        assert_eq!(rows[0].1, "landed <x>");
        let message_id: String = conn
            .query_row(
                "SELECT id FROM messages WHERE item_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        let prepared = prepare_send(&conn, &message_id, None).unwrap();
        assert!(!prepared.detail.contains("landed"), "{}", prepared.detail);
        assert_eq!(
            prepared.document["html"],
            "<p>🤖 {{@aad-1}} landed &lt;x&gt;</p>"
        );
        assert_eq!(prepared.document["mentions"][0]["name"], "Yuki");
        assert!(prepared.document.get("mention").is_none());
        commit_send(&mut conn, &message_id, &prepared).unwrap();
        assert!(commit_send(&mut conn, &message_id, &prepared).is_err());
        reopen_item(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "preparing");
        let rows = message_rows(&conn, &id);
        assert_eq!(rows[0].0, "queued");
        assert_eq!(rows[0].1, "🤖 landed <x>");
        let detail: String = conn
            .query_row(
                "SELECT detail FROM events WHERE item_id = ?1 AND kind = 'reply'",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!detail.contains("landed"), "{detail}");

        let mut bare = intake(false);
        bare.kind = "ops".into();
        let bare_id = create_item(&mut conn, bare).unwrap();
        conn.execute(
            "UPDATE items SET state = 'applying' WHERE id = ?1",
            params![bare_id],
        )
        .unwrap();
        let apply = claim_item(
            &mut conn,
            &bare_id,
            ClaimSpec::daemon("grok:apply", Role::Apply),
        )
        .unwrap();
        submit_apply(
            &mut conn,
            &bare_id,
            &apply.token,
            r#"{"summary":"flag is 1","applied":true,"reply":"should not store"}"#,
        )
        .unwrap();
        assert!(message_rows(&conn, &bare_id).is_empty());

        raw.reply_target = Some(
            r#"{"kind":"chat","chatId":"19:other","senderId":"z","senderName":"Zed","senderKind":"bot"}"#
                .into(),
        );
        raw.title = "A later title".into();
        assert_eq!(create_item(&mut conn, raw).unwrap(), id);
        assert_eq!(reply_target_of(&conn, &id).as_deref(), Some(CHAT_TARGET));
    }

    #[test]
    fn a_line_ending_reply_is_accepted_and_stored_with_newlines() {
        let mut conn = mem();
        let mut raw = intake(false);
        raw.kind = "ops".into();
        raw.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, raw).unwrap();
        let message_id = create_message(
            &mut conn,
            &id,
            NewMessage {
                text: "line1\nline2".into(),
                target_json: None,
                mentions: Vec::new(),
            },
        )
        .unwrap();
        let prepared = prepare_send(&conn, &message_id, Some("line1\r\nline2")).unwrap();
        assert_eq!(prepared.sent, "🤖 line1\nline2");
        commit_send(&mut conn, &message_id, &prepared).unwrap();
        let rows = message_rows(&conn, &id);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "queued");
        assert_eq!(rows[0].1, "🤖 line1\nline2");
        assert!(!rows[0].1.contains('\r'));
    }

    #[test]
    fn a_pull_request_drafts_a_reply_when_the_target_is_stored() {
        let mut conn = mem();
        let mut with_target = intake(true);
        with_target.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, with_target).unwrap();
        let mut without = intake(true);
        without.title = "No target".into();
        let other = create_item(&mut conn, without).unwrap();
        let url = "https://github.com/example/repo/pull/9";
        record_pr_url(&mut conn, "/tmp/repo", "main", url).unwrap();
        assert_eq!(
            message_rows(&conn, &id),
            vec![("draft".into(), format!("Opened {url}"), String::new())]
        );
        assert!(message_rows(&conn, &other).is_empty());

        record_pr_url(
            &mut conn,
            "/tmp/repo",
            "main",
            "https://github.com/example/repo/pull/10",
        )
        .unwrap();
        assert_eq!(message_rows(&conn, &id).len(), 1);

        let mut already = intake(true);
        already.title = "Already sent".into();
        already.reply_target = Some(CHAT_TARGET.into());
        let sent_id = create_item(&mut conn, already).unwrap();
        conn.execute(
            "INSERT INTO messages (
                id, item_id, target_json, text, state, author, created_at, file_name, queued_at
             ) VALUES ('m_sent', ?1, ?2, '🤖 already', 'queued', 'human', '2026-01-01T00:00:00Z', 'keel-sent.json', '2026-01-01T00:00:00Z')",
            params![sent_id, CHAT_TARGET],
        )
        .unwrap();
        record_pr_url(
            &mut conn,
            "/tmp/repo",
            "main",
            "https://github.com/example/repo/pull/11",
        )
        .unwrap();
        assert_eq!(message_rows(&conn, &sent_id).len(), 1);
        assert_eq!(message_rows(&conn, &id).len(), 1);
    }

    #[test]
    fn github_merge_and_close_are_stored_once_and_only_draft_a_reply() {
        let mut conn = mem();
        let mut with_target = intake(true);
        with_target.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, with_target).unwrap();
        let mut without = intake(true);
        without.title = "No target".into();
        let other = create_item(&mut conn, without).unwrap();
        let url = "https://github.com/example/repo/pull/9";
        record_pr_url(&mut conn, "/tmp/repo", "main", url).unwrap();
        // Not merged locally yet: GitHub is not asked about it.
        assert!(open_pull_requests(&conn).unwrap().is_empty());
        conn.execute("UPDATE items SET state = 'merged'", [])
            .unwrap();
        assert_eq!(
            open_pull_requests(&conn).unwrap(),
            vec![(url.to_string(), "/tmp/repo".to_string())]
        );

        assert!(record_pr_remote(&mut conn, url, &PrRemote::Open)
            .unwrap()
            .is_empty());
        let merged = PrRemote::Merged {
            at: "2026-12-22T10:00:00Z".into(),
            sha: "abc123".into(),
        };
        let mut ids = record_pr_remote(&mut conn, url, &merged).unwrap();
        ids.sort();
        let mut both = vec![id.clone(), other.clone()];
        both.sort();
        assert_eq!(ids, both);
        let (pr_state, at, sha, state): (String, String, String, String) = conn
            .query_row(
                "SELECT pr_state, pr_merged_at, pr_merge_sha, state FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(pr_state, "merged");
        assert_eq!(at, "2026-12-22T10:00:00Z");
        assert_eq!(sha, "abc123");
        assert_eq!(state, "merged");
        let rows = message_rows(&conn, &id);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.0 == "draft"), "{rows:?}");
        assert!(rows.iter().any(|row| row.1 == format!("Merged {url}")));
        assert!(message_rows(&conn, &other).is_empty());
        assert!(open_pull_requests(&conn).unwrap().is_empty());
        // A second answer changes nothing and drafts nothing.
        assert!(record_pr_remote(&mut conn, url, &merged)
            .unwrap()
            .is_empty());
        assert_eq!(message_rows(&conn, &id).len(), 2);

        let closed_url = "https://github.com/example/repo/pull/12";
        record_pr_url(&mut conn, "/tmp/repo", "main", closed_url).unwrap();
        assert_eq!(open_pull_requests(&conn).unwrap().len(), 1);
        record_pr_remote(&mut conn, closed_url, &PrRemote::Closed).unwrap();
        let pr_state: String = conn
            .query_row(
                "SELECT pr_state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pr_state, "closed");
        assert_eq!(message_rows(&conn, &id).len(), 2);
    }

    #[test]
    fn a_closed_pull_request_card_takes_a_note_and_a_drop_and_keeps_accepted_jobs() {
        let mut conn = mem();
        let id = create_item(&mut conn, intake(true)).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, item_id, title, state, depth, ord, updated_at)
             VALUES ('j_done', ?1, 'done work', 'accepted', 1, 1, '2026-12-10T00:00:00Z')",
            params![id],
        )
        .unwrap();
        conn.execute("UPDATE items SET state = 'merged'", []).unwrap();
        // A merged card is finished: no note, no drop.
        assert!(note(&mut conn, &id, "too late").is_err());
        assert_eq!(drop_confirm_word(&conn, &id).unwrap(), None);
        assert!(drop_item(&mut conn, &id, false).is_err());

        conn.execute("UPDATE items SET pr_state = 'closed'", []).unwrap();
        note(&mut conn, &id, "landed through another pull request").unwrap();
        assert_eq!(drop_confirm_word(&conn, &id).unwrap(), Some("drop"));
        drop_item(&mut conn, &id, false).unwrap();
        let (item_state, job_state): (String, String) = conn
            .query_row(
                "SELECT i.state, j.state FROM items i JOIN jobs j ON j.item_id = i.id
                 WHERE i.id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(item_state, "dropped");
        assert_eq!(job_state, "accepted");
    }

    #[test]
    fn an_earlier_merged_pull_request_moves_a_closed_card_to_merged_without_a_draft() {
        let mut conn = mem();
        let mut with_target = intake(true);
        with_target.reply_target = Some(CHAT_TARGET.into());
        let id = create_item(&mut conn, with_target).unwrap();
        let first = "https://github.com/example/repo/pull/7";
        let second = "https://github.com/example/repo/pull/9";
        record_pr_url(&mut conn, "/tmp/repo", "main", first).unwrap();
        record_pr_url(&mut conn, "/tmp/repo", "main", second).unwrap();
        conn.execute("UPDATE items SET state = 'merged'", []).unwrap();
        assert_eq!(earlier_pull_requests(&conn, second).unwrap(), vec![first.to_string()]);
        // Only a closed card is checked again.
        assert!(closed_pull_requests(&conn).unwrap().is_empty());
        record_pr_remote(&mut conn, second, &PrRemote::Closed).unwrap();
        assert_eq!(
            closed_pull_requests(&conn).unwrap(),
            vec![(second.to_string(), "/tmp/repo".to_string())]
        );
        let drafts = message_rows(&conn, &id).len();

        let merged = PrRemote::Merged {
            at: "2026-12-11T06:06:43Z".into(),
            sha: "88659d3".into(),
        };
        assert_eq!(
            record_pr_remote_via(&mut conn, second, first, &merged).unwrap(),
            vec![id.clone()]
        );
        let (pr_state, sha): (String, String) = conn
            .query_row(
                "SELECT pr_state, pr_merge_sha FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pr_state, "merged");
        assert_eq!(sha, "88659d3");
        // A late merge on a card a person already saw closed drafts nothing.
        assert_eq!(message_rows(&conn, &id).len(), drafts);
        let detail: String = conn
            .query_row(
                "SELECT detail FROM events WHERE item_id = ?1 AND kind = 'pr_merged'",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(detail, format!("{first} 88659d3"));
        assert!(closed_pull_requests(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_delivered_manual_message_accepts_the_job_and_a_stuck_chat_blocks() {
        let mut conn = mem();
        let (id, job, claim) = to_implementing(&mut conn);
        conn.execute(
            "UPDATE items SET reply_target = ?1 WHERE id = ?2",
            params![CHAT_TARGET, id],
        )
        .unwrap();
        set_kind(&conn, &job, "manual");
        submit_manual(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":"tell them","messages":[{"text":"landed","why":"they asked"}]}"#,
            unchanged(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "awaiting_accept");
        let message_id: String = conn
            .query_row(
                "SELECT id FROM messages WHERE job_id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        let prepared = prepare_send(&conn, &message_id, None).unwrap();
        commit_send(&mut conn, &message_id, &prepared).unwrap();
        let missing = std::env::temp_dir().join("keel-sweep-missing");
        let _ = std::fs::remove_dir_all(&missing);
        sweep_delivery(&mut conn, &missing, Duration::from_secs(0)).unwrap();
        assert_eq!(message_rows(&conn, &id)[0].0, "queued");

        let dir = std::env::temp_dir().join(format!(
            "keel-sweep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&prepared.file_name), b"{}").unwrap();
        sweep_delivery(&mut conn, &dir, Duration::from_secs(0)).unwrap();
        assert_eq!(message_rows(&conn, &id)[0].0, "stuck");
        assert_eq!(job_state(&mut conn, &job), "awaiting_accept");

        let blocked = create_message(
            &mut conn,
            &id,
            NewMessage {
                text: "again".into(),
                target_json: None,
                mentions: Vec::new(),
            },
        )
        .unwrap();
        match prepare_send(&conn, &blocked, None) {
            Err(err) => assert!(is_stuck_block(&err), "{err}"),
            Ok(_) => panic!("stuck chat should block"),
        }

        std::fs::remove_file(dir.join(&prepared.file_name)).unwrap();
        sweep_delivery(&mut conn, &dir, Duration::from_secs(0)).unwrap();
        let delivered = message_rows(&conn, &id)
            .into_iter()
            .find(|row| row.0 == "delivered")
            .expect("delivered");
        assert_eq!(delivered.1, "🤖 landed");
        assert_eq!(job_state(&mut conn, &job), "accepted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn note_and_waive_last_point_returns_without_a_revise() {
        let mut conn = mem();
        let id = to_plan_review(&mut conn);
        let first = note(&mut conn, &id, "Say what happens at 400 files").unwrap();
        assert_eq!(item_state(&mut conn, &id), "revision_requested");
        let second = note(&mut conn, &id, "Name the walk order").unwrap();
        assert_eq!(item_state(&mut conn, &id), "revision_requested");

        waive(&mut conn, &id, &first).unwrap();
        assert_eq!(point_status(&mut conn, &first), "waived");
        assert_eq!(item_state(&mut conn, &id), "revision_requested");

        waive(&mut conn, &id, &second).unwrap();
        assert_eq!(point_status(&mut conn, &second), "waived");
        assert_eq!(item_state(&mut conn, &id), "awaiting_plan_review");
        let (state, _) = conflict_of(
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).map(|_| ()),
        );
        assert_eq!(state, "awaiting_plan_review");
    }

    #[test]
    fn waive_while_revising_does_not_change_item_state() {
        let mut conn = mem();
        let id = to_plan_review(&mut conn);
        let point = note(&mut conn, &id, "one point").unwrap();
        let claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        assert_eq!(item_state(&mut conn, &id), "revising");
        waive(&mut conn, &id, &point).unwrap();
        assert_eq!(item_state(&mut conn, &id), "revising");
        assert_eq!(point_status(&mut conn, &point), "waived");
        assert!(claim_token_item(&mut conn, &id).is_some());
        let _ = claim;
    }

    #[test]
    fn revise_submit_always_returns_to_plan_review() {
        let mut conn = mem();
        let id = to_plan_review(&mut conn);
        let point = note(&mut conn, &id, "fix the cap").unwrap();
        let claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        let document = format!(
            r#"{{"summary":"revised","jobs":[{{"title":"Pin the walk","acceptance":"ok"}}],"resolved_point_ids":["{point}"]}}"#
        );
        submit_revision(
            &mut conn,
            &id,
            &claim.token,
            &document,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_plan_review");
        assert_eq!(point_status(&mut conn, &point), "resolved");
        assert!(claim_token_item(&mut conn, &id).is_none());
    }

    #[test]
    fn release_and_expiry_while_revising_follow_open_points() {
        let mut conn = mem();
        let id = to_plan_review(&mut conn);
        let point = note(&mut conn, &id, "still open").unwrap();
        let claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        assert!(!claim.token.is_empty());
        release_item(&mut conn, &id, Release::human()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "revision_requested");
        assert_eq!(point_status(&mut conn, &point), "open");
        assert!(claim_token_item(&mut conn, &id).is_none());

        let claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        let (state, _) = conflict_of(release_item(&mut conn, &id, Release::expiry(false)));
        assert_eq!(state, "revising");
        attach_process(&mut conn, &id, &claim.token, 40, 40, "start").unwrap();
        let (state, _) = conflict_of(release_item(&mut conn, &id, Release::expiry(false)));
        assert_eq!(state, "revising");
        release_item(&mut conn, &id, Release::expiry(true)).unwrap();
        assert_eq!(item_state(&mut conn, &id), "revision_requested");

        let claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        waive(&mut conn, &id, &point).unwrap();
        assert_eq!(item_state(&mut conn, &id), "revising");
        release_item(&mut conn, &id, Release::human()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_plan_review");
        let _ = claim;

        let point = note(&mut conn, &id, "again").unwrap();
        let claim =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        waive(&mut conn, &id, &point).unwrap();
        attach_process(&mut conn, &id, &claim.token, 41, 41, "start").unwrap();
        release_item(&mut conn, &id, Release::expiry(true)).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_plan_review");
    }

    #[test]
    fn approve_inserts_a_leaf_and_refuses_skips_open_points_and_depth_three() {
        let mut conn = mem();
        let bare = create_item(&mut conn, intake(false)).unwrap();
        let (state, _) = conflict_of(approve(&mut conn, &bare, "abc").map(|_| ()));
        assert_eq!(state, "inbox");

        let id = to_plan_review(&mut conn);
        conn.execute(
            "INSERT INTO open_points (id, item_id, text, status, created_at)
             VALUES ('p_manual', ?1, 'hidden', 'open', '2026-11-25T00:00:00Z')",
            params![id],
        )
        .unwrap();
        let (state, message) = conflict_of(approve(&mut conn, &id, "abc").map(|_| ()));
        assert_eq!(state, "awaiting_plan_review");
        assert!(message.contains("open"), "{message}");
        conn.execute(
            "UPDATE open_points SET status = 'waived' WHERE id = 'p_manual'",
            [],
        )
        .unwrap();

        let no_repo = create_item(&mut conn, intake(false)).unwrap();
        let claim = claim_item(
            &mut conn,
            &no_repo,
            ClaimSpec::daemon("grok:plan", Role::Plan),
        )
        .unwrap();
        submit_plan(
            &mut conn,
            &no_repo,
            &claim.token,
            PLAN,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let (state, message) = conflict_of(approve(&mut conn, &no_repo, "abc").map(|_| ()));
        assert_eq!(state, "awaiting_plan_review");
        assert!(message.contains("repo"), "{message}");

        conn.execute(
            "UPDATE items SET plan_json = ?1 WHERE id = ?2",
            params![
                r#"{"jobs":[{"title":"t","subjobs":[{"title":"nested","subjobs":[{"title":"no"}]}]}]}"#,
                id
            ],
        )
        .unwrap();
        let err = approve(&mut conn, &id, "abc").unwrap_err();
        match err {
            Error::Conflict { message, .. } => assert!(message.contains("depth 3"), "{message}"),
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(item_state(&mut conn, &id), "awaiting_plan_review");

        conn.execute(
            "UPDATE items SET plan_json = ?1 WHERE id = ?2",
            params![PLAN, id],
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "base-sha").unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(item_state(&mut conn, &id), "awaiting_implementation");
        assert_eq!(job_state(&mut conn, &jobs[0]), "queued");
        let (ord, base, depth, title): (i64, String, i64, String) = conn
            .query_row(
                "SELECT ord, base_sha, depth, title FROM jobs WHERE id = ?1",
                params![jobs[0]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(ord, 0);
        assert_eq!(base, "base-sha");
        assert_eq!(depth, 1);
        assert_eq!(title, "Pin the walk");
        let item_base: String = conn
            .query_row(
                "SELECT base_sha FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(item_base, "base-sha");
    }

    #[test]
    fn empty_plan_jobs_become_one_leaf_titled_with_the_item() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            r#"{"summary":"no jobs","jobs":[]}"#,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "base").unwrap();
        let title: String = conn
            .query_row(
                "SELECT title FROM jobs WHERE id = ?1",
                params![jobs[0]],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title, "Pin the walk");
    }

    #[test]
    fn two_leaves_claim_and_accept_move_the_item_once_each() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            r#"{"summary":"two","jobs":[{"title":"a","acceptance":""},{"title":"b","acceptance":"yes"}]}"#,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "base").unwrap();
        assert_eq!(jobs.len(), 2);
        let first = claim_job(
            &mut conn,
            &jobs[0],
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "implementing");
        assert_eq!(job_state(&mut conn, &jobs[0]), "implementing");
        let second = claim_job(
            &mut conn,
            &jobs[1],
            ClaimSpec::daemon("grok:impl2", Role::Implement),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "implementing");
        submit_implement(
            &mut conn,
            &jobs[0],
            &first.token,
            "sha-a",
            ImplementWorktree::ready(),
        )
        .unwrap();
        submit_implement(
            &mut conn,
            &jobs[1],
            &second.token,
            "sha-b",
            ImplementWorktree::ready(),
        )
        .unwrap();
        let review_a = claim_job(
            &mut conn,
            &jobs[0],
            ClaimSpec::daemon("claude:r1", Role::Review),
        )
        .unwrap();
        let review_b = claim_job(
            &mut conn,
            &jobs[1],
            ClaimSpec::daemon("claude:r2", Role::Review),
        )
        .unwrap();
        submit_review(
            &mut conn,
            &jobs[0],
            &review_a.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        submit_review(
            &mut conn,
            &jobs[1],
            &review_b.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        accept_job(&mut conn, &jobs[0]).unwrap();
        assert_eq!(item_state(&mut conn, &id), "implementing");
        accept_job(&mut conn, &jobs[1]).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");
        assert_eq!(job_state(&mut conn, &jobs[0]), "accepted");
        assert_eq!(job_state(&mut conn, &jobs[1]), "accepted");
    }

    #[test]
    fn depth_two_approve_claims_only_leaves_and_merge_skips_the_container() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        let document = r#"{"summary":"nested","jobs":[
            {"title":"first","acceptance":"a"},
            {"title":"box","acceptance":"hold","subjobs":[
                {"title":"left","acceptance":"L"},
                {"title":"right","acceptance":"R"}
            ]},
            {"title":"last","acceptance":"z"}
        ]}"#;
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            document,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "base-sha").unwrap();
        assert_eq!(jobs.len(), 5);
        let rows: Vec<(String, Option<String>, i64, i64, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, parent_job_id, depth, ord, title FROM jobs
                     WHERE item_id = ?1 ORDER BY ord",
                )
                .unwrap();
            let mapped = stmt
                .query_map(params![id], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .unwrap();
            mapped.map(|row| row.unwrap()).collect()
        };
        assert_eq!(
            rows.iter()
                .map(|row| (row.4.as_str(), row.2, row.3))
                .collect::<Vec<_>>(),
            vec![
                ("first", 1, 0),
                ("box", 1, 1),
                ("left", 2, 2),
                ("right", 2, 3),
                ("last", 1, 4),
            ]
        );
        let box_id = rows[1].0.clone();
        assert!(rows[2].1.as_deref() == Some(box_id.as_str()));
        assert!(rows[3].1.as_deref() == Some(box_id.as_str()));
        assert!(rows[0].1.is_none());
        let (state, message) = conflict_of(
            claim_job(
                &mut conn,
                &box_id,
                ClaimSpec::daemon("grok:impl", Role::Implement),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "queued");
        assert!(message.contains("container"), "{message}");

        let leaves = [
            rows[0].0.clone(),
            rows[2].0.clone(),
            rows[3].0.clone(),
            rows[4].0.clone(),
        ];
        for (index, leaf) in leaves.iter().enumerate() {
            let claim = claim_job(
                &mut conn,
                leaf,
                ClaimSpec::daemon(&format!("grok:impl{index}"), Role::Implement),
            )
            .unwrap();
            submit_implement(
                &mut conn,
                leaf,
                &claim.token,
                &format!("sha-{index}"),
                ImplementWorktree::ready(),
            )
            .unwrap();
            let review = claim_job(
                &mut conn,
                leaf,
                ClaimSpec::daemon(&format!("claude:r{index}"), Role::Review),
            )
            .unwrap();
            submit_review(
                &mut conn,
                leaf,
                &review.token,
                REVIEW,
                DetachedWorktree::unchanged(),
            )
            .unwrap();
        }
        accept_job(&mut conn, &leaves[1]).unwrap();
        assert_eq!(job_state(&mut conn, &box_id), "queued");
        assert_eq!(item_state(&mut conn, &id), "implementing");
        accept_job(&mut conn, &leaves[2]).unwrap();
        assert_eq!(job_state(&mut conn, &box_id), "accepted");
        assert_eq!(item_state(&mut conn, &id), "implementing");
        accept_job(&mut conn, &leaves[0]).unwrap();
        assert_eq!(item_state(&mut conn, &id), "implementing");
        accept_job(&mut conn, &leaves[3]).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");

        let (_facts, merged) = merge_facts(&mut conn, &id).unwrap();
        let ords: Vec<(String, i64)> = merged
            .iter()
            .map(|leaf| (leaf.id.clone(), leaf.ord))
            .collect();
        assert_eq!(
            ords,
            vec![
                (leaves[0].clone(), 0),
                (leaves[1].clone(), 2),
                (leaves[2].clone(), 3),
                (leaves[3].clone(), 4),
            ]
        );
    }

    #[test]
    fn implement_submit_release_expiry_and_clean_failure_return_to_queued() {
        let mut conn = mem();
        let (id, job, claim) = to_implementing(&mut conn);
        assert_eq!(item_state(&mut conn, &id), "implementing");
        let dirty = ImplementWorktree {
            clean: false,
            on_branch: true,
            head_is_base: false,
        };
        let (state, _) = conflict_of(submit_implement(
            &mut conn,
            &job,
            &claim.token,
            "sha",
            dirty,
        ));
        assert_eq!(state, "implementing");
        assert_eq!(job_state(&mut conn, &job), "implementing");
        let off_branch = ImplementWorktree {
            clean: true,
            on_branch: false,
            head_is_base: false,
        };
        assert!(submit_implement(&mut conn, &job, &claim.token, "sha", off_branch).is_err());
        let same_base = ImplementWorktree {
            clean: true,
            on_branch: true,
            head_is_base: true,
        };
        assert!(submit_implement(&mut conn, &job, &claim.token, "sha", same_base).is_err());
        assert_eq!(job_state(&mut conn, &job), "implementing");

        release_job(&mut conn, &job, Release::human()).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        assert!(claim_token_job(&mut conn, &job).is_none());

        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        assert!(release_job(&mut conn, &job, Release::expiry(true)).is_err());
        attach_process(&mut conn, &job, &claim.token, 50, 50, "start").unwrap();
        assert!(release_job(&mut conn, &job, Release::expiry(false)).is_err());
        release_job(&mut conn, &job, Release::expiry(true)).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");

        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        fail_implement(&mut conn, &job, &claim.token, false, None).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        assert!(blocked(&mut conn, &job).is_none());

        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        submit_implement(
            &mut conn,
            &job,
            &claim.token,
            "head-sha",
            ImplementWorktree::ready(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "ready_for_review");
        let diff: String = conn
            .query_row(
                "SELECT diff_ref FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(diff, "head-sha");
        assert!(claim_token_job(&mut conn, &job).is_none());
    }

    fn unchanged() -> ImplementWorktree {
        ImplementWorktree {
            clean: true,
            on_branch: true,
            head_is_base: true,
        }
    }

    fn set_kind(conn: &Connection, job: &str, kind: &str) {
        conn.execute(
            "UPDATE jobs SET kind = ?1 WHERE id = ?2",
            params![kind, job],
        )
        .unwrap();
    }

    #[test]
    fn findings_close_without_a_commit_and_a_code_card_with_none_is_done() {
        let mut conn = mem();
        let (id, job, claim) = to_implementing(&mut conn);
        set_kind(&conn, &job, "findings");
        let err = submit_findings(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":""}"#,
            unchanged(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("summary or skipped"), "{err}");
        assert_eq!(job_state(&mut conn, &job), "implementing");
        submit_findings(
            &mut conn,
            &job,
            &claim.token,
            r#"{"skipped":"case (b), not (c)"}"#,
            unchanged(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "accepted");
        assert_eq!(item_state(&mut conn, &id), "done");
        let stored: String = conn
            .query_row(
                "SELECT result_json FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.contains("case (b)"));
        assert_eq!(
            written_outcome(&stored).as_deref(),
            Some("skipped: case (b), not (c)")
        );
    }

    #[test]
    fn a_findings_job_that_commits_is_not_accepted() {
        let mut conn = mem();
        let (_id, job, claim) = to_implementing(&mut conn);
        set_kind(&conn, &job, "findings");
        let moved = ImplementWorktree {
            clean: true,
            on_branch: true,
            head_is_base: false,
        };
        let (state, message) = conflict_of(submit_findings(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":"wrote it down"}"#,
            moved,
        ));
        assert_eq!(state, "implementing");
        assert!(message.contains("HEAD moved"), "{message}");
        assert_eq!(job_state(&mut conn, &job), "implementing");
    }

    #[test]
    fn manual_waits_for_a_person_and_a_code_sibling_still_merges() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            r#"{"summary":"s","jobs":[{"title":"edit","kind":"code"},{"title":"ship","kind":"manual"},{"title":"look","kind":"findings"}]}"#,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "abc123").unwrap();
        assert_eq!(jobs.len(), 3);
        let code = claim_job(
            &mut conn,
            &jobs[0],
            ClaimSpec::daemon("grok:code", Role::Implement),
        )
        .unwrap();
        submit_implement(
            &mut conn,
            &jobs[0],
            &code.token,
            "head",
            ImplementWorktree::ready(),
        )
        .unwrap();
        let review = claim_job(
            &mut conn,
            &jobs[0],
            ClaimSpec::daemon("claude:rev", Role::Review),
        )
        .unwrap();
        submit_review(
            &mut conn,
            &jobs[0],
            &review.token,
            r#"{"verdict":"approve","summary":"ok","findings":[],"residual_risk":"none"}"#,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let manual = claim_job(
            &mut conn,
            &jobs[1],
            ClaimSpec::daemon("grok:manual", Role::Implement),
        )
        .unwrap();
        submit_manual(
            &mut conn,
            &jobs[1],
            &manual.token,
            r#"{"summary":"ticket 12 is open"}"#,
            unchanged(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &jobs[1]), "awaiting_accept");
        assert_eq!(item_state(&mut conn, &id), "implementing");
        reject_job(&mut conn, &jobs[1], "wrong ticket").unwrap();
        assert_eq!(job_state(&mut conn, &jobs[1]), "queued");
        let manual = claim_job(
            &mut conn,
            &jobs[1],
            ClaimSpec::daemon("grok:manual", Role::Implement),
        )
        .unwrap();
        submit_manual(
            &mut conn,
            &jobs[1],
            &manual.token,
            r#"{"summary":"ticket 12 is open"}"#,
            unchanged(),
        )
        .unwrap();
        accept_job(&mut conn, &jobs[1]).unwrap();
        assert_eq!(job_state(&mut conn, &jobs[1]), "accepted");
        assert_eq!(item_state(&mut conn, &id), "implementing");
        let look = claim_job(
            &mut conn,
            &jobs[2],
            ClaimSpec::daemon("grok:look", Role::Implement),
        )
        .unwrap();
        submit_findings(
            &mut conn,
            &jobs[2],
            &look.token,
            r#"{"summary":"the path is local"}"#,
            unchanged(),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "implementing");
        accept_job(&mut conn, &jobs[0]).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");
        let (_facts, leaves) = merge_facts(&mut conn, &id).unwrap();
        let kinds: Vec<_> = leaves.iter().map(|leaf| leaf.kind.as_str()).collect();
        assert_eq!(kinds, vec!["code", "manual", "findings"]);
    }

    #[test]
    fn a_code_job_cannot_close_as_findings() {
        let mut conn = mem();
        let (_id, job, claim) = to_implementing(&mut conn);
        let (state, message) = conflict_of(submit_findings(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":"no commit"}"#,
            unchanged(),
        ));
        assert_eq!(state, "implementing");
        assert!(message.contains("not findings"), "{message}");
    }

    #[test]
    fn a_code_job_with_no_change_is_accepted_and_not_merged() {
        let mut conn = mem();
        let (id, job, claim) = to_implementing(&mut conn);
        let err = submit_no_change(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":""}"#,
            unchanged(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("summary or skipped"), "{err}");
        assert_eq!(job_state(&mut conn, &job), "implementing");
        let moved = ImplementWorktree {
            clean: true,
            on_branch: true,
            head_is_base: false,
        };
        let (state, message) = conflict_of(submit_no_change(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":"already there"}"#,
            moved,
        ));
        assert_eq!(state, "implementing");
        assert!(message.contains("HEAD moved"), "{message}");
        submit_no_change(
            &mut conn,
            &job,
            &claim.token,
            r#"{"summary":"already there"}"#,
            unchanged(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "accepted");
        assert_eq!(item_state(&mut conn, &id), "done");
        let detail: String = conn
            .query_row(
                "SELECT detail FROM events WHERE job_id = ?1 AND kind = 'submit_no_change'",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(detail, "no change");
        let stored: String = conn
            .query_row(
                "SELECT result_json FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(written_outcome(&stored).as_deref(), Some("already there"));

        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        submit_plan(
            &mut conn,
            &id,
            &claim.token,
            r#"{"summary":"s","jobs":[{"title":"edit","kind":"code"},{"title":"look","kind":"code"}]}"#,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        let jobs = approve(&mut conn, &id, "abc123").unwrap();
        let edit = claim_job(
            &mut conn,
            &jobs[0],
            ClaimSpec::daemon("grok:edit", Role::Implement),
        )
        .unwrap();
        submit_implement(
            &mut conn,
            &jobs[0],
            &edit.token,
            "head",
            ImplementWorktree::ready(),
        )
        .unwrap();
        let review = claim_job(
            &mut conn,
            &jobs[0],
            ClaimSpec::daemon("claude:rev", Role::Review),
        )
        .unwrap();
        submit_review(
            &mut conn,
            &jobs[0],
            &review.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        accept_job(&mut conn, &jobs[0]).unwrap();
        assert_eq!(item_state(&mut conn, &id), "implementing");
        let look = claim_job(
            &mut conn,
            &jobs[1],
            ClaimSpec::daemon("grok:look", Role::Implement),
        )
        .unwrap();
        submit_no_change(
            &mut conn,
            &jobs[1],
            &look.token,
            r#"{"skipped":"case (b), not (c)"}"#,
            unchanged(),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");
        let (_facts, leaves) = merge_facts(&mut conn, &id).unwrap();
        assert!(leaves[0].has_commit());
        assert!(!leaves[1].has_commit());
        assert_eq!(leaves[1].kind, "code");
    }

    #[test]
    fn dirty_failure_blocks_claim_until_retry() {
        let mut conn = mem();
        let (_id, job, claim) = to_implementing(&mut conn);
        fail_implement(&mut conn, &job, &claim.token, true, None).unwrap();
        assert_eq!(job_state(&mut conn, &job), "implementing");
        assert!(claim_token_job(&mut conn, &job).is_none());
        assert_eq!(blocked(&mut conn, &job).as_deref(), Some("dirty"));
        let (state, message) = conflict_of(
            claim_job(
                &mut conn,
                &job,
                ClaimSpec::daemon("grok:impl", Role::Implement),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "implementing");
        assert!(message.contains("dirty"), "{message}");
        let retried = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = 'retry'",
                params![job],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        queue_local_noise(&mut conn, &job).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        assert!(blocked(&mut conn, &job).is_none());
        let retries = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = 'retry'",
                params![job],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(retries, retried);
        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        fail_implement(&mut conn, &job, &claim.token, true, None).unwrap();
        retry_job(&mut conn, &job).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        assert!(blocked(&mut conn, &job).is_none());
        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "implementing");
        assert!(!claim.token.is_empty());
    }

    #[test]
    fn retry_refuses_the_wrong_shape() {
        let mut conn = mem();
        let (_id, job, claim) = to_implementing(&mut conn);
        let (state, _) = conflict_of(retry_job(&mut conn, &job));
        assert_eq!(state, "implementing");
        fail_implement(
            &mut conn,
            &job,
            &claim.token,
            false,
            Some("herdr agent start failed"),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        let detail: String = conn
            .query_row(
                "SELECT detail FROM events WHERE job_id = ?1 AND kind = 'fail_clean'",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(detail, "herdr agent start failed");
        retry_job(&mut conn, &job).unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        let retries: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = 'retry'",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retries, 1);
        let (_id, fresh) = to_approved(&mut conn);
        let (state, message) = conflict_of(retry_job(&mut conn, &fresh));
        assert_eq!(state, "queued");
        assert!(message.contains("clean failure"), "{message}");
    }

    #[test]
    fn review_claim_requires_a_different_worker_and_submit_checks_the_tree() {
        let mut conn = mem();
        let (_id, job) = to_ready(&mut conn);
        let (state, message) = conflict_of(
            claim_job(
                &mut conn,
                &job,
                ClaimSpec::daemon("grok:impl", Role::Review),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "ready_for_review");
        assert!(message.contains("implementer"), "{message}");

        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:other", Role::Review),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "in_review");
        let dirty = DetachedWorktree {
            clean: false,
            head_unchanged: true,
        };
        let (state, _) = conflict_of(submit_review(&mut conn, &job, &claim.token, REVIEW, dirty));
        assert_eq!(state, "in_review");
        assert_eq!(job_state(&mut conn, &job), "in_review");
        let moved = DetachedWorktree {
            clean: true,
            head_unchanged: false,
        };
        assert!(submit_review(&mut conn, &job, &claim.token, REVIEW, moved).is_err());
        submit_review(
            &mut conn,
            &job,
            &claim.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "feedback_pending");
        assert!(claim_token_job(&mut conn, &job).is_none());
        let reviewer: String = conn
            .query_row(
                "SELECT reviewer_worker FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reviewer, "grok:other");
    }

    #[test]
    fn submit_review_rejects_a_document_with_no_verdict() {
        let mut conn = mem();
        let (_id, job) = to_ready(&mut conn);
        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:other", Role::Review),
        )
        .unwrap();
        for document in [
            r#"{"role":"implement","summary":"done"}"#,
            r#"{}"#,
            r#"{"verdict":""}"#,
            r#"{"verdict":"   "}"#,
            r#"{"verdict":null}"#,
        ] {
            let err = submit_review(
                &mut conn,
                &job,
                &claim.token,
                document,
                DetachedWorktree::unchanged(),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("review has no verdict"),
                "{document}: {err}"
            );
            assert_eq!(job_state(&mut conn, &job), "in_review");
        }
        submit_review(
            &mut conn,
            &job,
            &claim.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "feedback_pending");
    }

    #[test]
    fn release_and_expiry_during_review_return_to_ready() {
        let mut conn = mem();
        let (_id, job) = to_ready(&mut conn);
        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("claude:rev", Role::Review),
        )
        .unwrap();
        assert!(!claim.token.is_empty());
        release_job(&mut conn, &job, Release::human()).unwrap();
        assert_eq!(job_state(&mut conn, &job), "ready_for_review");
        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("claude:rev", Role::Review),
        )
        .unwrap();
        assert!(!claim.token.is_empty());
        assert!(release_job(&mut conn, &job, Release::expiry(false)).is_err());
        attach_process(&mut conn, &job, &claim.token, 60, 60, "start").unwrap();
        release_job(&mut conn, &job, Release::expiry(true)).unwrap();
        assert_eq!(job_state(&mut conn, &job), "ready_for_review");
        assert!(claim_token_job(&mut conn, &job).is_none());
    }

    #[test]
    fn accept_and_reject_only_from_feedback_pending() {
        let mut conn = mem();
        let (id, job) = to_feedback(&mut conn);
        reject_job(&mut conn, &job, "needs a test").unwrap();
        assert_eq!(job_state(&mut conn, &job), "queued");
        assert_eq!(item_state(&mut conn, &id), "implementing");
        let note: String = conn
            .query_row(
                "SELECT text FROM job_notes WHERE job_id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(note, "needs a test");
        let branch: Option<String> = conn
            .query_row(
                "SELECT branch FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(branch.is_none());
        let (state, _) = conflict_of(accept_job(&mut conn, &job));
        assert_eq!(state, "queued");

        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        submit_implement(
            &mut conn,
            &job,
            &claim.token,
            "sha2",
            ImplementWorktree::ready(),
        )
        .unwrap();
        let claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("claude:rev", Role::Review),
        )
        .unwrap();
        submit_review(
            &mut conn,
            &job,
            &claim.token,
            REVIEW,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        accept_job(&mut conn, &job).unwrap();
        assert_eq!(job_state(&mut conn, &job), "accepted");
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");
        let (state, _) = conflict_of(reject_job(&mut conn, &job, "too late"));
        assert_eq!(state, "accepted");
    }

    #[test]
    fn container_propagates_when_the_last_child_is_accepted() {
        let mut conn = mem();
        let id = item(&mut conn);
        conn.execute(
            "UPDATE items SET state = 'implementing', base_sha = 'base' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, parent_job_id, title, acceptance, state, depth, ord, updated_at
             ) VALUES
             ('j_container', ?1, NULL, 'container', '', 'queued', 1, 0, '2026-11-25T00:00:00Z'),
             ('j_child_a', ?1, 'j_container', 'a', '', 'accepted', 2, 0, '2026-11-25T00:00:00Z'),
             ('j_child_b', ?1, 'j_container', 'b', '', 'feedback_pending', 2, 1, '2026-11-25T00:00:00Z'),
             ('j_leaf', ?1, NULL, 'leaf', '', 'queued', 1, 1, '2026-11-25T00:00:00Z')",
            params![id],
        )
        .unwrap();
        let (state, message) = conflict_of(
            claim_job(
                &mut conn,
                "j_container",
                ClaimSpec::daemon("grok:impl", Role::Implement),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "queued");
        assert!(message.contains("container"), "{message}");
        accept_job(&mut conn, "j_child_b").unwrap();
        assert_eq!(job_state(&mut conn, "j_child_b"), "accepted");
        assert_eq!(job_state(&mut conn, "j_container"), "accepted");
        assert_eq!(job_state(&mut conn, "j_leaf"), "queued");
        assert_eq!(item_state(&mut conn, &id), "implementing");

        conn.execute(
            "UPDATE jobs SET state = 'feedback_pending' WHERE id = 'j_leaf'",
            [],
        )
        .unwrap();
        accept_job(&mut conn, "j_leaf").unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");
    }

    #[test]
    fn fifth_live_lease_is_refused_until_one_is_released() {
        let mut conn = mem();
        let mut ids = Vec::new();
        for _ in 0..4 {
            let id = item(&mut conn);
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
            ids.push(id);
        }
        let extra = item(&mut conn);
        let (state, message) = conflict_of(
            claim_item(
                &mut conn,
                &extra,
                ClaimSpec::daemon("grok:plan", Role::Plan),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "inbox");
        assert!(message.contains("cap"), "{message}");
        release_item(&mut conn, &ids[0], Release::human()).unwrap();
        claim_item(
            &mut conn,
            &extra,
            ClaimSpec::daemon("grok:plan", Role::Plan),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &extra), "planning");
    }

    #[test]
    fn external_claim_without_a_pid_is_rejected() {
        let mut conn = mem();
        let id = item(&mut conn);
        let mut spec = ClaimSpec::daemon("mcp:1", Role::Plan);
        spec.external = true;
        spec.pid = None;
        assert!(matches!(
            claim_item(&mut conn, &id, spec),
            Err(Error::Invalid(_))
        ));
        let mut spec = ClaimSpec::daemon("mcp:1", Role::Plan);
        spec.external = true;
        spec.pid = Some(42);
        spec.pgid = Some(99);
        assert!(matches!(
            claim_item(&mut conn, &id, spec),
            Err(Error::Invalid(_))
        ));
        let mut spec = ClaimSpec::daemon("mcp:1", Role::Plan);
        spec.external = true;
        spec.pid = Some(42);
        spec.starttime = Some("22".into());
        let claim = claim_item(&mut conn, &id, spec).unwrap();
        assert!(!claim.token.is_empty());
        let pgid: Option<i64> = conn
            .query_row(
                "SELECT claim_pgid FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pgid.is_none());
        let external: i64 = conn
            .query_row(
                "SELECT claim_external FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(external, 1);
        let (state, message) = conflict_of(release_item(&mut conn, &id, Release::human()));
        assert_eq!(state, "planning");
        assert!(message.contains("force"), "{message}");
        let (state, _) = conflict_of(release_item(&mut conn, &id, Release::expiry(false)));
        assert_eq!(state, "planning");
        let mut mcp = Release::human();
        mcp.claim_token = Some(claim.token.clone());
        let (state, _) = conflict_of(release_item(&mut conn, &id, mcp));
        assert_eq!(state, "planning");
        let mut mcp_gone = Release::human();
        mcp_gone.claim_token = Some("nope".into());
        mcp_gone.pid_gone = true;
        let (state, message) = conflict_of(release_item(&mut conn, &id, mcp_gone));
        assert_eq!(state, "planning");
        assert!(message.contains("token"), "{message}");
        let mut mcp_ok = Release::human();
        mcp_ok.claim_token = Some(claim.token.clone());
        mcp_ok.pid_gone = true;
        release_item(&mut conn, &id, mcp_ok).unwrap();
        assert_eq!(item_state(&mut conn, &id), "inbox");

        let id = item(&mut conn);
        let mut spec = ClaimSpec::daemon("mcp:2", Role::Plan);
        spec.external = true;
        spec.pid = Some(7);
        spec.starttime = Some("22".into());
        claim_item(&mut conn, &id, spec).unwrap();
        let mut forced = Release::human();
        forced.force = true;
        release_item(&mut conn, &id, forced).unwrap();
        assert_eq!(item_state(&mut conn, &id), "inbox");
    }

    #[test]
    fn attach_process_fills_the_unsupervised_window_and_heartbeat_is_per_row() {
        let mut conn = mem();
        let id = item(&mut conn);
        let claim = claim_item(&mut conn, &id, ClaimSpec::daemon("grok:plan", Role::Plan)).unwrap();
        let other = item(&mut conn);
        assert!(matches!(
            claim_item(
                &mut conn,
                &other,
                ClaimSpec {
                    worker_id: "grok:bad".into(),
                    role: Role::Plan,
                    external: false,
                    pid: Some(3),
                    pgid: None,
                    starttime: None,
                },
            ),
            Err(Error::Invalid(_))
        ));
        assert!(attach_process(&mut conn, &id, "stale", 8, 8, "t").is_err());
        attach_process(&mut conn, &id, &claim.token, 8, 8, "t").unwrap();
        assert!(attach_process(&mut conn, &id, &claim.token, 8, 8, "t").is_err());
        assert!(replace_attached_process(&mut conn, &id, &claim.token, 7, 9, 9, "u").is_err());
        replace_attached_process(&mut conn, &id, &claim.token, 8, 9, 9, "u").unwrap();
        let (pid, pgid, start): (i64, i64, String) = conn
            .query_row(
                "SELECT claim_pid, claim_pgid, claim_starttime FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((pid, pgid, start), (9, 9, "u".into()));
        conn.execute(
            "UPDATE items SET lease_until = '2000-01-01T00:00:00Z' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        assert!(heartbeat_item(&mut conn, &id, "nope").is_err());
        heartbeat_item(&mut conn, &id, &claim.token).unwrap();
        let after: String = conn
            .query_row(
                "SELECT lease_until FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(after, "2000-01-01T00:00:00Z");

        release_item(&mut conn, &id, Release::expiry(true)).unwrap();
        let (item_id, job) = to_approved(&mut conn);
        conn.execute(
            "UPDATE jobs SET pending_permit = '{\"id\":1}' WHERE id = ?1",
            params![job],
        )
        .unwrap();
        let job_claim = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("grok:impl", Role::Implement),
        )
        .unwrap();
        let permit: Option<String> = conn
            .query_row(
                "SELECT pending_permit FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(permit.is_none());
        conn.execute(
            "UPDATE jobs SET pending_permit = '{\"id\":1}', lease_until = '2000-01-01T00:00:00Z' WHERE id = ?1",
            params![job],
        )
        .unwrap();
        let item_lease: Option<String> = conn
            .query_row(
                "SELECT lease_until FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .unwrap();
        heartbeat_job(&mut conn, &job, &job_claim.token).unwrap();
        let job_lease: String = conn
            .query_row(
                "SELECT lease_until FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(job_lease, "2000-01-01T00:00:00Z");
        let item_lease_after: Option<String> = conn
            .query_row(
                "SELECT lease_until FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(item_lease, item_lease_after);
        fail_implement(&mut conn, &job, &job_claim.token, true, None).unwrap();
        let permit: Option<String> = conn
            .query_row(
                "SELECT pending_permit FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(permit.is_none());
    }

    #[test]
    fn permit_blob_is_armed_answered_and_cleared_without_a_secret_column() {
        let mut conn = mem();
        let (_id, job, claim) = to_implementing(&mut conn);
        let pending = r#"{"phase":"waiting","kind":"permission","tool":"bash"}"#;
        arm_job_permit(&mut conn, &job, &claim.token, pending).unwrap();
        let (reason, blob): (String, String) = conn
            .query_row(
                "SELECT blocked_reason, pending_permit FROM jobs WHERE id = ?1",
                params![job],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(reason, "permission");
        assert_eq!(blob, pending);
        let answer = r#"{"phase":"answered","result":{"outcome":{"outcome":"cancelled"}}}"#;
        write_permit_answer(&mut conn, &job, answer).unwrap();
        assert_eq!(
            read_permit_blob(&conn, &job).unwrap().as_deref(),
            Some(answer)
        );
        clear_job_permit(&mut conn, &job, &claim.token).unwrap();
        let (reason, blob): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT blocked_reason, pending_permit FROM jobs WHERE id = ?1",
                params![job],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(reason.is_none());
        assert!(blob.is_none());
        set_job_permission_ask(&mut conn, &job, &claim.token).unwrap();
        let mode: String = conn
            .query_row(
                "SELECT permission_mode FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mode, "ask");
    }

    #[test]
    fn plain_drop_cancels_jobs_and_force_is_required_while_claimed() {
        let mut conn = mem();
        let inbox = item(&mut conn);
        drop_item(&mut conn, &inbox, false).unwrap();
        assert_eq!(item_state(&mut conn, &inbox), "dropped");
        let (state, _) = conflict_of(drop_item(&mut conn, &inbox, true));
        assert_eq!(state, "dropped");

        let planned = item(&mut conn);
        claim_item(
            &mut conn,
            &planned,
            ClaimSpec::daemon("grok:plan", Role::Plan),
        )
        .unwrap();
        let (state, message) = conflict_of(drop_item(&mut conn, &planned, false));
        assert_eq!(state, "planning");
        assert!(message.contains("force"), "{message}");
        drop_item(&mut conn, &planned, true).unwrap();
        assert_eq!(item_state(&mut conn, &planned), "dropped");
        assert!(claim_token_item(&mut conn, &planned).is_none());

        for make in [
            DropAt::PlanReview,
            DropAt::Revision,
            DropAt::Approved,
            DropAt::Merge,
            DropAt::Conflict,
        ] {
            let mut conn = mem();
            let id = make.setup(&mut conn);
            drop_item(&mut conn, &id, false).unwrap();
            assert_eq!(item_state(&mut conn, &id), "dropped", "{make:?}");
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum DropAt {
        PlanReview,
        Revision,
        Approved,
        Merge,
        Conflict,
    }

    impl DropAt {
        fn setup(self, conn: &mut Connection) -> String {
            match self {
                DropAt::PlanReview => to_plan_review(conn),
                DropAt::Revision => {
                    let id = to_plan_review(conn);
                    note(conn, &id, "a point").unwrap();
                    id
                }
                DropAt::Approved => to_approved(conn).0,
                DropAt::Merge => to_awaiting_merge(conn).0,
                DropAt::Conflict => {
                    let (id, _) = to_awaiting_merge(conn);
                    mark_merge_conflict(conn, &id, ConflictKind::Integrate).unwrap();
                    id
                }
            }
        }
    }

    #[test]
    fn force_drop_cancels_implementing_and_in_review_jobs() {
        let mut conn = mem();
        let (id, job, _claim) = to_implementing(&mut conn);
        let (state, _) = conflict_of(drop_item(&mut conn, &id, false));
        assert_eq!(state, "implementing");
        drop_item(&mut conn, &id, true).unwrap();
        assert_eq!(item_state(&mut conn, &id), "dropped");
        assert_eq!(job_state(&mut conn, &job), "cancelled");
        assert!(claim_token_job(&mut conn, &job).is_none());

        let mut conn = mem();
        let id = to_plan_review(&mut conn);
        let point = note(&mut conn, &id, "point").unwrap();
        assert!(!point.is_empty());
        claim_item(&mut conn, &id, ClaimSpec::daemon("grok:rev", Role::Revise)).unwrap();
        assert!(drop_item(&mut conn, &id, false).is_err());
        drop_item(&mut conn, &id, true).unwrap();
        assert_eq!(item_state(&mut conn, &id), "dropped");

        let mut conn = mem();
        let (id, job) = to_ready(&mut conn);
        assert!(drop_item(&mut conn, &id, false).is_err());
        drop_item(&mut conn, &id, true).unwrap();
        assert_eq!(job_state(&mut conn, &job), "cancelled");

        let mut conn = mem();
        let (id, job) = to_ready(&mut conn);
        claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("claude:rev", Role::Review),
        )
        .unwrap();
        assert_eq!(job_state(&mut conn, &job), "in_review");
        let (state, _) = conflict_of(drop_item(&mut conn, &id, false));
        assert_eq!(state, "implementing");
        drop_item(&mut conn, &id, true).unwrap();
        assert_eq!(job_state(&mut conn, &job), "cancelled");
        assert_eq!(item_state(&mut conn, &id), "dropped");

        let mut conn = mem();
        let (id, job) = to_feedback(&mut conn);
        assert!(drop_item(&mut conn, &id, false).is_err());
        drop_item(&mut conn, &id, true).unwrap();
        assert_eq!(job_state(&mut conn, &job), "cancelled");

        let mut conn = mem();
        let (id, job) = to_awaiting_merge(&mut conn);
        drop_item(&mut conn, &id, false).unwrap();
        assert_eq!(job_state(&mut conn, &job), "cancelled");
        assert_eq!(item_state(&mut conn, &id), "dropped");
    }

    #[test]
    fn approved_queued_job_is_cancelled_by_a_plain_drop() {
        let mut conn = mem();
        let (id, job) = to_approved(&mut conn);
        drop_item(&mut conn, &id, false).unwrap();
        assert_eq!(job_state(&mut conn, &job), "cancelled");
        assert_eq!(item_state(&mut conn, &id), "dropped");
    }

    #[test]
    fn merge_conflict_continue_and_abort() {
        let mut conn = mem();
        let (id, _job) = to_awaiting_merge(&mut conn);
        let (state, _) = conflict_of(merge_abort(&mut conn, &id));
        assert_eq!(state, "awaiting_merge");
        let (state, _) = conflict_of(merge_continue(&mut conn, &id, "nope"));
        assert_eq!(state, "awaiting_merge");
        drop(conn);

        let mut conn = mem();
        let (id, job) = to_awaiting_merge(&mut conn);
        merge_item(&mut conn, &id, "merged-sha").unwrap();
        assert_eq!(item_state(&mut conn, &id), "merged");
        let sha: String = conn
            .query_row(
                "SELECT merged_sha FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sha, "merged-sha");
        let (state, _) = conflict_of(drop_item(&mut conn, &id, true));
        assert_eq!(state, "merged");
        let (state, _) = conflict_of(merge_abort(&mut conn, &id));
        assert_eq!(state, "merged");
        assert_eq!(job_state(&mut conn, &job), "accepted");

        let mut conn = mem();
        let (id, job) = to_awaiting_merge(&mut conn);
        conn.execute(
            "UPDATE items SET integrate_sha = 'int-sha', integrate_ord = 0 WHERE id = ?1",
            params![id],
        )
        .unwrap();
        mark_merge_conflict(&mut conn, &id, ConflictKind::Primary).unwrap();
        assert_eq!(item_state(&mut conn, &id), "merge_conflict");
        let (kind, integrate, ord): (String, String, i64) = conn
            .query_row(
                "SELECT conflict_kind, integrate_sha, integrate_ord FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "primary");
        assert_eq!(integrate, "int-sha");
        assert_eq!(ord, 0);
        let (state, _) = conflict_of(merge_item(&mut conn, &id, "no"));
        assert_eq!(state, "merge_conflict");

        merge_abort(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "awaiting_merge");
        let (integrate, ord, kind, merged): (Option<String>, Option<i64>, Option<String>, Option<String>) =
            conn.query_row(
                "SELECT integrate_sha, integrate_ord, conflict_kind, merged_sha FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!(integrate.is_none());
        assert!(ord.is_none());
        assert!(kind.is_none());
        assert!(merged.is_none());
        assert_eq!(job_state(&mut conn, &job), "accepted");
        let branch: Option<String> = conn
            .query_row(
                "SELECT branch FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(branch.is_none());

        let mut conn = mem();
        let (id, _) = to_awaiting_merge(&mut conn);
        mark_merge_conflict(&mut conn, &id, ConflictKind::Integrate).unwrap();
        merge_continue(&mut conn, &id, "continued").unwrap();
        assert_eq!(item_state(&mut conn, &id), "merged");
        let sha: String = conn
            .query_row(
                "SELECT merged_sha FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sha, "continued");
        let kind: Option<String> = conn
            .query_row(
                "SELECT conflict_kind FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(kind.is_none());
    }

    #[test]
    fn pr_conflict_returns_to_merged_and_keeps_the_local_land() {
        let mut conn = mem();
        let (id, _) = to_awaiting_merge(&mut conn);
        let (state, message) = conflict_of(mark_pr_conflict(&mut conn, &id));
        assert_eq!(state, "awaiting_merge", "{message}");
        assert!(message.contains("merged"), "{message}");
        merge_item(&mut conn, &id, "landed").unwrap();
        conn.execute(
            "UPDATE items SET integrate_sha = 'int-sha', integrate_ord = 2, repo = '/tmp/repo', target_branch = 'feat' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        mark_pr_conflict(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "merge_conflict");
        let (kind, integrate, ord, merged): (String, String, i64, String) = conn
            .query_row(
                "SELECT conflict_kind, integrate_sha, integrate_ord, merged_sha FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(kind, "pr");
        assert_eq!(integrate, "int-sha");
        assert_eq!(ord, 2);
        assert_eq!(merged, "landed");
        mark_merge_conflict(&mut conn, &id, ConflictKind::Pr).unwrap();
        let still: String = conn
            .query_row(
                "SELECT integrate_sha FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(still, "int-sha");
        merge_abort(&mut conn, &id).unwrap();
        assert_eq!(item_state(&mut conn, &id), "merged");
        let (integrate, ord, kind, merged): (Option<String>, Option<i64>, Option<String>, String) =
            conn.query_row(
                "SELECT integrate_sha, integrate_ord, conflict_kind, merged_sha FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(integrate.as_deref(), Some("int-sha"));
        assert_eq!(ord, Some(2));
        assert!(kind.is_none());
        assert_eq!(merged, "landed");
        record_feature_tip(&mut conn, &id, "pushed").unwrap();
        let tip: String = conn
            .query_row(
                "SELECT merged_sha FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tip, "pushed");
        assert_eq!(item_state(&mut conn, &id), "merged");
    }

    #[test]
    fn resolve_claim_stays_in_conflict_and_the_reviewer_differs() {
        let mut conn = mem();
        let (id, _) = to_awaiting_merge(&mut conn);
        mark_merge_conflict(&mut conn, &id, ConflictKind::Integrate).unwrap();
        let fixer =
            claim_item(&mut conn, &id, ClaimSpec::daemon("grok:fix", Role::Resolve)).unwrap();
        assert_eq!(item_state(&mut conn, &id), "merge_conflict");
        let worker: String = conn
            .query_row(
                "SELECT merge_worker FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(worker, "grok:fix");
        let (state, message) = conflict_of(
            claim_item(
                &mut conn,
                &id,
                ClaimSpec::daemon("grok:same", Role::ResolveReview),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "merge_conflict");
        assert!(
            message.contains("held") || message.contains("differ"),
            "{message}"
        );
        release_item(&mut conn, &id, Release::human()).unwrap();
        assert_eq!(item_state(&mut conn, &id), "merge_conflict");
        assert!(claim_token_item(&mut conn, &id).is_none());
        let (state, message) = conflict_of(
            claim_item(
                &mut conn,
                &id,
                ClaimSpec::daemon("grok:fix", Role::ResolveReview),
            )
            .map(|_| ()),
        );
        assert_eq!(state, "merge_conflict");
        assert!(message.contains("differ"), "{message}");
        let reviewer = claim_item(
            &mut conn,
            &id,
            ClaimSpec::daemon("grok:other", Role::ResolveReview),
        )
        .unwrap();
        assert_eq!(item_state(&mut conn, &id), "merge_conflict");
        submit_resolve_review(
            &mut conn,
            &id,
            &reviewer.token,
            r#"{"verdict":"approve","summary":"merged cleanly","residual_risk":"none"}"#,
            true,
            DetachedWorktree::unchanged(),
        )
        .unwrap();
        assert!(claim_token_item(&mut conn, &id).is_none());
        assert_eq!(item_state(&mut conn, &id), "merge_conflict");
        let _ = fixer;
    }

    #[test]
    fn happy_path_event_kinds() {
        let mut conn = mem();
        let (id, _) = to_awaiting_merge(&mut conn);
        merge_item(&mut conn, &id, "sha").unwrap();
        let kinds: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT kind FROM events WHERE item_id = ?1 AND job_id IS NULL ORDER BY id",
                )
                .unwrap();
            stmt.query_map(params![id], |row| row.get(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect()
        };
        assert_eq!(
            kinds,
            vec![
                "create",
                "claim",
                "submit_plan",
                "approve",
                "awaiting_merge",
                "merge",
            ]
        );
    }

    #[test]
    fn a_question_stays_on_a_live_claim_and_is_not_a_dirty_retry() {
        let mut conn = mem();
        let id = create_item(&mut conn, intake(false)).unwrap();
        let err = record_question(&mut conn, false, &id, r#"{"questions":[]}"#).unwrap_err();
        assert!(err.to_string().contains("no live claim"), "{err}");
        claim_item(&mut conn, &id, ClaimSpec::daemon("claude:plan", Role::Plan)).unwrap();
        note_pane(&mut conn, &id, Some("session waiting in pane w:p1")).unwrap();
        let item_id = record_question(
            &mut conn,
            false,
            &id,
            r#"{"questions":[{"question":"Which?","header":"Library","multi":false,"options":[]}]}"#,
        )
        .unwrap();
        assert_eq!(item_id, id);
        let (question, pane) = visible_ask(&conn, &id).unwrap();
        assert!(question.unwrap().contains("Library"));
        assert!(pane.is_none());
        release_item(&mut conn, &id, Release::human()).unwrap();
        let (question, _) = visible_ask(&conn, &id).unwrap();
        assert!(question.is_none());

        let (_item, job, claim) = to_implementing(&mut conn);
        record_question(&mut conn, true, &job, r#"{"questions":[{"header":"Go"}]}"#).unwrap();
        let blocked: Option<String> = conn
            .query_row(
                "SELECT blocked_reason FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(blocked.as_deref(), Some("question"));
        let err = retry_job(&mut conn, &job).unwrap_err();
        assert!(err.to_string().contains("dirty"), "{err}");
        assert!(claim_token_job(&mut conn, &job).is_some());
        release_job(&mut conn, &job, Release::human()).unwrap();
        let blocked: Option<String> = conn
            .query_row(
                "SELECT blocked_reason FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(blocked.is_none());
        let stored: Option<String> = conn
            .query_row(
                "SELECT question_json FROM jobs WHERE id = ?1",
                params![job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.is_none());
        conn.execute(
            "UPDATE jobs SET blocked_reason = 'question' WHERE id = ?1",
            params![job],
        )
        .unwrap();
        let err = retry_job(&mut conn, &job).unwrap_err();
        assert!(err.to_string().contains("dirty"), "{err}");
        let again = claim_job(
            &mut conn,
            &job,
            ClaimSpec::daemon("claude:impl", Role::Implement),
        )
        .unwrap();
        assert!(!again.token.is_empty());
        let _ = claim;
    }

    #[test]
    fn a_reused_session_asks_the_only_live_claim() {
        let mut conn = mem();
        let id = item(&mut conn);
        conn.execute(
            "UPDATE items SET state = 'implementing' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, parent_job_id, title, acceptance, state, depth, ord, updated_at
             ) VALUES
             ('j_249f', ?1, NULL, 'first', '', 'accepted', 1, 0, '2026-11-25T00:00:00Z'),
             ('j_cd58', ?1, NULL, 'reply', '', 'implementing', 1, 1, '2026-11-25T00:00:00Z'),
             ('j_other', ?1, NULL, 'other', '', 'queued', 1, 2, '2026-11-25T00:00:00Z')",
            params![id],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET claim_token = 'live' WHERE id = 'j_cd58'",
            [],
        )
        .unwrap();
        let target = hook_ask_target(&conn, "j_249f").unwrap();
        assert!(target.on_job);
        assert_eq!(target.id, "j_cd58");
        let same = hook_ask_target(&conn, "j_cd58").unwrap();
        assert_eq!(same.id, "j_cd58");

        conn.execute(
            "UPDATE items SET claim_token = 'item' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        let named = hook_ask_target(&conn, &id).unwrap();
        assert!(!named.on_job);
        assert_eq!(named.id, id);
        let err = hook_ask_target(&conn, "j_249f").unwrap_err();
        assert!(err.to_string().contains("more than one live claim"), "{err}");

        conn.execute("UPDATE jobs SET claim_token = NULL WHERE id = 'j_cd58'", [])
            .unwrap();
        let item_only = hook_ask_target(&conn, "j_249f").unwrap();
        assert!(!item_only.on_job);
        assert_eq!(item_only.id, id);

        conn.execute("UPDATE items SET claim_token = NULL WHERE id = ?1", params![id])
            .unwrap();
        let err = hook_ask_target(&conn, "j_249f").unwrap_err();
        assert!(err.to_string().contains("no live claim"), "{err}");
        let err = hook_ask_target(&conn, "j_missing").unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }
}

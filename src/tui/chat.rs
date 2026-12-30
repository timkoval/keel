//! Read-only orchestrator chat view.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

mod worker;

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use super::Effect;
use super::Key;
use worker::{ChatCmd, ChatEvent, ChatWorker};

use crate::db::Result;
use crate::md;
use crate::orchestrator_bridge::{BridgeReply, PendingBridge};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChatProposalKind {
    Inbox { text: String },
    Note { id: String, text: String },
    Approve { id: String },
    Apply { id: String },
    Reject { id: String, text: String },
    Accept { item_id: String, job_id: String },
    Fix { item_id: String, job_id: String },
    Return { item_id: String, job_id: String, text: String },
    Drop { id: String, word: String },
    Repo { id: String, repo: String, branch: String },
    ResolvePr { id: String },
    Merge { id: String },
    Send { item_id: String, message_id: String, text: String },
    Discard { item_id: String, message_id: String },
    Compose { id: String, text: String },
    Answer { kind: String, id: String, picks: Vec<Vec<String>>, others: Vec<String>, notes: String },
    Permit { kind: String, id: String, choice: String },
    RetryNeeds { id: String },
    Plan { id: String },
    Waive { id: String, point_id: String },
    Project { id: String, project: String },
    CalendarAdd { draft: keel_wire::CalendarDraft },
    CalendarUpdate { id: String, draft: keel_wire::CalendarDraft },
    CalendarDone { id: String, done: bool },
    CalendarDelete { id: String },
    CalendarLink { entry_id: String, item_id: String },
    CalendarUnlink { entry_id: String, item_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatProposal {
    pub(crate) kind: ChatProposalKind,
    pub(crate) summary: String,
    pub(crate) risk: &'static str,
    pub(crate) preview: Option<String>,
}

impl ChatProposal {
    pub(crate) fn label(&self) -> String {
        self.summary.clone()
    }
}

fn proposal_from_bridge(request: &crate::orchestrator_bridge::BridgeRequest) -> std::result::Result<ChatProposal, String> {
    let args = request.args.as_object();
    let arg = |key: &str| -> std::result::Result<String, String> {
        args.and_then(|map| map.get(key))
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("{} needs {key}", request.tool))
    };
    let kind = match request.tool.as_str() {
        "propose_inbox" => ChatProposalKind::Inbox { text: arg("text")? },
        "propose_note" => ChatProposalKind::Note { id: arg("id")?, text: arg("text")? },
        "propose_approve" => ChatProposalKind::Approve { id: arg("id")? },
        "propose_apply" => ChatProposalKind::Apply { id: arg("id")? },
        "propose_reject" => ChatProposalKind::Reject { id: arg("id")?, text: arg("text")? },
        "propose_accept" => ChatProposalKind::Accept { item_id: arg("item_id")?, job_id: arg("job_id")? },
        "propose_fix" => ChatProposalKind::Fix { item_id: arg("item_id")?, job_id: arg("job_id")? },
        "propose_return" => ChatProposalKind::Return { item_id: arg("item_id")?, job_id: arg("job_id")?, text: arg("text")? },
        "propose_drop" => ChatProposalKind::Drop { id: arg("id")?, word: arg("word")? },
        "propose_repo" => ChatProposalKind::Repo { id: arg("id")?, repo: arg("repo")?, branch: arg("branch")? },
        "propose_resolve_pr" => ChatProposalKind::ResolvePr { id: arg("id")? },
        "propose_merge" => ChatProposalKind::Merge { id: arg("id")? },
        "propose_send" => ChatProposalKind::Send { item_id: arg("item_id")?, message_id: arg("message_id")?, text: arg("text")? },
        "propose_discard" => ChatProposalKind::Discard { item_id: arg("item_id")?, message_id: arg("message_id")? },
        "propose_compose" => ChatProposalKind::Compose { id: arg("id")?, text: arg("text")? },
        "propose_answer" => ChatProposalKind::Answer {
            kind: arg("kind")?,
            id: arg("id")?,
            picks: string_lists(args.and_then(|map| map.get("picks"))),
            others: string_list(args.and_then(|map| map.get("others"))),
            notes: args
                .and_then(|map| map.get("notes"))
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        },
        "propose_permit" => ChatProposalKind::Permit { kind: arg("kind")?, id: arg("id")?, choice: arg("choice")? },
        "propose_retry_needs" => ChatProposalKind::RetryNeeds { id: arg("id")? },
        "propose_plan" => ChatProposalKind::Plan { id: arg("id")? },
        "propose_waive" => ChatProposalKind::Waive { id: arg("id")?, point_id: arg("point_id")? },
        "propose_project" => ChatProposalKind::Project { id: arg("id")?, project: arg("project")? },
        "propose_calendar_add" => {
            let draft: keel_wire::CalendarDraft = args
                .and_then(|map| map.get("draft"))
                .cloned()
                .ok_or_else(|| "propose_calendar_add needs draft".to_string())
                .and_then(|value| serde_json::from_value(value).map_err(|err| err.to_string()))?;
            ChatProposalKind::CalendarAdd { draft }
        }
        "propose_calendar_update" => {
            let draft: keel_wire::CalendarDraft = args
                .and_then(|map| map.get("draft"))
                .cloned()
                .ok_or_else(|| "propose_calendar_update needs draft".to_string())
                .and_then(|value| serde_json::from_value(value).map_err(|err| err.to_string()))?;
            ChatProposalKind::CalendarUpdate { id: arg("id")?, draft }
        }
        "propose_calendar_done" => ChatProposalKind::CalendarDone {
            id: arg("id")?,
            done: args
                .and_then(|map| map.get("done"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        },
        "propose_calendar_delete" => ChatProposalKind::CalendarDelete { id: arg("id")? },
        "propose_calendar_link" => ChatProposalKind::CalendarLink { entry_id: arg("entry_id")?, item_id: arg("item_id")? },
        "propose_calendar_unlink" => ChatProposalKind::CalendarUnlink { entry_id: arg("entry_id")?, item_id: arg("item_id")? },
        other => return Err(format!("unknown proposal tool {other}")),
    };
    if let Some(id) = proposal_id(&kind) {
        if !crate::render::safe_id(&id) {
            return Err(format!("{id} is not a usable id"));
        }
    }
    let (summary, risk) = proposal_summary(&kind);
    let preview = request.args.get("card").and_then(|card| {
        let title = card.get("title").and_then(|value| value.as_str())?;
        let state = card.get("state").and_then(|value| value.as_str()).unwrap_or("");
        Some(format!("{state} · {title}"))
    });
    Ok(ChatProposal { kind, summary, risk, preview })
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect()
}

fn string_lists(value: Option<&serde_json::Value>) -> Vec<Vec<String>> {
    value
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .map(|item| {
            item.as_array()
                .into_iter()
                .flatten()
                .filter_map(|inner| inner.as_str().map(str::to_string))
                .collect()
        })
        .collect()
}

fn proposal_id(kind: &ChatProposalKind) -> Option<String> {
    match kind {
        ChatProposalKind::Note { id, .. }
        | ChatProposalKind::Approve { id }
        | ChatProposalKind::Apply { id }
        | ChatProposalKind::Reject { id, .. }
        | ChatProposalKind::Drop { id, .. }
        | ChatProposalKind::Repo { id, .. }
        | ChatProposalKind::ResolvePr { id }
        | ChatProposalKind::Merge { id }
        | ChatProposalKind::Compose { id, .. }
        | ChatProposalKind::Answer { id, .. }
        | ChatProposalKind::Permit { id, .. }
        | ChatProposalKind::CalendarDone { id, .. }
        | ChatProposalKind::CalendarDelete { id }
        | ChatProposalKind::RetryNeeds { id }
        | ChatProposalKind::Plan { id }
        | ChatProposalKind::Waive { id, .. }
        | ChatProposalKind::Project { id, .. } => Some(id.clone()),
        ChatProposalKind::CalendarUpdate { id, .. } => Some(id.clone()),
        ChatProposalKind::CalendarAdd { .. } => None,
        ChatProposalKind::Accept { item_id, .. }
        | ChatProposalKind::Fix { item_id, .. }
        | ChatProposalKind::Return { item_id, .. } => Some(item_id.clone()),
        ChatProposalKind::Send { item_id, .. } | ChatProposalKind::Discard { item_id, .. } => {
            Some(item_id.clone())
        }
        _ => None,
    }
}

fn proposal_summary(kind: &ChatProposalKind) -> (String, &'static str) {
    match kind {
        ChatProposalKind::Inbox { text } => (format!("file inbox card: {}", clip(text, 80)), "confirm"),
        ChatProposalKind::Note { id, text } => (format!("note {id}: {}", clip(text, 80)), "confirm"),
        ChatProposalKind::Approve { id } => (format!("approve {id}"), "confirm"),
        ChatProposalKind::Apply { id } => (format!("apply {id}"), "strong"),
        ChatProposalKind::Reject { id, text } => (format!("reject {id}: {}", clip(text, 80)), "confirm"),
        ChatProposalKind::Accept { item_id, job_id } => (format!("accept {item_id}/{job_id}"), "confirm"),
        ChatProposalKind::Fix { item_id, job_id } => (format!("fix {item_id}/{job_id}"), "confirm"),
        ChatProposalKind::Return { item_id, job_id, text } => (format!("return {item_id}/{job_id}: {}", clip(text, 80)), "confirm"),
        ChatProposalKind::Drop { id, word } => (format!("drop {id} (word {word})"), "strong"),
        ChatProposalKind::Repo { id, repo, branch } => (format!("set {id} to {repo} @ {branch}"), "confirm"),
        ChatProposalKind::ResolvePr { id } => (format!("resolve PR {id}"), "strong"),
        ChatProposalKind::Merge { id } => (format!("merge {id}"), "strong"),
        ChatProposalKind::Send { item_id, message_id, text } => (format!("send {item_id}/{message_id}: {}", clip(text, 80)), "strong"),
        ChatProposalKind::Discard { item_id, message_id } => (format!("discard {item_id}/{message_id}"), "strong"),
        ChatProposalKind::Compose { id, text } => (format!("compose on {id}: {}", clip(text, 80)), "confirm"),
        ChatProposalKind::Answer { kind, id, .. } => (format!("answer {kind} {id}"), "confirm"),
        ChatProposalKind::Permit { kind, id, choice } => (format!("{choice} permit on {kind} {id}"), "confirm"),
        ChatProposalKind::RetryNeeds { id } => (format!("retry needs step on {id}"), "confirm"),
        ChatProposalKind::Plan { id } => (format!("start planning {id}"), "confirm"),
        ChatProposalKind::Waive { id, point_id } => (format!("close note {point_id} on {id}"), "confirm"),
        ChatProposalKind::Project { id, project } if project.trim().is_empty() => {
            (format!("clear the project on {id}"), "confirm")
        }
        ChatProposalKind::Project { id, project } => (format!("move {id} to project {project}"), "confirm"),
        ChatProposalKind::CalendarAdd { draft } => (format!("add calendar entry {}", draft.title), "confirm"),
        ChatProposalKind::CalendarUpdate { id, draft } => {
            (format!("edit calendar entry {id}: {}", draft.title), "confirm")
        }
        ChatProposalKind::CalendarDone { id, done } => (format!("mark calendar {id} {}", if *done { "done" } else { "open" }), "confirm"),
        ChatProposalKind::CalendarDelete { id } => (format!("delete calendar entry {id}"), "strong"),
        ChatProposalKind::CalendarLink { entry_id, item_id } => (format!("link {item_id} to {entry_id}"), "confirm"),
        ChatProposalKind::CalendarUnlink { entry_id, item_id } => (format!("unlink {item_id} from {entry_id}"), "confirm"),
    }
}

fn proposal_effect(kind: &ChatProposalKind) -> Effect {
    match kind {
        ChatProposalKind::Inbox { text } => Effect::Inbox { text: text.clone() },
        ChatProposalKind::Note { id, text } => Effect::Note { id: id.clone(), text: text.clone() },
        ChatProposalKind::Approve { id } => Effect::Approve { id: id.clone() },
        ChatProposalKind::Apply { id } => Effect::Apply { id: id.clone() },
        ChatProposalKind::Reject { id, text } => Effect::Reject { id: id.clone(), text: text.clone() },
        ChatProposalKind::Accept { item_id, job_id } => Effect::Accept { item_id: item_id.clone(), job_id: job_id.clone() },
        ChatProposalKind::Fix { item_id, job_id } => Effect::Fix { item_id: item_id.clone(), job_id: job_id.clone() },
        ChatProposalKind::Return { item_id, job_id, text } => Effect::Return { item_id: item_id.clone(), job_id: job_id.clone(), text: text.clone() },
        ChatProposalKind::Drop { id, word } => Effect::Drop { id: id.clone(), word: word.clone() },
        ChatProposalKind::Repo { id, repo, branch } => Effect::Repo { id: id.clone(), repo: repo.clone(), branch: branch.clone() },
        ChatProposalKind::ResolvePr { id } => Effect::ResolvePr { id: id.clone() },
        ChatProposalKind::Merge { id } => Effect::Merge { id: id.clone() },
        ChatProposalKind::Send { item_id, message_id, text } => Effect::Send { item_id: item_id.clone(), message_id: message_id.clone(), text: text.clone() },
        ChatProposalKind::Discard { item_id, message_id } => Effect::Discard { item_id: item_id.clone(), message_id: message_id.clone() },
        ChatProposalKind::Compose { id, text } => Effect::Compose { id: id.clone(), text: text.clone() },
        ChatProposalKind::Answer { kind, id, picks, others, notes } => Effect::Answer {
            kind: if kind == "job" { super::Kind::Job } else { super::Kind::Item },
            id: id.clone(),
            picks: picks.clone(),
            others: others.clone(),
            notes: notes.clone(),
        },
        ChatProposalKind::Permit { kind, id, choice } => Effect::Permit {
            kind: if kind == "job" { super::Kind::Job } else { super::Kind::Item },
            id: id.clone(),
            choice: choice.clone(),
        },
        ChatProposalKind::RetryNeeds { id } => Effect::RetryNeeds { id: id.clone() },
        ChatProposalKind::Plan { id } => Effect::Plan { id: id.clone() },
        ChatProposalKind::Waive { id, point_id } => {
            Effect::Waive { id: id.clone(), point_id: point_id.clone() }
        }
        ChatProposalKind::Project { id, project } => {
            Effect::SetProject { id: id.clone(), project: project.clone() }
        }
        ChatProposalKind::CalendarAdd { draft } => Effect::CalendarAdd { draft: draft.clone() },
        ChatProposalKind::CalendarUpdate { id, draft } => {
            Effect::CalendarUpdate { id: id.clone(), draft: draft.clone() }
        }
        ChatProposalKind::CalendarDone { id, done } => Effect::CalendarDone { id: id.clone(), done: *done },
        ChatProposalKind::CalendarDelete { id } => Effect::CalendarDelete { id: id.clone() },
        ChatProposalKind::CalendarLink { entry_id, item_id } => Effect::CalendarLink { entry_id: entry_id.clone(), item_id: item_id.clone() },
        ChatProposalKind::CalendarUnlink { entry_id, item_id } => Effect::CalendarUnlink { entry_id: entry_id.clone(), item_id: item_id.clone() },
    }
}

fn clip(text: &str, cap: usize) -> String {
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count >= cap {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatMode {
    Normal,
    Help,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardChoice {
    pub id: String,
    pub title: String,
    pub project: Option<String>,
    pub state: String,
    pub updated_at: String,
    pub rank: u8,
}

pub(crate) struct ChatState {
    worker: ChatWorker,
    mode: ChatMode,
    input: String,
    typing: bool,
    transcript: Vec<Line<'static>>,
    streaming: String,
    status: String,
    help_scroll: u16,
    scroll: u16,
    pending: Option<PendingBridge>,
    /// An accepted proposal's caller, answered once Keel has run it.
    awaiting: Option<Sender<BridgeReply>>,
    queued: VecDeque<PendingBridge>,
    proposal: Option<ChatProposal>,
    decision: Option<(String, bool)>,
    strong_typing: bool,
    confirm_text: String,
    transcript_path: PathBuf,
    stats: String,
    card_choices: Vec<CardChoice>,
    suggestions: Vec<CardChoice>,
    suggestion_cursor: usize,
    mention_start: Option<usize>,
    active_card: Option<CardChoice>,
    active_enabled: bool,
    pinned: Vec<CardChoice>,
    recent_ids: Vec<String>,
    follow_tail: bool,
}

impl ChatState {
    #[cfg(test)]
    pub(crate) fn test_state() -> Self {
        Self {
            worker: ChatWorker::spawn_offscreen(),
            mode: ChatMode::Normal,
            input: String::new(),
            typing: false,
            transcript: Vec::new(),
            streaming: String::new(),
            status: "ready".into(),
            help_scroll: 0,
            scroll: 0,
            pending: None,
            awaiting: None,
            queued: VecDeque::new(),
            proposal: None,
            decision: None,
            strong_typing: false,
            confirm_text: String::new(),
            transcript_path: PathBuf::new(),
            stats: String::new(),
            card_choices: Vec::new(),
            suggestions: Vec::new(),
            suggestion_cursor: 0,
            mention_start: None,
            active_card: None,
            active_enabled: true,
            pinned: Vec::new(),
            recent_ids: Vec::new(),
            follow_tail: true,
        }
    }

    pub(crate) fn new(config: &crate::config::Config) -> Result<Self> {
        worker::ensure_chat_dir(config)?;
        let worker = ChatWorker::spawn(config)?;
        let chat_dir = worker::chat_dir(config);
        let transcript_path = chat_dir.join("transcript.jsonl");
        let mut transcript = load_transcript(&transcript_path);
        if transcript.is_empty() {
            transcript.push(Line::from(Span::styled(
                "Orchestrator. Ask about cards, @k_<id> references, or what is waiting.",
                Style::default().fg(Color::DarkGray),
            )));
        }
        Ok(Self {
            worker,
            mode: ChatMode::Normal,
            input: String::new(),
            typing: false,
            transcript,
            streaming: String::new(),
            status: "ready".into(),
            help_scroll: 0,
            scroll: 0,
            pending: None,
            awaiting: None,
            queued: VecDeque::new(),
            proposal: None,
            decision: None,
            strong_typing: false,
            confirm_text: String::new(),
            transcript_path,
            stats: String::new(),
            card_choices: Vec::new(),
            suggestions: Vec::new(),
            suggestion_cursor: 0,
            mention_start: None,
            active_card: None,
            active_enabled: true,
            pinned: Vec::new(),
            recent_ids: Vec::new(),
            follow_tail: true,
        })
    }

    pub(crate) fn set_card_choices(
        &mut self,
        choices: Vec<CardChoice>,
        active_id: Option<&str>,
    ) {
        self.card_choices = choices;
        self.active_card = active_id
            .and_then(|id| self.card_choices.iter().find(|card| card.id == id).cloned());
        let choices = &self.card_choices;
        self.pinned.retain_mut(|pin| {
            if let Some(fresh) = choices.iter().find(|card| card.id == pin.id) {
                *pin = fresh.clone();
                true
            } else {
                false
            }
        });
    }

    pub(crate) fn is_typing(&self) -> bool {
        self.typing || self.strong_typing
    }

    pub(crate) fn can_open_modes(&self) -> bool {
        !self.typing
            && !self.strong_typing
            && self.proposal.is_none()
            && matches!(self.mode, ChatMode::Normal)
    }

    pub(crate) fn input_text(&self) -> &str {
        &self.input
    }

    fn context_chips(&self) -> String {
        let mut parts = Vec::new();
        if !self.pinned.is_empty() {
            let pins: Vec<String> = self
                .pinned
                .iter()
                .map(|card| format!("@{}", clip(&card.id, 10)))
                .collect();
            parts.push(format!("pinned {}", pins.join(" ")));
        }
        if let Some(active) = &self.active_card {
            if self.active_enabled {
                parts.push(format!(
                    "active @{} {}",
                    clip(&active.id, 10),
                    clip(&active.title, 28)
                ));
            }
        }
        parts.join(" · ")
    }

    fn remember_card(&mut self, id: &str) {
        self.recent_ids.retain(|seen| seen != id);
        self.recent_ids.insert(0, id.to_string());
        self.recent_ids.truncate(8);
    }

    fn refresh_suggestions(&mut self) {
        self.suggestions.clear();
        self.suggestion_cursor = 0;
        let Some(start) = self.mention_start else {
            return;
        };
        if start >= self.input.len() || !self.input[start..].starts_with('@') {
            self.mention_start = None;
            return;
        }
        let query = self.input[start + 1..].trim().to_lowercase();
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mut scored: Vec<(i32, CardChoice)> = self
            .card_choices
            .iter()
            .filter_map(|card| {
                if tokens.is_empty() {
                    let mut score = 0;
                    if self
                        .active_card
                        .as_ref()
                        .is_some_and(|active| active.id == card.id)
                    {
                        score += 100;
                    }
                    if self.pinned.iter().any(|pin| pin.id == card.id) {
                        score += 90;
                    }
                    if let Some(pos) = self.recent_ids.iter().position(|id| id == &card.id) {
                        score += 60 - pos as i32 * 4;
                    }
                    score += 20 - card.rank as i32;
                    return Some((score, card.clone()));
                }
                let hay_id = card.id.to_lowercase();
                let hay_title = card.title.to_lowercase();
                let hay_project = card.project.as_deref().unwrap_or("").to_lowercase();
                let hay_state = card.state.to_lowercase();
                let mut total = 0;
                for token in &tokens {
                    let best = fuzzy_score(token, &hay_id, 4)
                        .max(fuzzy_score(token, &hay_title, 3))
                        .max(fuzzy_score(token, &hay_project, 1))
                        .max(fuzzy_score(token, &hay_state, 1));
                    if best == 0 {
                        return None;
                    }
                    total += best;
                }
                let joined = format!("{hay_id} {hay_title}");
                if joined.starts_with(&query) {
                    total += 40;
                }
                if self
                    .active_card
                    .as_ref()
                    .is_some_and(|active| active.id == card.id)
                {
                    total += 12;
                }
                if self.pinned.iter().any(|pin| pin.id == card.id) {
                    total += 10;
                }
                Some((total, card.clone()))
            })
            .collect();
        scored.sort_by(|(left_score, left), (right_score, right)| {
            right_score
                .cmp(left_score)
                .then(left.rank.cmp(&right.rank))
                .then(right.updated_at.cmp(&left.updated_at))
                .then(left.id.cmp(&right.id))
        });
        self.suggestions = scored.into_iter().take(8).map(|(_, card)| card).collect();
    }

    fn complete_suggestion(&mut self) -> bool {
        let Some(card) = self.suggestions.get(self.suggestion_cursor).cloned() else {
            return false;
        };
        let start = self
            .mention_start
            .or_else(|| {
                self.input
                    .char_indices()
                    .rev()
                    .find(|(_, ch)| ch.is_whitespace())
                    .map(|(index, ch)| index + ch.len_utf8())
            })
            .unwrap_or(0);
        if start > self.input.len() {
            return false;
        }
        self.input.truncate(start);
        self.input.push('@');
        self.input.push_str(&card.id);
        self.input.push(' ');
        self.remember_card(&card.id);
        self.mention_start = None;
        self.suggestions.clear();
        self.suggestion_cursor = 0;
        true
    }

    pub(crate) fn take_decision(&mut self) -> Option<(String, Effect)> {
        let (detail, accepted) = self.decision.take()?;
        let proposal = self.proposal.clone()?;
        self.proposal = None;
        let proposal = proposal.clone();
        if let Some(pending) = self.pending.take() {
            if accepted {
                self.awaiting = Some(pending.reply);
            } else {
                let _ = pending.reply.send(BridgeReply { accepted, detail: detail.clone() });
            }
        }
        self.next_proposal();
        accepted.then(|| (detail, proposal_effect(&proposal.kind)))
    }

    /// The caller of the proposal `take_decision` just accepted. The TUI answers
    /// it with what Keel did, so a refused change does not read as done.
    pub(crate) fn take_reply(&mut self) -> Option<Sender<BridgeReply>> {
        self.awaiting.take()
    }

    pub(crate) fn poll(&mut self) {
        for event in self.worker.poll() {
            self.apply_event(event);
        }
        if self.proposal.is_none() {
            for pending in self.worker.poll_proposals() {
                self.queued.push_back(pending);
            }
        }
        self.next_proposal();
    }

    fn next_proposal(&mut self) {
        while self.proposal.is_none() {
            let Some(pending) = self.queued.pop_front() else {
                return;
            };
            match proposal_from_bridge(&pending.request) {
                Ok(proposal) => {
                    self.pending = Some(pending);
                    self.proposal = Some(proposal);
                }
                Err(err) => {
                    let _ = pending.reply.send(BridgeReply {
                        accepted: false,
                        detail: err,
                    });
                }
            }
        }
    }

    fn flush_stream(&mut self) {
        if self.streaming.is_empty() {
            return;
        }
        for line in self.streaming.lines() {
            self.transcript.push(Line::from(Span::raw(line.to_string())));
        }
        self.streaming.clear();
    }

    fn apply_event(&mut self, event: ChatEvent) {
        match event {
            ChatEvent::Started { session_id } => {
                self.status = format!("session {}", short_id(&session_id));
            }
            ChatEvent::Delta(text) => self.streaming.push_str(&text),
            ChatEvent::ToolUse(name) => {
                self.flush_stream();
                self.transcript.push(Line::from(Span::styled(
                    format!("· {name}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            ChatEvent::Final(text) => {
                if let Err(err) = append_transcript(&self.transcript_path, "assistant", &text) {
                    self.transcript.push(Line::from(Span::styled(
                        format!("error: transcript: {err}"),
                        Style::default().fg(Color::Red),
                    )));
                }
                if self.streaming.trim().is_empty() && !text.trim().is_empty() {
                    for line in text.lines() {
                        self.transcript.push(Line::from(Span::raw(line.to_string())));
                    }
                }
            }
            ChatEvent::Usage {
                cost_usd,
                input_tokens,
                output_tokens,
            } => {
                let mut parts = Vec::new();
                if let Some(cost) = cost_usd {
                    parts.push(format!("${cost:.3}"));
                }
                if let Some(input) = input_tokens {
                    parts.push(format!("in {input}"));
                }
                if let Some(output) = output_tokens {
                    parts.push(format!("out {output}"));
                }
                if !parts.is_empty() {
                    self.stats = parts.join(" · ");
                }
            }
            ChatEvent::TurnDone => {
                self.flush_stream();
                self.transcript.push(Line::from(""));
                self.status = "ready".into();
            }
            ChatEvent::Error(text) => {
                self.flush_stream();
                if let Err(err) = append_transcript(&self.transcript_path, "error", &text) {
                    self.transcript.push(Line::from(Span::styled(
                        format!("error: transcript: {err}"),
                        Style::default().fg(Color::Red),
                    )));
                }
                self.transcript.push(Line::from(Span::styled(
                    format!("error: {text}"),
                    Style::default().fg(Color::Red),
                )));
            }
        }
    }

    pub(crate) fn on_key(&mut self, key: Key) -> bool {
        if self.strong_typing {
            match key {
                Key::Esc => {
                    self.strong_typing = false;
                    self.confirm_text.clear();
                    self.status = "confirmation cancelled; press y again or n/Esc to decline".into();
                }
                Key::Enter | Key::Submit => {
                    if self.confirm_text.trim() == "CONFIRM" {
                        if let Some(proposal) = self.proposal.as_ref() {
                            self.decision = Some((format!("accepted {}", proposal.label()), true));
                        }
                        self.strong_typing = false;
                        self.confirm_text.clear();
                    } else {
                        self.status = "type CONFIRM exactly, then Enter or Ctrl-S".into();
                        self.confirm_text.clear();
                    }
                }
                Key::Backspace => {
                    self.confirm_text.pop();
                }
                Key::Char(ch) => {
                    if !ch.is_control() {
                        self.confirm_text.push(ch);
                    }
                }
                _ => {}
            }
            return false;
        }
        if let Some(proposal) = self.proposal.as_ref() {
            match key {
                Key::Char('y') if proposal.risk != "strong" => {
                    self.decision = Some((format!("accepted {}", proposal.label()), true));
                }
                Key::Char('y') => {
                    self.strong_typing = true;
                    self.confirm_text.clear();
                    self.status = format!(
                        "type CONFIRM, then Enter or Ctrl-S to accept {}",
                        clip(proposal.summary.as_str(), 60)
                    );
                }
                Key::Char('n') | Key::Esc => {
                    self.decision = Some(("declined".into(), false));
                }
                _ => {}
            }
            return false;
        }
        if self.mode == ChatMode::Help {
            match key {
                Key::Esc | Key::Char('q' | '?') => self.mode = ChatMode::Normal,
                Key::Down | Key::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1)
                }
                Key::Up | Key::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                _ => {}
            }
            return false;
        }
        if self.typing {
            match key {
                Key::Esc => {
                    self.typing = false;
                    self.input.clear();
                    self.suggestions.clear();
                    self.suggestion_cursor = 0;
                    self.mention_start = None;
                    self.status = "ready".into();
                }
                Key::Submit => self.submit_input(),
                Key::Backspace => {
                    self.input.pop();
                    if self
                        .mention_start
                        .is_some_and(|start| self.input.len() <= start)
                    {
                        self.mention_start = None;
                        self.suggestions.clear();
                        self.suggestion_cursor = 0;
                    } else if self.mention_start.is_some() {
                        self.refresh_suggestions();
                    }
                }
                Key::Char(ch) => {
                    if !ch.is_control() {
                        self.input.push(ch);
                        if ch == '@' {
                            self.mention_start = Some(self.input.len() - 1);
                        }
                        if self.mention_start.is_some() {
                            self.refresh_suggestions();
                        }
                    }
                }
                Key::Down if !self.suggestions.is_empty() => {
                    self.suggestion_cursor =
                        (self.suggestion_cursor + 1).min(self.suggestions.len() - 1);
                }
                Key::Up if !self.suggestions.is_empty() => {
                    self.suggestion_cursor = self.suggestion_cursor.saturating_sub(1);
                }
                Key::Tab if !self.suggestions.is_empty() => {
                    self.complete_suggestion();
                }
                Key::Enter if !self.suggestions.is_empty() => {
                    self.complete_suggestion();
                }
                _ => {}
            }
            return false;
        }
        match key {
            Key::Quit | Key::Char('q') => return true,
            Key::Char('?') => {
                self.help_scroll = 0;
                self.mode = ChatMode::Help;
            }
            Key::Char('i') => {
                self.typing = true;
                self.suggestions.clear();
                self.suggestion_cursor = 0;
                self.mention_start = None;
                self.status = "i type  ctrl-s send  esc cancel".into();
            }
            Key::Char('a') => {
                if self.active_card.is_some() {
                    self.active_enabled = !self.active_enabled;
                    self.status = if self.active_enabled {
                        "active card context on".into()
                    } else {
                        "active card context off".into()
                    };
                } else {
                    self.status = "no active card; select one on the board".into();
                }
            }
            Key::Char('p') => {
                if let Some(active) = self.active_card.clone() {
                    if let Some(pos) = self.pinned.iter().position(|pin| pin.id == active.id) {
                        self.pinned.remove(pos);
                        self.status = format!("unpinned @{}", clip(&active.id, 10));
                    } else if self.pinned.len() >= 8 {
                        self.status = "at most 8 pinned cards".into();
                    } else {
                        self.pinned.push(active.clone());
                        self.status = format!("pinned @{}", clip(&active.id, 10));
                    }
                } else {
                    self.status = "no active card; select one on the board".into();
                }
            }
            Key::Up | Key::Char('k') => {
                self.follow_tail = false;
                self.scroll = self.scroll.saturating_sub(3);
            }
            Key::Down | Key::Char('j') => {
                self.scroll = self.scroll.saturating_add(3);
                self.follow_tail = false;
            }
            Key::PageUp | Key::HalfUp => {
                self.follow_tail = false;
                self.scroll = self.scroll.saturating_sub(12);
            }
            Key::PageDown | Key::HalfDown => {
                self.scroll = self.scroll.saturating_add(12);
                self.follow_tail = false;
            }
            _ => {}
        }
        false
    }

    fn submit_input(&mut self) {
        let text = self.input.trim().to_string();
        self.typing = false;
        self.suggestions.clear();
        self.suggestion_cursor = 0;
        self.mention_start = None;
        if text.is_empty() {
            self.status = "ready".into();
            return;
        }
        for id in worker::card_refs(&text) {
            self.remember_card(&id);
        }
        self.flush_stream();
        if let Err(err) = append_transcript(&self.transcript_path, "user", &text) {
            self.transcript.push(Line::from(Span::styled(
                format!("error: transcript: {err}"),
                Style::default().fg(Color::Red),
            )));
        }
        self.transcript.push(Line::from(Span::styled(
            format!("you> {text}"),
            Style::default().fg(Color::Cyan),
        )));
        self.input.clear();
        self.follow_tail = true;
        self.status = "thinking".into();
        self.worker.send(ChatCmd::Turn(worker::TurnRequest {
            text,
            active_id: if self.active_enabled {
                self.active_card.as_ref().map(|card| card.id.clone())
            } else {
                None
            },
            pinned_ids: self.pinned.iter().map(|card| card.id.clone()).collect(),
        }));
    }

    /// Transcript, streaming answer, and pending proposal wrapped to `width`.
    fn display_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = self.transcript.clone();
        if !self.streaming.is_empty() {
            for line in self.streaming.lines() {
                lines.push(Line::from(Span::raw(line.to_string())));
            }
        }
        if let Some(proposal) = self.proposal.clone() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("PROPOSE [{}] {}", proposal.risk, proposal.summary),
                Style::default()
                    .fg(if proposal.risk == "strong" {
                        Color::Red
                    } else {
                        Color::Yellow
                    })
                    .add_modifier(Modifier::BOLD),
            )));
            if let Some(preview) = proposal.preview.as_deref() {
                lines.push(Line::from(Span::styled(
                    format!("card: {preview}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(Span::styled(
                if proposal.risk == "strong" {
                    "press y, type CONFIRM, then Enter or Ctrl-S · n/Esc declines"
                } else {
                    "y accepts · n/Esc declines"
                },
                Style::default().fg(Color::DarkGray),
            )));
        }
        if width == 0 {
            return lines;
        }
        lines
            .into_iter()
            .flat_map(|line| md::wrap_line(line, width))
            .collect()
    }

    fn prompt_now(&self) -> String {
        if self.strong_typing {
            format!("CONFIRM> {}", self.confirm_text)
        } else if self.typing {
            format!("> {}", self.input)
        } else {
            "i to type a prompt".to_string()
        }
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let prompt = self.prompt_now();
        let prompt_style = Style::default().fg(if self.typing {
            Color::White
        } else {
            Color::DarkGray
        });
        let prompt_width = area.width.saturating_sub(2).max(1) as usize;
        let prompt_lines = md::wrap_line(
            Line::from(Span::styled(prompt.clone(), prompt_style)),
            prompt_width,
        );
        let max_input = area.height.saturating_sub(5).max(3).min(7);
        let input_height = ((prompt_lines.len() as u16) + 2).clamp(3, max_input);
        let split = Layout::vertical([
            Constraint::Min(4),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .split(area);
        let chips = self.context_chips();
        let title = if chips.is_empty() {
            " chat · orchestrator ".to_string()
        } else {
            format!(
                " chat · orchestrator · {} ",
                clip(&chips, area.width.saturating_sub(28) as usize)
            )
        };
        let block = Block::default()
            .title(Span::styled(
                title,
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(split[0]);
        frame.render_widget(block, split[0]);
        let lines = self.display_lines(inner.width as usize);
        let max = lines
            .len()
            .saturating_sub(inner.height as usize)
            .min(u16::MAX as usize) as u16;
        if self.follow_tail || self.scroll > max {
            self.scroll = max;
        }
        frame.render_widget(Paragraph::new(lines).scroll((self.scroll, 0)), inner);

        let input_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if self.typing {
                Color::Cyan
            } else {
                Color::DarkGray
            }));
        let inner_input = input_block.inner(split[1]);
        frame.render_widget(input_block, split[1]);
        let visible_prompt = if prompt_lines.len() > inner_input.height as usize {
            prompt_lines[prompt_lines.len() - inner_input.height as usize..].to_vec()
        } else {
            prompt_lines
        };
        frame.render_widget(Paragraph::new(visible_prompt), inner_input);
        if self.typing && !self.suggestions.is_empty() {
            let width = area.width.min(76);
            let height = (self.suggestions.len() as u16 + 2).min(10);
            let x = area.x + area.width.saturating_sub(width) / 2;
            let y = area.y + split[1].y.saturating_sub(height);
            let popup = Rect { x, y, width, height };
            frame.render_widget(Clear, popup);
            let block = Block::default()
                .title(" cards ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Cyan));
            let row_width = width.saturating_sub(4) as usize;
            let lines: Vec<Line> = self
                .suggestions
                .iter()
                .enumerate()
                .map(|(index, card)| {
                    let project = card
                        .project
                        .as_deref()
                        .map(|project| format!(" [{project}]"))
                        .unwrap_or_default();
                    let text = format!(
                        "@{} · {}·{} {}",
                        card.id,
                        card.state.replace('_', " "),
                        project,
                        card.title
                    );
                    let line = Line::from(clip(&text, row_width));
                    if index == self.suggestion_cursor {
                        line.style(Style::default().add_modifier(Modifier::REVERSED))
                    } else {
                        line
                    }
                })
                .collect();
            frame.render_widget(Paragraph::new(lines).block(block), popup);
        }

        let bar = Style::default().bg(Color::DarkGray).fg(Color::White);
        let hint = Style::default().bg(Color::DarkGray).fg(Color::Gray);
        let stats = if self.stats.is_empty() {
            String::new()
        } else {
            format!("  {}", self.stats)
        };
        let spans = vec![
            Span::styled(
                " CHAT ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED),
            ),
            Span::styled(format!(" {}{stats}", self.status), bar),
            Span::styled("  i type  ctrl-s send  j/k scroll  V board  M modes  ? help  q quit", hint),
        ];
        frame.render_widget(Paragraph::new(Line::from(spans)), split[2]);

        if self.mode == ChatMode::Help {
            self.draw_help(frame, area);
        }
    }

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let lines = vec![
            Line::from("chat (read-only)"),
            Line::from("  i       type a prompt"),
            Line::from("  ctrl-s  send"),
            Line::from("  esc     cancel typing"),
            Line::from("  j k     scroll"),
            Line::from("  @       card suggestions, multi-word (up/down, tab/enter)"),
            Line::from("  a       toggle selected board card context"),
            Line::from("  p       pin/unpin the active card"),
            Line::from("  V       back to board"),
            Line::from("  M       modes menu"),
            Line::from("  ?       this help"),
            Line::from("  q       quit"),
            Line::from(""),
            Line::from("Proposals: y accepts, n/Esc declines."),
            Line::from("Strong actions: y, type CONFIRM, then Enter or Ctrl-S."),
            Line::from("Transcript and session live under <data_dir>/chat."),
        ];
        let width = area.width.min(68);
        let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(4).max(6));
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect { x, y, width, height };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(" chat keys ")
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Cyan));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false })
                .scroll((self.help_scroll, 0)),
            popup,
        );
    }
}

impl Drop for ChatState {
    fn drop(&mut self) {
        self.worker.send(ChatCmd::Shutdown);
    }
}

fn fuzzy_score(token: &str, haystack: &str, weight: i32) -> i32 {
    if token.is_empty() || haystack.is_empty() {
        return 0;
    }
    let base = if haystack == token {
        50
    } else if haystack.starts_with(token) {
        36
    } else if haystack
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .any(|word| !word.is_empty() && word.starts_with(token))
    {
        26
    } else if haystack.contains(token) {
        18
    } else if token.chars().count() >= 3
        && haystack
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
            .any(|word| !word.is_empty() && edit_distance_at_most(word, token, 1))
    {
        12
    } else if token.chars().count() >= 3 && is_subsequence(token, haystack) {
        6
    } else {
        0
    };
    base * weight
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle
        .chars()
        .all(|want| chars.any(|have| have == want))
}

fn edit_distance_at_most(left: &str, right: &str, max: usize) -> bool {
    let a: Vec<char> = left.chars().collect();
    let b: Vec<char> = right.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return false;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost));
        }
        prev = cur;
    }
    prev[b.len()] <= max
}

fn append_transcript(path: &Path, role: &str, text: &str) -> std::io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let line = serde_json::json!({ "role": role, "text": text });
    writeln!(file, "{line}")?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

const TRANSCRIPT_READ_MAX: u64 = 512 * 1024;

fn load_transcript(path: &Path) -> Vec<Line<'static>> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut text = String::new();
    if len > TRANSCRIPT_READ_MAX {
        let _ = file.seek(SeekFrom::Start(len - TRANSCRIPT_READ_MAX));
        let mut tail = Vec::new();
        if file.read_to_end(&mut tail).is_ok() {
            let start = tail
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|index| index + 1)
                .unwrap_or(0);
            text = String::from_utf8_lossy(&tail[start..]).into_owned();
        }
    } else {
        let mut all = Vec::new();
        if file.read_to_end(&mut all).is_ok() {
            text = String::from_utf8_lossy(&all).into_owned();
        }
    }
    let mut lines = Vec::new();
    for raw in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
            continue;
        };
        let role = value.get("role").and_then(|value| value.as_str()).unwrap_or("");
        let text = value.get("text").and_then(|value| value.as_str()).unwrap_or("");
        if role == "user" {
            lines.push(Line::from(Span::styled(
                format!("you> {text}"),
                Style::default().fg(Color::Cyan),
            )));
        } else if role == "assistant" {
            for line in text.lines() {
                lines.push(Line::from(Span::raw(line.to_string())));
            }
            lines.push(Line::from(""));
        } else if role == "error" {
            lines.push(Line::from(Span::styled(
                format!("error: {text}"),
                Style::default().fg(Color::Red),
            )));
        }
    }
    lines
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator_bridge::BridgeRequest;

    fn offscreen_worker() -> ChatWorker {
        ChatWorker::spawn_offscreen()
    }

    fn state() -> ChatState {
        ChatState {
            worker: offscreen_worker(),
            mode: ChatMode::Normal,
            input: String::new(),
            typing: false,
            transcript: Vec::new(),
            streaming: String::new(),
            status: "ready".into(),
            help_scroll: 0,
            scroll: 0,
            pending: None,
            awaiting: None,
            queued: VecDeque::new(),
            proposal: None,
            decision: None,
            strong_typing: false,
            confirm_text: String::new(),
            transcript_path: PathBuf::new(),
            stats: String::new(),
            card_choices: Vec::new(),
            suggestions: Vec::new(),
            suggestion_cursor: 0,
            mention_start: None,
            active_card: None,
            active_enabled: true,
            pinned: Vec::new(),
            recent_ids: Vec::new(),
            follow_tail: true,
        }
    }

    #[test]
    fn typing_collects_a_prompt_and_ctrl_s_submits_it() {
        let mut app = state();
        assert!(!app.on_key(Key::Char('i')));
        assert!(app.typing);
        for ch in "hello".chars() {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.input, "hello");
        app.on_key(Key::Submit);
        assert!(!app.typing);
        assert!(app.transcript.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("you> hello"))
        }));
    }

    #[test]
    fn streamed_text_flushes_on_turn_done_and_errors_are_visible() {
        let mut app = state();
        app.apply_event(ChatEvent::Started {
            session_id: "abcdef0123".into(),
        });
        assert_eq!(app.status, "session abcdef01");
        app.apply_event(ChatEvent::Delta("first ".into()));
        app.apply_event(ChatEvent::Delta("second".into()));
        assert_eq!(app.streaming, "first second");
        app.apply_event(ChatEvent::TurnDone);
        assert!(app.streaming.is_empty());
        assert!(app.transcript.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("first second"))
        }));
        app.apply_event(ChatEvent::Error("Not logged in".into()));
        assert!(app.transcript.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("error: Not logged in"))
        }));
    }

    #[test]
    fn an_accepted_proposal_answers_its_caller_only_after_keel_does() {
        let request = BridgeRequest {
            tool: "propose_note".into(),
            args: serde_json::json!({ "id": "k_1", "text": "note" }),
            card: None,
        };
        let mut app = state();
        let (tx, rx) = std::sync::mpsc::channel();
        app.proposal = Some(proposal_from_bridge(&request).unwrap());
        app.pending = Some(PendingBridge { request: request.clone(), reply: tx });
        app.on_key(Key::Char('y'));
        let (label, _) = app.take_decision().unwrap();
        assert!(label.starts_with("accepted"), "{label}");
        assert!(rx.try_recv().is_err(), "answered before keel ran it");
        let reply = app.take_reply().expect("the caller waits");
        reply.send(BridgeReply { accepted: false, detail: "refused".into() }).unwrap();
        assert!(!rx.try_recv().unwrap().accepted);

        let mut app = state();
        let (tx, rx) = std::sync::mpsc::channel();
        app.proposal = Some(proposal_from_bridge(&request).unwrap());
        app.pending = Some(PendingBridge { request, reply: tx });
        app.on_key(Key::Char('n'));
        assert!(app.take_decision().is_none());
        assert!(app.take_reply().is_none());
        assert_eq!(rx.try_recv().unwrap().detail, "declined");
    }

    #[test]
    fn proposal_confirm_and_decline_paths_are_explicit() {
        let mut app = state();
        let proposal = proposal_from_bridge(&BridgeRequest {
            tool: "propose_inbox".into(),
            args: serde_json::json!({ "text": "ship it" }),
            card: None,
        })
        .unwrap();
        app.proposal = Some(proposal);
        assert!(!app.on_key(Key::Char('y')));
        let (_, effect) = app.take_decision().unwrap();
        assert!(matches!(effect, Effect::Inbox { text } if text == "ship it"));

        let mut app = state();
        app.proposal = Some(
            proposal_from_bridge(&BridgeRequest {
                tool: "propose_note".into(),
                args: serde_json::json!({ "id": "k_1", "text": "note" }),
                card: None,
            })
            .unwrap(),
        );
        assert!(!app.on_key(Key::Esc));
        assert!(app.take_decision().is_none());
        assert!(app.proposal.is_none());
    }

    #[test]
    fn plan_proposal_maps_to_the_effect() {
        let proposal = proposal_from_bridge(&BridgeRequest {
            tool: "propose_plan".into(),
            args: serde_json::json!({ "id": "k_1" }),
            card: None,
        })
        .unwrap();
        assert_eq!(proposal.risk, "confirm");
        let effect = proposal_effect(&proposal.kind);
        assert!(matches!(effect, Effect::Plan { id } if id == "k_1"));
    }

    #[test]
    fn project_proposal_maps_to_the_effect() {
        let proposal = proposal_from_bridge(&BridgeRequest {
            tool: "propose_project".into(),
            args: serde_json::json!({ "id": "k_1", "project": "pilot" }),
            card: None,
        })
        .unwrap();
        assert_eq!(proposal.summary, "move k_1 to project pilot");
        let effect = proposal_effect(&proposal.kind);
        assert!(matches!(effect, Effect::SetProject { id, project } if id == "k_1" && project == "pilot"));
    }

    #[test]
    fn waive_proposal_maps_to_the_effect() {
        let proposal = proposal_from_bridge(&BridgeRequest {
            tool: "propose_waive".into(),
            args: serde_json::json!({ "id": "k_1", "point_id": "p_1" }),
            card: None,
        })
        .unwrap();
        assert_eq!(proposal.risk, "confirm");
        let effect = proposal_effect(&proposal.kind);
        assert!(matches!(effect, Effect::Waive { id, point_id } if id == "k_1" && point_id == "p_1"));
    }

    #[test]
    fn retry_needs_proposal_maps_to_the_effect() {
        let proposal = proposal_from_bridge(&BridgeRequest {
            tool: "propose_retry_needs".into(),
            args: serde_json::json!({ "id": "k_1" }),
            card: None,
        })
        .unwrap();
        assert_eq!(proposal.risk, "confirm");
        let effect = proposal_effect(&proposal.kind);
        assert!(matches!(effect, Effect::RetryNeeds { id } if id == "k_1"));
    }

    #[test]
    fn strong_proposals_require_a_typed_confirmation() {
        let mut app = state();
        let proposal = proposal_from_bridge(&BridgeRequest {
            tool: "propose_merge".into(),
            args: serde_json::json!({ "id": "k_1" }),
            card: None,
        })
        .unwrap();
        assert_eq!(proposal.risk, "strong");
        app.proposal = Some(proposal);
        assert!(!app.on_key(Key::Char('y')));
        assert!(app.strong_typing);
        for ch in "CONFIRM".chars() {
            app.on_key(Key::Char(ch));
        }
        app.on_key(Key::Submit);
        let (_, effect) = app.take_decision().unwrap();
        assert!(matches!(effect, Effect::Merge { id } if id == "k_1"));

        let mut app = state();
        app.proposal = Some(
            proposal_from_bridge(&BridgeRequest {
                tool: "propose_drop".into(),
                args: serde_json::json!({ "id": "k_1", "word": "drop" }),
                card: None,
            })
            .unwrap(),
        );
        assert!(!app.on_key(Key::Char('y')));
        for ch in "CONFIRM".chars() {
            app.on_key(Key::Char(ch));
        }
        app.on_key(Key::Enter);
        let (_, effect) = app.take_decision().unwrap();
        assert!(matches!(effect, Effect::Drop { id, word } if id == "k_1" && word == "drop"));

        let mut app = state();
        app.proposal = Some(
            proposal_from_bridge(&BridgeRequest {
                tool: "propose_merge".into(),
                args: serde_json::json!({ "id": "k_1" }),
                card: None,
            })
            .unwrap(),
        );
        app.on_key(Key::Char('y'));
        assert!(!app.on_key(Key::Enter));
        assert!(app.strong_typing);
        assert!(app.confirm_text.is_empty());
        assert!(app.decision.is_none());
        assert!(app.proposal.is_some());
        assert!(!app.on_key(Key::Esc));
        assert!(!app.strong_typing);
        assert!(app.proposal.is_some());
        assert!(app.status.contains("confirmation cancelled"));
    }

    #[test]
    fn queued_proposals_are_shown_one_at_a_time() {
        let mut app = state();
        let first = proposal_from_bridge(&BridgeRequest {
            tool: "propose_inbox".into(),
            args: serde_json::json!({ "text": "first" }),
            card: None,
        })
        .unwrap();
        let second = proposal_from_bridge(&BridgeRequest {
            tool: "propose_note".into(),
            args: serde_json::json!({ "id": "k_1", "text": "second" }),
            card: None,
        })
        .unwrap();
        app.proposal = Some(first);
        app.queued.push_back(PendingBridge {
            request: BridgeRequest {
                tool: "propose_note".into(),
                args: serde_json::json!({ "id": "k_1", "text": "second" }),
                card: None,
            },
            reply: std::sync::mpsc::channel().0,
        });
        app.on_key(Key::Char('y'));
        let (_, effect) = app.take_decision().unwrap();
        assert!(matches!(effect, Effect::Inbox { text } if text == "first"));
        assert_eq!(app.proposal, Some(second));
    }

    #[test]
    fn long_chat_lines_wrap_in_the_transcript_and_keep_tail_visible() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = state();
        let long = (1..=40)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        app.transcript.push(Line::from(Span::raw(long.clone())));
        app.transcript.push(Line::from("TAIL-MARK"));
        let wrapped = app.display_lines(24);
        assert!(wrapped.len() >= 10, "wrapped rows: {}", wrapped.len());
        for row in &wrapped {
            let text: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
            assert!(text.chars().count() <= 24, "row too wide: {text:?}");
        }
        let joined: String = wrapped
            .iter()
            .flat_map(|row| row.spans.iter().map(|span| span.content.as_ref()))
            .collect::<Vec<_>>()
            .join("");
        assert!(joined.contains("word1") && joined.contains("word40"), "{joined}");

        let mut terminal = Terminal::new(TestBackend::new(32, 14)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, frame.area()))
            .unwrap();
        let mut screen = String::new();
        for y in 0..14u16 {
            for x in 0..32u16 {
                screen.push_str(terminal.backend().buffer()[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("TAIL-MARK"), "{screen}");
        assert!(screen.contains("word40"), "{screen}");
    }

    #[test]
    fn long_prompt_wraps_and_shows_its_end_in_the_input_box() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = state();
        app.typing = true;
        app.input = format!("{}END-PROMPT", "prefix ".repeat(10));
        let mut terminal = Terminal::new(TestBackend::new(30, 16)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, frame.area()))
            .unwrap();
        let mut screen = String::new();
        for y in 0..16u16 {
            for x in 0..30u16 {
                screen.push_str(terminal.backend().buffer()[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("END-PROMPT"), "{screen}");
        assert!(screen.contains("prefix"), "{screen}");
    }

    #[test]
    fn transcript_round_trips_and_usage_updates_stats() {
        let root = std::env::temp_dir().join(format!(
            "keel-chat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut app = state();
        app.transcript_path = root.join("transcript.jsonl");
        app.apply_event(ChatEvent::Started {
            session_id: "session-123".into(),
        });
        append_transcript(&app.transcript_path, "user", "hello").unwrap();
        app.apply_event(ChatEvent::Final("world".into()));
        let loaded = load_transcript(&app.transcript_path);
        let text: Vec<String> = loaded
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(text.iter().any(|line| line == "you> hello"), "{text:?}");
        assert!(text.iter().any(|line| line == "world"), "{text:?}");
        app.apply_event(ChatEvent::Usage {
            cost_usd: Some(0.01),
            input_tokens: Some(12),
            output_tokens: Some(3),
        });
        assert_eq!(app.stats, "$0.010 · in 12 · out 3");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autocomplete_clears_on_submit_cancel_and_handles_multibyte_space() {
        let mut app = state();
        app.set_card_choices(
            vec![CardChoice {
                id: "k_abc".into(),
                title: "Pin".into(),
                project: None,
                state: "inbox".into(),
                updated_at: "2026-12-18T00:00:00Z".into(),
                rank: 5,
            }],
            None,
        );
        app.on_key(Key::Char('i'));
        for ch in "ask @k_a".chars() {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.suggestions.len(), 1);
        app.on_key(Key::Esc);
        assert!(app.suggestions.is_empty());
        app.on_key(Key::Char('i'));
        assert!(app.suggestions.is_empty());
        for ch in "summarize\u{00a0}@k_a".chars() {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.suggestions.len(), 1);
        app.on_key(Key::Tab);
        assert_eq!(app.input, "summarize\u{00a0}@k_abc ");
    }

    #[test]
    fn missing_chat_skill_is_reported() {
        let root = std::env::temp_dir().join(format!(
            "keel-chat-missing-skill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = crate::config::Config {
            profile: "default".into(),
            port: 7431,
            data_dir: root.clone(),
            work_root: root.clone(),
            runtime_dir: root.clone(),
            socket_path: root.join("keel.sock"),
            lock_path: root.join("keel.lock"),
            db_path: root.join("keel.db"),
            docs_dir: root.join("docs"),
            publish_root: root.join("artifacts"),
            config_dir: root.clone(),
            intakes: Vec::new(),
            source_adapters: std::collections::BTreeMap::new(),
            auto_plan: std::collections::BTreeSet::new(),
            default_adapter: None,
            project: None,
            adapters: std::collections::BTreeMap::new(),
            teams: None,
            pr_skill: None,
            pr_skills: std::collections::BTreeMap::new(),
            chat_bridge: None,
            chat_adapter: "claude".into(),
            chat_model: None,
            orchestrator_calendar: false,
            chat_skills: vec!["missing-skill".into()],
            remote: Default::default(),
            one_click_envs: Default::default(),
            artifacts: Default::default(),
            firmware: Default::default(),
            client: Default::default(),
            tui: Default::default(),
        };
        let err = worker::system_prompt(&config).unwrap_err();
        assert!(err.to_string().contains("missing-skill"), "{err}");
    }

    #[test]
    fn at_autocomplete_filters_cards_and_completes() {
        let mut app = state();
        app.set_card_choices(
            vec![
                CardChoice {
                    id: "k_abc".into(),
                    title: "Pin the walk".into(),
                    project: None,
                    state: "inbox".into(),
                    updated_at: "2026-12-18T00:00:00Z".into(),
                    rank: 5,
                },
                CardChoice {
                    id: "k_other".into(),
                    title: "Other card".into(),
                    project: None,
                    state: "inbox".into(),
                    updated_at: "2026-12-18T00:00:00Z".into(),
                    rank: 5,
                },
            ],
            Some("k_abc"),
        );
        app.on_key(Key::Char('i'));
        for ch in "summarize @k_ab".chars() {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.suggestions.len(), 1);
        assert_eq!(app.suggestions[0].id, "k_abc");
        app.on_key(Key::Tab);
        assert_eq!(app.input, "summarize @k_abc ");
        assert!(app.suggestions.is_empty());
    }

    #[test]
    fn multi_word_at_autocomplete_ranks_fuzzy_matches_and_replaces_the_whole_query() {
        let mut app = state();
        app.set_card_choices(
            vec![
                CardChoice {
                    id: "k_1".into(),
                    title: "Fix CMS image upload".into(),
                    project: Some("aeos".into()),
                    state: "awaiting_plan_review".into(),
                    updated_at: "2026-12-18T02:00:00Z".into(),
                    rank: 2,
                },
                CardChoice {
                    id: "k_2".into(),
                    title: "Other card".into(),
                    project: None,
                    state: "inbox".into(),
                    updated_at: "2026-12-18T03:00:00Z".into(),
                    rank: 5,
                },
                CardChoice {
                    id: "k_3".into(),
                    title: "CMS cleanup".into(),
                    project: None,
                    state: "implementing".into(),
                    updated_at: "2026-12-18T01:00:00Z".into(),
                    rank: 5,
                },
            ],
            Some("k_3"),
        );
        app.on_key(Key::Char('i'));
        for ch in "check @cms upload".chars() {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.suggestions.len(), 1);
        assert_eq!(app.suggestions[0].id, "k_1");
        app.on_key(Key::Tab);
        assert_eq!(app.input, "check @k_1 ");
        assert!(app.suggestions.is_empty());

        // Empty query ranks the active card first, then pinned cards.
        app.input.clear();
        app.mention_start = None;
        app.on_key(Key::Char('@'));
        assert_eq!(app.suggestions[0].id, "k_3");

        // Typo tolerance and project matching.
        app.input = "look at @aeos uplod".into();
        app.mention_start = Some(8);
        app.refresh_suggestions();
        assert_eq!(app.suggestions[0].id, "k_1", "{:?}", app.suggestions);
    }

    #[test]
    fn active_card_and_pin_toggles_are_explicit() {
        let choices = vec![
            CardChoice {
                id: "k_1".into(),
                title: "First".into(),
                project: None,
                state: "inbox".into(),
                updated_at: "2026-12-18T00:00:00Z".into(),
                rank: 5,
            },
            CardChoice {
                id: "k_2".into(),
                title: "Second".into(),
                project: None,
                state: "implementing".into(),
                updated_at: "2026-12-18T00:00:00Z".into(),
                rank: 5,
            },
        ];
        let mut app = state();
        app.set_card_choices(choices, Some("k_1"));
        assert_eq!(app.active_card.as_ref().unwrap().id, "k_1");
        assert!(app.context_chips().contains("active @k_1"));
        app.on_key(Key::Char('a'));
        assert!(!app.active_enabled);
        assert!(!app.context_chips().contains("active"));
        app.on_key(Key::Char('a'));
        assert!(app.active_enabled);
        app.on_key(Key::Char('p'));
        assert_eq!(app.pinned.len(), 1);
        assert!(app.context_chips().contains("pinned @k_1"));
        app.on_key(Key::Char('p'));
        assert!(app.pinned.is_empty());

        let mut app = state();
        app.set_card_choices(
            vec![CardChoice {
                id: "k_1".into(),
                title: "First".into(),
                project: None,
                state: "inbox".into(),
                updated_at: "2026-12-18T00:00:00Z".into(),
                rank: 5,
            }],
            None,
        );
        app.on_key(Key::Char('a'));
        assert!(app.status.contains("no active card"), "{}", app.status);
    }

    #[test]
    fn chat_skills_are_appended_to_the_system_prompt() {
        let root = std::env::temp_dir().join(format!(
            "keel-chat-skill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let skill_dir = root.join("skills").join("ops-systems");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "Use the CMS safely.").unwrap();
        let config = crate::config::Config {
            profile: "default".into(),
            port: 7431,
            data_dir: root.clone(),
            work_root: root.clone(),
            runtime_dir: root.clone(),
            socket_path: root.join("keel.sock"),
            lock_path: root.join("keel.lock"),
            db_path: root.join("keel.db"),
            docs_dir: root.join("docs"),
            publish_root: root.join("artifacts"),
            config_dir: root.clone(),
            intakes: Vec::new(),
            source_adapters: std::collections::BTreeMap::new(),
            auto_plan: std::collections::BTreeSet::new(),
            default_adapter: None,
            project: None,
            adapters: std::collections::BTreeMap::new(),
            teams: None,
            pr_skill: None,
            pr_skills: std::collections::BTreeMap::new(),
            chat_bridge: None,
            chat_adapter: "claude".into(),
            chat_model: None,
            orchestrator_calendar: false,
            chat_skills: vec!["ops-systems".into()],
            remote: Default::default(),
            one_click_envs: Default::default(),
            artifacts: Default::default(),
            firmware: Default::default(),
            client: Default::default(),
            tui: Default::default(),
        };
        let prompt = worker::system_prompt(&config).unwrap();
        assert!(prompt.contains("# Skill: ops-systems"), "{prompt}");
        assert!(prompt.contains("Use the CMS safely."), "{prompt}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn help_and_v_switch_are_deterministic() {
        let mut app = state();
        app.on_key(Key::Char('?'));
        assert_eq!(app.mode, ChatMode::Help);
        app.on_key(Key::Esc);
        assert_eq!(app.mode, ChatMode::Normal);
        assert!(app.on_key(Key::Char('q')));
        assert!(app.on_key(Key::Quit));
    }
}

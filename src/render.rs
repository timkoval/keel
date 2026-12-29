//! Card, plan, queue, and board shells. The daemon is the only writer. Text is escaped.
//! There is no markdown twin. The board and the card carry one pinned script that
//! restores scroll. Every other document stays `script-src 'none'`.

use serde_json::{json, Value};

const TOKENS: &str = include_str!("../design/tokens.css");
const CARD: &str = include_str!("../design/card.html");
const PLAN: &str = include_str!("../design/plan.html");
const QUEUE: &str = include_str!("../design/queue.html");
const BOARD: &str = include_str!("../design/board.html");
const KEEP_PLACE: &str = include_str!("../design/keep-place.js");

#[derive(Debug, Clone)]
pub struct PointView {
    pub id: String,
    pub text: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct CardView {
    pub id: String,
    pub title: String,
    pub body: String,
    pub source: String,
    pub repo: Option<String>,
    pub target_branch: Option<String>,
    pub state: String,
    pub summary: String,
    pub plan_rev: i64,
    pub created_at: String,
    pub updated_at: String,
    pub open_points: Vec<PointView>,
    /// Human remarks and plan-revision replies, oldest first.
    pub turns: Vec<DiscussionTurn>,
    /// Set only while the item is `merge_conflict`.
    pub fixer: Option<FixerCount>,
    /// Pull request for this item's feature branch, when one is open.
    pub pr_url: Option<String>,
    /// Job title and the handoff error, while that failure is still the latest event.
    pub failures: Vec<(String, String)>,
    /// Job title and the findings or manual summary.
    pub results: Vec<(String, String)>,
    pub kind: String,
    /// Ops dry-run. Empty for a code item.
    pub diff: Option<String>,
    /// False hides approve while the item is `awaiting_approval`.
    pub ops_ready: bool,
    /// Why the dry run is not ready, or why apply did not land.
    pub ops_note: Option<String>,
    /// Durable manual steps reported by the latest prepare/apply result.
    pub needs: Vec<crate::state::NeedsStep>,
    pub link: Option<String>,
    pub drop_reason: Option<String>,
    /// Teams drafts and posts for this card, oldest first. Discarded rows are omitted.
    pub messages: Vec<MessageView>,
    /// True when `[notify.teams]` is enabled. Drafts stay visible either way.
    pub teams_on: bool,
    /// True when the card has a default recipient, so a person can write another message.
    pub can_compose: bool,
    /// Tag without a leading `#`. Empty shows nothing.
    pub project: Option<String>,
    /// Live Claude question. None when the claim is not waiting.
    pub question: Option<Value>,
    /// Plain text when the pane is blocked and no question was stored.
    pub pane_wait: Option<String>,
    /// `drop`, or `drop force` while an agent is holding the card. None hides the form.
    pub drop_word: Option<String>,
    /// Summary from the stored plan. None until that document exists.
    pub plan_summary: Option<String>,
    pub sections: Vec<PlanSection>,
    /// Jobs from the current plan. Empty before a plan exists.
    pub plan_jobs: Vec<PlanJobView>,
    /// The revision before this one. None on the first plan.
    pub previous_plan_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MessageView {
    pub id: String,
    pub recipient: String,
    pub text: String,
    /// `draft`, `queued`, `delivered`, or `stuck`.
    pub state: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DiscussionTurn {
    /// `you` or `revise`.
    pub who: String,
    pub text: String,
    /// A resolved or waived remark stays, dimmed.
    pub dim: bool,
}

#[derive(Debug, Clone)]
pub struct PlanSection {
    pub heading: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct PlanJobView {
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub title: String,
    pub acceptance: String,
    /// `code`, `findings`, or `manual`.
    pub kind: String,
    /// True when this row has leaves. The plan page chips it.
    pub container: bool,
}

#[derive(Debug, Clone)]
pub struct PlanView {
    pub id: String,
    pub title: String,
    pub state: String,
    pub summary: String,
    pub plan_rev: i64,
    pub updated_at: String,
    pub previous_url: Option<String>,
    pub open_points: Vec<PointView>,
    pub sections: Vec<PlanSection>,
    pub jobs: Vec<PlanJobView>,
}

#[derive(Debug, Clone)]
pub struct QueueLink {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub url: String,
    /// Set for a feedback row. The review document is not served yet.
    pub item_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct QueueView {
    pub heading: String,
    /// `plan-review` or `feedback`. Not stored.
    pub name: String,
    pub rows: Vec<QueueLink>,
}

#[derive(Debug, Clone)]
pub struct BoardJobView {
    pub id: String,
    pub title: String,
    pub state: String,
    pub parent_id: Option<String>,
    /// True when another job on this item lists this id as its parent.
    pub container: bool,
    /// Current review page. Set once a review has been submitted.
    pub review_url: Option<String>,
    /// `code`, `findings`, or `manual`.
    pub kind: String,
    /// Board path that accepts this leaf. An approved review, or a manual job.
    pub accept_path: Option<String>,
    /// Board path that sends this review back to the implementer.
    pub fix_path: Option<String>,
    /// Board path that sends a manual job back. The form posts `text`.
    pub return_path: Option<String>,
    /// Findings or manual summary, once the result is stored.
    pub outcome: Option<String>,
    /// Why the last handoff failed, while that failure is still the latest event.
    pub failure: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BoardItemView {
    pub id: String,
    pub title: String,
    pub state: String,
    /// Used to order rows that share an attention rank. Newest first.
    pub updated_at: String,
    pub card_url: String,
    pub plan_url: Option<String>,
    /// Pull request into `main` for this item's feature branch.
    pub pr_url: Option<String>,
    pub jobs: Vec<BoardJobView>,
    /// Newest remark, if the card has any. The thread itself is on the card.
    pub latest: Option<String>,
    /// Set only for `merge_conflict`. The integrate checkout is a directory.
    pub integrate_worktree: Option<String>,
    /// Set only for `merge_conflict`. How many fixer passes this conflict has used.
    pub fixer: Option<FixerCount>,
    /// Ops dry-run shown while the item is `awaiting_approval`.
    pub diff: Option<String>,
    /// False hides approve. A missing dry-run flag is not ready.
    pub ops_ready: bool,
    /// Shown with the dry run: not ready, or apply did not land.
    pub ops_note: Option<String>,
    /// Durable manual steps reported by the latest prepare/apply result.
    pub needs: Vec<crate::state::NeedsStep>,
    pub link: Option<String>,
    pub reason: Option<String>,
    /// Inbox fill status, or why an `awaiting_merge` card has not landed.
    pub note: Option<String>,
    /// Tag without a leading `#`. Empty shows nothing.
    pub project: Option<String>,
    /// Live Claude question for this card. None when nothing is waiting.
    pub question: Option<Value>,
    /// Plain text when the pane is blocked and no question was stored.
    pub pane_wait: Option<String>,
}

/// Fixer launches since the latest merge attempt, and the cap that stops the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixerCount {
    pub passes: i64,
    pub cap: i64,
}

/// `fixer 2 of 3`, or `fixer stopped, 3 of 3` once the cap is reached.
pub fn fixer_label(passes: i64, cap: i64) -> String {
    if passes >= cap {
        format!("fixer stopped, {passes} of {cap}")
    } else {
        format!("fixer {passes} of {cap}")
    }
}

#[derive(Debug, Clone)]
pub struct BoardView {
    pub columns: Vec<String>,
    pub items: Vec<BoardItemView>,
}

/// The inbox column's composer. One description; a filing run fills the card.
#[derive(Debug, Clone)]
pub struct InboxForm {
    pub error: Option<String>,
    pub text: String,
}

impl InboxForm {
    pub fn fresh() -> Self {
        Self {
            error: None,
            text: String::new(),
        }
    }
}

pub fn card_page(card: &CardView) -> String {
    card_page_with(card, None)
}

pub fn card_page_with(card: &CardView, drop_error: Option<&str>) -> String {
    let doc = card_doc(card);
    let repo = card.repo.as_deref().filter(|value| !value.is_empty());
    let branch = card
        .target_branch
        .as_deref()
        .filter(|value| !value.is_empty());
    let repo_branch = escape(&match (repo, branch) {
        (None, None) => "unset".to_string(),
        (repo, branch) => format!(
            "{} / {}",
            repo.unwrap_or("unset"),
            branch.unwrap_or("unset")
        ),
    });
    let rev = card.plan_rev.to_string();
    fill(
        CARD,
        &[
            ("tokens", TOKENS),
            ("policy", &live_policy_meta()),
            ("keep", &keep_tag()),
            ("title", &escape(&card.title)),
            ("item_id", &escape(&card.id)),
            ("state", &escape(&card.state)),
            ("project", &project_chip(&card.project)),
            ("rev", &rev),
            ("source", &escape(&card.source)),
            ("created_at", &escape(&card.created_at)),
            ("repo_branch", &repo_branch),
            ("repo_form", &repo_form(card)),
            ("passes", &passes_row(&card.fixer)),
            ("pr", &pr_row(&card.pr_url)),
            ("failures", &failures_row(&card.failures)),
            ("results", &results_row(&card.results)),
            ("kind", &kind_row(&card.kind)),
            ("link", &link_row(&card.link)),
            ("reason", &reason_row(&card.drop_reason)),
            ("file_note", &file_note(card)),
            ("diff", &diff_block(&card.diff)),
            ("ops", &ops_forms(card)),
            ("plan", &plan_block(card)),
            ("jobs", &jobs_block(card)),
            ("talk", &talk_html(card)),
            ("body_rest", &body_rest(card)),
            ("drop", &drop_form(card, drop_error)),
            ("doc", &json_for_html(&doc)),
        ],
    )
}

fn repo_form(card: &CardView) -> String {
    if card.kind == "ops" {
        return String::new();
    }
    if card.repo.as_deref().is_some_and(|path| !path.is_empty()) {
        return String::new();
    }
    if finished(&card.state) {
        return String::new();
    }
    format!(
        "<form class=\"act\" method=\"post\" action=\"/i/{id}/repo\">\n<label>repo<input name=\"repo\" maxlength=\"512\" required></label>\n<label>branch<input name=\"branch\" maxlength=\"100\" required></label>\n<button type=\"submit\">set repo</button>\n</form>\n",
        id = escape(&card.id)
    )
}

fn ask_html(id: &str, question: Option<&Value>, pane_wait: Option<&str>) -> String {
    if let Some(question) = question {
        return question_form(id, question);
    }
    match pane_wait.filter(|text| !text.is_empty()) {
        Some(text) => format!("<pre class=\"body\">{}</pre>\n", escape(text)),
        None => String::new(),
    }
}

fn question_form(id: &str, question: &Value) -> String {
    let Some(parts) = question.get("questions").and_then(Value::as_array) else {
        return String::new();
    };
    if parts.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "<form class=\"act\" method=\"post\" action=\"/i/{}/answer\">\n",
        escape(id)
    );
    for (index, part) in parts.iter().enumerate() {
        let header = part
            .get("header")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("Question");
        let body = part.get("question").and_then(Value::as_str).unwrap_or("");
        let multi = part.get("multi").and_then(Value::as_bool).unwrap_or(false);
        out.push_str("<p>");
        out.push_str(&escape(header));
        out.push_str("</p>\n<p>");
        out.push_str(&escape(body));
        out.push_str("</p>\n");
        if multi {
            out.push_str("<p class=\"dim\">select any</p>\n");
        }
        let input = if multi { "checkbox" } else { "radio" };
        if let Some(options) = part.get("options").and_then(Value::as_array) {
            for option in options {
                let label = option.get("label").and_then(Value::as_str).unwrap_or("");
                out.push_str("<label><input type=\"");
                out.push_str(input);
                out.push_str("\" name=\"q");
                out.push_str(&index.to_string());
                out.push_str("\" value=\"");
                out.push_str(&escape(label));
                out.push_str("\"> ");
                out.push_str(&escape(label));
                out.push_str("</label>\n");
                if let Some(description) = option
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    out.push_str("<p class=\"mono dim\">");
                    out.push_str(&escape(description));
                    out.push_str("</p>\n");
                }
                if let Some(preview) = option
                    .get("preview")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    out.push_str("<pre class=\"body\">");
                    out.push_str(&escape(preview));
                    out.push_str("</pre>\n");
                }
            }
        }
        out.push_str("<label>Other<input name=\"other");
        out.push_str(&index.to_string());
        out.push_str("\" maxlength=\"4000\"></label>\n");
    }
    out.push_str(
        "<label>notes<textarea name=\"notes\" maxlength=\"4000\"></textarea></label>\n<button class=\"go\" type=\"submit\">answer</button>\n</form>\n",
    );
    out
}

fn project_chip(project: &Option<String>) -> String {
    match project.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!("<span class=\"chip\">#{}</span>", escape(name)),
        None => String::new(),
    }
}

fn passes_row(fixer: &Option<FixerCount>) -> String {
    let Some(fixer) = fixer else {
        return String::new();
    };
    format!(
        "<dt>fixer</dt><dd class=\"mono\">{}</dd>",
        escape(&fixer_label(fixer.passes, fixer.cap))
    )
}

fn pr_row(url: &Option<String>) -> String {
    let Some(url) = url else {
        return String::new();
    };
    if !crate::state::https_url(url) {
        return String::new();
    }
    format!(
        "<dt>pr</dt><dd><a href=\"{url}\">{url}</a></dd>",
        url = escape(url)
    )
}

fn failures_row(failures: &[(String, String)]) -> String {
    titled_rows("failed", failures)
}

fn results_row(results: &[(String, String)]) -> String {
    titled_rows("result", results)
}

fn titled_rows(label: &str, rows: &[(String, String)]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut out = format!("<dt>{label}</dt>");
    for (title, reason) in rows {
        out.push_str("<dd class=\"mono\">");
        out.push_str(&escape(title));
        out.push_str(": ");
        out.push_str(&escape(reason));
        out.push_str("</dd>");
    }
    out
}

fn pr_link(url: &Option<String>) -> String {
    let Some(url) = url else {
        return String::new();
    };
    if !crate::state::https_url(url) {
        return String::new();
    }
    format!(
        "<a class=\"plan\" href=\"{url}\">pr</a>\n",
        url = escape(url)
    )
}

fn fixer_span(fixer: &Option<FixerCount>) -> String {
    let Some(fixer) = fixer else {
        return String::new();
    };
    format!(
        "<span class=\"mono dim\">{}</span>",
        escape(&fixer_label(fixer.passes, fixer.cap))
    )
}

fn thread_html(card: &CardView) -> String {
    if card.turns.is_empty() {
        return String::new();
    }
    let mut out = String::from("<ul class=\"thread\">\n");
    for turn in &card.turns {
        if turn.dim {
            out.push_str("  <li class=\"dim\">");
        } else {
            out.push_str("  <li>");
        }
        out.push_str("<span class=\"who\">");
        out.push_str(&escape(&turn.who));
        out.push_str("</span><p>");
        out.push_str(&escape(&turn.text));
        out.push_str("</p></li>\n");
    }
    out.push_str("</ul>\n");
    out
}

fn kind_row(kind: &str) -> String {
    if kind.is_empty() || kind == "code" {
        return String::new();
    }
    format!("<dt>kind</dt><dd class=\"mono\">{}</dd>", escape(kind))
}

fn link_row(url: &Option<String>) -> String {
    let Some(url) = url else {
        return String::new();
    };
    if !crate::state::https_url(url) {
        return String::new();
    }
    format!(
        "<dt>link</dt><dd><a href=\"{url}\">{url}</a></dd>",
        url = escape(url)
    )
}

fn file_note(card: &CardView) -> String {
    if card.state != "inbox" || card.summary.is_empty() {
        return String::new();
    }
    format!("<p class=\"dim\">{}</p>\n", escape(&card.summary))
}

fn reason_row(reason: &Option<String>) -> String {
    let Some(reason) = reason.as_deref().filter(|text| !text.is_empty()) else {
        return String::new();
    };
    format!("<dt>skipped</dt><dd>{}</dd>", escape(reason))
}

fn diff_block(diff: &Option<String>) -> String {
    let Some(diff) = diff else {
        return String::new();
    };
    format!("<pre class=\"body diff\">{}</pre>\n", escape(diff))
}

fn ops_forms(card: &CardView) -> String {
    if card.state != "awaiting_approval" {
        return String::new();
    }
    let mut out = String::new();
    if let Some(note) = &card.ops_note {
        out.push_str("<p class=\"mono dim\">");
        out.push_str(&escape(note));
        out.push_str("</p>\n");
    }
    if !card.needs.is_empty() {
        out.push_str("<div class=\"needs\">\n<p class=\"mono\">NEEDS YOU</p>\n");
        for step in &card.needs {
            out.push_str("<p class=\"needs-step\">");
            out.push_str(&escape(&step.label));
            out.push_str("</p>\n<p class=\"mono\">run: <code>");
            out.push_str(&escape(&step.command));
            out.push_str("</code></p>\n");
            if !step.check.is_empty() {
                out.push_str("<p class=\"mono dim\">check: <code>");
                out.push_str(&escape(&step.check));
                out.push_str("</code></p>\n");
            }
        }
        out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
        out.push_str(&escape(&card.id));
        out.push_str(
            "/retry-needs\">\n<button class=\"approve\" type=\"submit\">done, retry</button>\n</form>\n</div>\n",
        );
    }
    if card.ops_ready {
        out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
        out.push_str(&escape(&card.id));
        out.push_str(
            "/apply\">\n<button class=\"approve\" type=\"submit\">approve</button>\n</form>\n",
        );
    }
    out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
    out.push_str(&escape(&card.id));
    out.push_str(
        "/reject\">\n<label>reject<textarea name=\"text\" maxlength=\"4000\" required></textarea></label>\n<button type=\"submit\">reject</button>\n</form>\n",
    );
    out
}

fn messages_html(card: &CardView) -> String {
    let mut out = String::new();
    for message in &card.messages {
        out.push_str("<p class=\"mono dim\">");
        out.push_str(&escape(&message.recipient));
        out.push_str("</p>\n");
        if message.state == "draft" && card.teams_on {
            out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
            out.push_str(&escape(&card.id));
            out.push_str("/messages/");
            out.push_str(&escape(&message.id));
            out.push_str("/send\">\n<label>");
            out.push_str(&escape(&message.recipient));
            out.push_str("<textarea name=\"text\" maxlength=\"4000\" required>");
            out.push_str(&escape(&message.text));
            out.push_str("</textarea></label>\n<button type=\"submit\">send</button>\n</form>\n");
            out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
            out.push_str(&escape(&card.id));
            out.push_str("/messages/");
            out.push_str(&escape(&message.id));
            out.push_str("/discard\">\n<button type=\"submit\">discard</button>\n</form>\n");
        } else if message.state == "draft" {
            out.push_str("<p class=\"mono dim\">Teams sending is off.</p>\n<pre class=\"body\">");
            out.push_str(&escape(&message.text));
            out.push_str("</pre>\n");
        } else {
            let note = message
                .note
                .as_deref()
                .filter(|text| !text.is_empty())
                .unwrap_or(message.state.as_str());
            out.push_str("<p class=\"mono dim\">");
            out.push_str(&escape(note));
            out.push_str("</p>\n<pre class=\"body\">");
            out.push_str(&escape(&message.text));
            out.push_str("</pre>\n");
        }
    }
    if card.can_compose && card.teams_on {
        out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
        out.push_str(&escape(&card.id));
        out.push_str(
            "/message\">\n<label>new message<textarea name=\"text\" maxlength=\"4000\" required></textarea></label>\n<button type=\"submit\">send</button>\n</form>\n",
        );
    }
    out
}

fn drop_form(card: &CardView, error: Option<&str>) -> String {
    if !takes_comments(&card.state) {
        return String::new();
    }
    let Some(word) = card.drop_word.as_deref().filter(|word| !word.is_empty()) else {
        return String::new();
    };
    let mut out = format!(
        "<form class=\"act\" method=\"post\" action=\"/i/{}/drop\">\n<label>type {}<input name=\"confirm\" maxlength=\"32\" required></label>\n",
        escape(&card.id),
        escape(word),
    );
    if let Some(error) = error.map(str::trim).filter(|text| !text.is_empty()) {
        out.push_str("<p class=\"mono\">");
        out.push_str(&escape(error));
        out.push_str("</p>\n");
    }
    out.push_str("<button type=\"submit\">drop</button>\n</form>\n");
    out
}

/// Current plan, above the thread. Empty until a plan document is stored.
fn plan_block(card: &CardView) -> String {
    let Some(summary) = &card.plan_summary else {
        return String::new();
    };
    let mut out = String::from("<section class=\"plan\">\n<h2>plan</h2>\n");
    out.push_str("<pre class=\"body\">");
    out.push_str(&escape(summary));
    out.push_str("</pre>\n");
    out.push_str(&sections_html(&card.sections));
    out.push_str("<h2>open points</h2>\n<ul class=\"points\">\n");
    out.push_str(&points_html(&card.open_points));
    out.push_str("</ul>\n");
    if let Some(url) = &card.previous_plan_url {
        out.push_str("<p class=\"dim\">previous <a href=\"");
        out.push_str(&escape(link_path(url)));
        out.push_str("\">r");
        out.push_str(&(card.plan_rev - 1).to_string());
        out.push_str("</a></p>\n");
    }
    out.push_str("</section>\n");
    out
}

/// The work list, after the plan and before the thread. Empty until a plan exists.
fn jobs_block(card: &CardView) -> String {
    if card.plan_summary.is_none() {
        return String::new();
    }
    let mut out = String::from("<section class=\"work\">\n<h2>jobs</h2>\n<ul class=\"jobs\">\n");
    out.push_str(&jobs_html(&card.plan_jobs));
    out.push_str("</ul>\n</section>\n");
    out
}

/// The filed text, when there is no plan yet, sits in the same group as the comment.
fn talk_html(card: &CardView) -> String {
    let lead = body_lead(card);
    let ask = ask_html(&card.id, card.question.as_ref(), card.pane_wait.as_deref());
    let thread = thread_html(card);
    let reply = messages_html(card);
    let comment = comment_form(card);
    if lead.is_empty()
        && ask.is_empty()
        && thread.is_empty()
        && reply.is_empty()
        && comment.is_empty()
    {
        return String::new();
    }
    let mut out = String::from("<section class=\"talk\">\n");
    out.push_str(&lead);
    if !ask.is_empty() || !thread.is_empty() || !reply.is_empty() {
        out.push_str("<h2>thread</h2>\n");
    }
    out.push_str(&ask);
    out.push_str(&thread);
    out.push_str(&reply);
    out.push_str(&comment);
    out.push_str("</section>\n");
    out
}

/// The filed text sits above the thread only when there is nothing else to comment on.
fn body_lead(card: &CardView) -> String {
    if card.plan_summary.is_some() {
        String::new()
    } else {
        filed_body(card)
    }
}

fn body_rest(card: &CardView) -> String {
    if card.plan_summary.is_some() {
        filed_body(card)
    } else {
        String::new()
    }
}

fn filed_body(card: &CardView) -> String {
    format!("<pre class=\"body\">{}</pre>\n", escape(&card.body))
}

fn comment_form(card: &CardView) -> String {
    if !takes_comments(&card.state) {
        return String::new();
    }
    format!(
        "<form class=\"act\" method=\"post\" action=\"/i/{}/note\">\n<label>comment<textarea name=\"text\" maxlength=\"4000\" required></textarea></label>\n<button class=\"go\" type=\"submit\">comment</button>\n</form>\n",
        escape(&card.id)
    )
}

pub fn plan_page(plan: &PlanView) -> String {
    let doc = plan_doc(plan);
    let rev = plan.plan_rev.to_string();
    let previous = match &plan.previous_url {
        Some(url) => format!(
            "<a href=\"{}\">r{}</a>",
            escape(link_path(url)),
            plan.plan_rev - 1
        ),
        None => "none".to_string(),
    };
    fill(
        PLAN,
        &[
            ("tokens", TOKENS),
            ("title", &escape(&plan.title)),
            ("item_id", &escape(&plan.id)),
            ("state", &escape(&plan.state)),
            ("rev", &rev),
            ("summary", &escape(&plan.summary)),
            ("sections", &sections_html(&plan.sections)),
            ("points", &points_html(&plan.open_points)),
            ("jobs", &jobs_html(&plan.jobs)),
            ("previous", &previous),
            ("doc", &json_for_html(&doc)),
        ],
    )
}

#[derive(Debug, Clone)]
pub struct ReviewView {
    pub item_id: String,
    pub job_id: String,
    pub title: String,
    pub state: String,
    pub summary: String,
    pub rev: i64,
    pub updated_at: String,
    pub verdict: String,
    pub base: String,
    pub head: String,
    /// `git diff --stat` between `base` and `head`. Not the worker's copy.
    pub stat: String,
    /// Submitted `review_json`. Findings and residual risk stay in this object.
    pub stored: Value,
    /// The parent item's fixer count, only while that item is `merge_conflict`.
    pub fixer: Option<FixerCount>,
}

/// Current review document. Doctor re-renders this from `review_json` plus
/// the job's `base_sha`, `diff_ref`, and a daemon `git diff --stat`.
pub fn review_page(review: &ReviewView) -> String {
    let doc = review_doc_value(review);
    let mut findings = String::new();
    for line in finding_lines(&review.stored) {
        findings.push_str("    <li>");
        findings.push_str(&escape(&line));
        findings.push_str("</li>\n");
    }
    let residual = residual_text(&review.stored);
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:; script-src 'none'\">\n\
<title>{title}</title>\n<style>\n{tokens}\n</style>\n</head>\n<body>\n\
<header class=\"top\"><span class=\"brand\">keel</span><span class=\"mono id\">{item}</span>\
<span class=\"mono dim\">{job}</span><span class=\"chip\">{state}</span>{fixer}</header>\n\
<main><h1>{title}</h1><p class=\"chip\">{verdict}</p><pre class=\"body\">{summary}</pre>\
<h2>findings</h2>\n<ul class=\"points\">\n{findings}</ul>\n\
<h2>residual risk</h2>\n<pre class=\"body\">{residual}</pre>\n\
<p class=\"mono\">{base}..{head}</p><pre class=\"body\">{stat}</pre></main>\n\
<script type=\"application/json\" id=\"keel-doc\">{doc}</script>\n</body>\n</html>\n",
        title = escape(&review.title),
        tokens = TOKENS,
        item = escape(&review.item_id),
        job = escape(&review.job_id),
        state = escape(&review.state),
        verdict = escape(&review.verdict),
        summary = escape(&review.summary),
        findings = findings,
        residual = escape(&residual),
        fixer = fixer_span(&review.fixer),
        base = escape(&review.base),
        head = escape(&review.head),
        stat = escape(&review.stat),
        doc = json_for_html(&doc),
    )
}

fn review_doc_value(review: &ReviewView) -> Value {
    let mut doc = if review.stored.is_object() {
        review.stored.clone()
    } else {
        json!({})
    };
    let obj = doc.as_object_mut().expect("review doc is an object");
    obj.insert("keel".into(), json!(1));
    obj.insert("kind".into(), json!("review"));
    obj.insert("item_id".into(), json!(review.item_id));
    obj.insert("job_id".into(), json!(review.job_id));
    obj.insert("rev".into(), json!(review.rev));
    obj.insert("state".into(), json!(review.state));
    obj.insert("title".into(), json!(review.title));
    obj.insert("updated_at".into(), json!(review.updated_at));
    obj.insert("summary".into(), json!(review.summary));
    obj.entry("open_points").or_insert(json!([]));
    obj.entry("jobs").or_insert(json!([]));
    obj.insert(
        "diff".into(),
        json!({
            "base": review.base,
            "head": review.head,
            "stat": review.stat,
        }),
    );
    if review.verdict.is_empty() {
        obj.entry("verdict").or_insert(Value::Null);
    } else {
        obj.insert("verdict".into(), json!(review.verdict));
    }
    match review.fixer {
        Some(count) => {
            obj.insert("fixer_passes".into(), json!(count.passes));
            obj.insert("fixer_cap".into(), json!(count.cap));
        }
        None => {
            obj.insert("fixer_passes".into(), Value::Null);
            obj.insert("fixer_cap".into(), Value::Null);
        }
    }
    doc
}

/// Verdict and the note an implementer should read. Empty when the document
/// has no verdict.
pub(crate) fn review_feedback(json: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(json).ok()?;
    let verdict = value
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if verdict.is_empty() {
        return None;
    }
    let mut note = value
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    for line in finding_lines(&value) {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str("- ");
        note.push_str(&line);
    }
    let residual = residual_text(&value);
    let residual = residual.trim();
    if !residual.is_empty() {
        if !note.is_empty() {
            note.push_str("\n\n");
        }
        note.push_str("Residual: ");
        note.push_str(residual);
    }
    if note.chars().count() > 4000 {
        note = note.chars().take(4000).collect();
    }
    if note.trim().is_empty() {
        note = format!("review verdict is {verdict}");
    }
    Some((verdict, note))
}

/// A finding, or a residual risk that is not an explicit none, is still work.
pub(crate) fn review_has_risk(json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return false;
    };
    if !finding_lines(&value).is_empty() {
        return true;
    }
    let residual = residual_text(&value);
    let residual = residual.trim().trim_end_matches('.').trim();
    let folded = residual.to_ascii_lowercase();
    !matches!(
        folded.as_str(),
        "" | "none"
            | "none left"
            | "no residual risk"
            | "no residual risks"
            | "no risk"
            | "no risks"
            | "n/a"
            | "na"
            | "nothing"
    )
}

pub(crate) fn finding_lines(stored: &Value) -> Vec<String> {
    match stored.get("findings") {
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        Some(Value::Array(items)) => items.iter().filter_map(finding_text).collect(),
        _ => Vec::new(),
    }
}

fn finding_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        if !text.is_empty() {
            return Some(text.to_string());
        }
        return None;
    }
    for key in ["text", "summary", "body", "message"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    // Reviewers also write {severity, file, title, detail, fix}. Any other
    // object is kept whole, so a finding is never dropped.
    let field = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let head = match (field("title"), field("detail")) {
        (Some(title), Some(detail)) => format!("{title}: {detail}"),
        (Some(text), None) | (None, Some(text)) => text.to_string(),
        (None, None) => {
            let object = value.as_object()?;
            if object.is_empty() {
                return None;
            }
            return Some(value.to_string());
        }
    };
    let mut line = match field("severity") {
        Some(severity) => format!("[{severity}] {head}"),
        None => head,
    };
    if let Some(file) = field("file") {
        line.push_str(&format!(" ({file})"));
    }
    if let Some(fix) = field("fix") {
        line.push_str(&format!(" Fix: {fix}"));
    }
    Some(line)
}

pub(crate) fn residual_text(stored: &Value) -> String {
    for key in ["residual_risk", "residual"] {
        if let Some(text) = stored.get(key).and_then(Value::as_str) {
            return text.to_string();
        }
    }
    String::new()
}

pub fn queue_page(queue: &QueueView) -> String {
    let mut rows = String::new();
    for row in &queue.rows {
        rows.push_str("    <li><a href=\"");
        rows.push_str(&escape(link_path(&row.url)));
        rows.push_str("\"><span class=\"grow\">");
        rows.push_str(&escape(&row.title));
        rows.push_str("</span><span class=\"dim\">");
        rows.push_str(&escape(&row.summary));
        rows.push_str("</span></a></li>\n");
    }
    let items: Vec<Value> = queue
        .rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "title": row.title,
                "summary": row.summary,
                "url": row.url,
            })
        })
        .collect();
    let doc = json!({
        "keel": 1,
        "kind": "queue",
        "queue": queue.name,
        "items": items,
    });
    fill(
        QUEUE,
        &[
            ("tokens", TOKENS),
            ("heading", &escape(&queue.heading)),
            ("rows", &rows),
            ("doc", &json_for_html(&doc)),
        ],
    )
}

pub fn board_page(board: &BoardView) -> String {
    board_page_with(board, &InboxForm::fresh())
}

pub fn board_page_with(board: &BoardView, form: &InboxForm) -> String {
    let mut order: Vec<usize> = (0..board.items.len()).collect();
    order.sort_by(|&left, &right| {
        attention_rank(item_facts(&board.items[left]))
            .cmp(&attention_rank(item_facts(&board.items[right])))
            .then_with(|| {
                board.items[right]
                    .updated_at
                    .cmp(&board.items[left].updated_at)
            })
            .then(left.cmp(&right))
    });
    let mut rows = String::new();
    for index in order {
        rows.push_str(&board_item_html(&board.items[index]));
    }
    let items: Vec<Value> = board
        .items
        .iter()
        .map(|item| {
            let jobs: Vec<Value> = item
                .jobs
                .iter()
                .map(|job| {
                    json!({
                        "id": job.id,
                        "title": job.title,
                        "state": job.state,
                        "kind": job.kind,
                        "parent_id": job.parent_id,
                        "container": job.container,
                        "outcome": job.outcome,
                        "failure": job.failure,
                    })
                })
                .collect();
            json!({
                "id": item.id,
                "title": item.title,
                "state": item.state,
                "card_url": item.card_url,
                "plan_url": item.plan_url,
                "pr_url": item.pr_url,
                "latest": item.latest,
                "fixer_passes": item.fixer.map(|count| count.passes),
                "fixer_cap": item.fixer.map(|count| count.cap),
                "link": item.link,
                "reason": item.reason,
                "project": item.project,
                "jobs": jobs,
            })
        })
        .collect();
    let doc = json!({
        "keel": 1,
        "kind": "board",
        "columns": board.columns,
        "items": items,
    });
    fill(
        BOARD,
        &[
            ("tokens", TOKENS),
            ("policy", &live_policy_meta()),
            ("keep", &keep_tag()),
            ("compose", &inbox_form_html(form)),
            ("rows", &rows),
            ("doc", &json_for_html(&doc)),
        ],
    )
}

/// Browser links stay on the host that served the page. A tailnet URL must
/// not send the click to this machine's loopback address.
fn link_path(url: &str) -> &str {
    let Some(rest) = url.split_once("://").map(|(_, rest)| rest) else {
        return url;
    };
    match rest.find('/') {
        Some(index) => &rest[index..],
        None => url,
    }
}

fn inbox_form_html(form: &InboxForm) -> String {
    let mut out =
        String::from("<form class=\"compose\" method=\"post\" action=\"/board/inbox\">\n");
    if let Some(error) = &form.error {
        out.push_str("<p class=\"err\">");
        out.push_str(&escape(error));
        out.push_str("</p>\n");
    }
    out.push_str(
        "<textarea name=\"text\" maxlength=\"32768\" required placeholder=\"what should change\">",
    );
    out.push_str(&escape(&form.text));
    out.push_str("</textarea>\n<p class=\"note\">A short run fills the repo and branch, then planning starts. No matching repo stays here.</p>\n<button class=\"go\" type=\"submit\">add</button>\n</form>\n");
    out
}

/// The four facts the board page and the TUI both have. The rank is not reimplemented.
pub(crate) struct RankFacts<'a> {
    pub state: &'a str,
    pub has_question: bool,
    pub has_pane_wait: bool,
    pub job_waiting_accept: bool,
}

fn item_facts(item: &BoardItemView) -> RankFacts<'_> {
    RankFacts {
        state: &item.state,
        has_question: item.question.is_some(),
        has_pane_wait: item.pane_wait.is_some(),
        job_waiting_accept: item.jobs.iter().any(|job| job.accept_path.is_some()),
    }
}

/// Lower comes first. Waiting on a person outranks a card that is only moving.
/// Finished and dropped rows stay at the bottom. The exact state is not a column.
pub(crate) fn attention_rank(facts: RankFacts<'_>) -> u8 {
    if facts.state == "merge_conflict" {
        return 0;
    }
    if facts.has_question || facts.has_pane_wait {
        return 1;
    }
    if facts.state == "awaiting_plan_review" {
        return 2;
    }
    if facts.state == "awaiting_approval" {
        return 3;
    }
    if facts.job_waiting_accept {
        return 4;
    }
    if facts.state == "pr_closed" {
        return 4;
    }
    if landed(&facts.state) || facts.state == "done" {
        return 6;
    }
    if facts.state == "dropped" {
        return 7;
    }
    5
}

fn row_class(item: &BoardItemView) -> &'static str {
    if item.state == "merge_conflict" {
        "card bad"
    } else if finished(&item.state) && item.state != "pr_closed" {
        "card dim"
    } else if attention_rank(item_facts(item)) < 5 {
        "card wait"
    } else {
        "card"
    }
}

/// `merged` is the local merge. The other three say what GitHub did with the
/// pull request afterwards. They exist only in the views, not in the database.
pub(crate) fn landed(state: &str) -> bool {
    matches!(state, "merged" | "pr_open" | "remote_merged" | "pr_closed")
}

/// No more work on the card: landed, dropped, or done.
pub(crate) fn finished(state: &str) -> bool {
    landed(state) || state == "dropped" || state == "done"
}

/// A person can still comment on or drop the card. A closed pull request
/// leaves the card on the board, so it stays open to both.
pub(crate) fn takes_comments(state: &str) -> bool {
    !finished(state) || state == "pr_closed"
}

/// One word for where the card is. Dropped has no stop. The exact state stays beside it.
pub(crate) fn stop_name(state: &str) -> Option<&'static str> {
    match state {
        "inbox" => Some("inbox"),
        "planning" | "awaiting_plan_review" | "revision_requested" | "revising" => Some("plan"),
        "awaiting_implementation" | "implementing" => Some("build"),
        "awaiting_merge" | "merge_conflict" | "merged" | "preparing" | "awaiting_approval"
        | "applying" => Some("merge"),
        "pr_open" | "pr_closed" => Some("pr"),
        "done" | "remote_merged" => Some("done"),
        _ => None,
    }
}

fn stop_html(item: &BoardItemView) -> String {
    let Some(name) = stop_name(&item.state) else {
        return String::new();
    };
    format!("<p class=\"stop\">{name}</p>\n")
}

fn board_item_html(item: &BoardItemView) -> String {
    let mut out = String::new();
    out.push_str("<article class=\"");
    out.push_str(row_class(item));
    out.push_str("\" data-state=\"");
    out.push_str(&escape(&item.state));
    out.push_str("\">\n<h3><a href=\"");
    out.push_str(&escape(link_path(&item.card_url)));
    out.push_str("\">");
    out.push_str(&escape(&item.title));
    out.push_str("</a>");
    if let Some(name) = item.project.as_deref().filter(|name| !name.is_empty()) {
        out.push_str(" <span class=\"tag\">#");
        out.push_str(&escape(name));
        out.push_str("</span>");
    }
    out.push_str("</h3>\n<p class=\"state\">");
    out.push_str(&escape(&item.state));
    out.push_str("</p>\n");
    out.push_str(&stop_html(item));
    out.push_str(&ask_html(
        &item.id,
        item.question.as_ref(),
        item.pane_wait.as_deref(),
    ));
    if let Some(note) = &item.note {
        out.push_str("<p class=\"mono dim\">");
        out.push_str(&escape(note));
        out.push_str("</p>\n");
    }
    // The current plan is on the card. The title already opens that page.
    out.push_str(&pr_link(&item.pr_url));
    if matches!(item.state.as_str(), "merged" | "pr_open")
        && item.pr_url.as_deref().is_some_and(crate::state::https_url)
    {
        out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
        out.push_str(&escape(&item.id));
        out.push_str(
            "/resolve-pr\">\n<button type=\"submit\">resolve conflicts</button>\n</form>\n",
        );
    }
    // Approve stays visible. The thread and the next remark are on the card.
    if item.state == "awaiting_plan_review" {
        out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
        out.push_str(&escape(&item.id));
        out.push_str(
            "/approve\">\n<button class=\"approve\" type=\"submit\">approve</button>\n</form>\n",
        );
    }
    if let Some(fixer) = &item.fixer {
        out.push_str("<p class=\"mono dim passes\">");
        out.push_str(&escape(&fixer_label(fixer.passes, fixer.cap)));
        out.push_str("</p>\n");
    }
    if let Some(link) = item
        .link
        .as_deref()
        .filter(|url| crate::state::https_url(url))
    {
        out.push_str("<a class=\"plan\" href=\"");
        out.push_str(&escape(link));
        out.push_str("\">message</a>\n");
    }
    if let Some(reason) = &item.reason {
        out.push_str("<p class=\"mono dim\">skipped: ");
        out.push_str(&escape(reason));
        out.push_str("</p>\n");
    }
    if item.state == "awaiting_approval" {
        if let Some(diff) = &item.diff {
            let shown: String = diff.chars().take(1500).collect();
            out.push_str("<pre class=\"diff\">");
            out.push_str(&escape(&shown));
            out.push_str("</pre>\n");
        }
        if let Some(note) = &item.ops_note {
            out.push_str("<p class=\"mono dim\">");
            out.push_str(&escape(note));
            out.push_str("</p>\n");
        }
        if !item.needs.is_empty() {
            out.push_str("<p class=\"mono\">NEEDS YOU: ");
            out.push_str(&escape(&item.needs[0].label));
            out.push_str("</p>\n<p class=\"mono\">run: <code>");
            out.push_str(&escape(&item.needs[0].command));
            out.push_str("</code></p>\n");
            if item.needs.len() > 1 {
                out.push_str(&format!(
                    "<p class=\"mono dim\">{} more steps on the card</p>\n",
                    item.needs.len() - 1
                ));
            }
            out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
            out.push_str(&escape(&item.id));
            out.push_str(
                "/retry-needs\">\n<button class=\"approve\" type=\"submit\">done, retry</button>\n</form>\n",
            );
        }
        if item.ops_ready {
            out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
            out.push_str(&escape(&item.id));
            out.push_str(
                "/apply\">\n<button class=\"approve\" type=\"submit\">approve</button>\n</form>\n",
            );
        }
        out.push_str("<form class=\"act\" method=\"post\" action=\"/i/");
        out.push_str(&escape(&item.id));
        out.push_str(
            "/reject\">\n<label>reject<textarea name=\"text\" maxlength=\"4000\" required></textarea></label>\n<button type=\"submit\">reject</button>\n</form>\n",
        );
    }
    // A job with an accept button is waiting on a person. It stays visible
    // when the rest of the card is folded.
    let (waiting, folded): (Vec<_>, Vec<_>) =
        item.jobs.iter().partition(|job| job.accept_path.is_some());
    out.push_str(&jobs_list(&waiting));
    let mut more = String::new();
    more.push_str(&jobs_list(&folded));
    if let Some(text) = &item.latest {
        more.push_str("<a class=\"latest\" href=\"");
        more.push_str(&escape(link_path(&item.card_url)));
        more.push_str("\">");
        more.push_str(&escape(text));
        more.push_str("</a>\n");
    }
    if let Some(path) = &item.integrate_worktree {
        more.push_str("<p class=\"mono dim worktree\">");
        more.push_str(&escape(path));
        more.push_str("</p>\n");
    }
    if !more.is_empty() {
        let summary = disclosure_summary(
            folded.len(),
            item.latest.is_some(),
            item.integrate_worktree.is_some(),
        );
        out.push_str("<details class=\"more\">\n<summary>");
        out.push_str(&escape(&summary));
        out.push_str("</summary>\n");
        out.push_str(&more);
        out.push_str("</details>\n");
    }
    out.push_str("</article>\n");
    out
}

fn disclosure_summary(jobs: usize, has_note: bool, has_worktree: bool) -> String {
    if jobs == 1 {
        return "1 job".to_string();
    }
    if jobs > 1 {
        return format!("{jobs} jobs");
    }
    match (has_note, has_worktree) {
        (true, true) => "note and worktree".to_string(),
        (true, false) => "note".to_string(),
        (false, true) => "worktree".to_string(),
        (false, false) => String::new(),
    }
}

fn jobs_list(jobs: &[&BoardJobView]) -> String {
    if jobs.is_empty() {
        return String::new();
    }
    let mut out = String::from("<ul class=\"jobs\">\n");
    for job in jobs {
        out.push_str(&board_job_html(job));
    }
    out.push_str("</ul>\n");
    out
}

fn board_job_html(job: &BoardJobView) -> String {
    let mut class = String::new();
    if job.container {
        class.push_str("label");
    }
    if job.parent_id.is_some() {
        if !class.is_empty() {
            class.push(' ');
        }
        class.push_str("sub");
    }
    if job.state == "cancelled" {
        if !class.is_empty() {
            class.push(' ');
        }
        class.push_str("cancelled");
    }
    let mut out = String::new();
    if class.is_empty() {
        out.push_str("    <li>");
    } else {
        out.push_str("    <li class=\"");
        out.push_str(&class);
        out.push_str("\">");
    }
    // A container is a grouping label. Its own state is not an implementing chip.
    if job.container {
        out.push_str("<span class=\"role\">group</span>");
    } else {
        if job.kind == "findings" || job.kind == "manual" {
            out.push_str("<span class=\"chip\">");
            out.push_str(&escape(&job.kind));
            out.push_str("</span>");
        }
        out.push_str("<span class=\"chip\">");
        out.push_str(&escape(&job.state));
        out.push_str("</span>");
    }
    out.push_str("<span class=\"grow\">");
    out.push_str(&escape(&job.title));
    if let Some(outcome) = &job.outcome {
        out.push_str("<span class=\"mono dim\">");
        out.push_str(&escape(outcome));
        out.push_str("</span>");
    }
    if let Some(reason) = &job.failure {
        out.push_str("<span class=\"mono dim failure\">");
        out.push_str(&escape(reason));
        out.push_str("</span>");
    }
    if let Some(url) = &job.review_url {
        out.push_str(" <a class=\"review\" href=\"");
        out.push_str(&escape(link_path(url)));
        out.push_str("\">review</a>");
    }
    out.push_str("</span>");
    if job.fix_path.is_some() || job.accept_path.is_some() || job.return_path.is_some() {
        out.push_str("<div class=\"acts\">");
        if let Some(path) = &job.fix_path {
            out.push_str("<form class=\"act\" method=\"post\" action=\"");
            out.push_str(&escape(path));
            out.push_str("\"><button class=\"fix\" type=\"submit\">fix</button></form>");
        }
        if let Some(path) = &job.accept_path {
            let word = if job.return_path.is_some() {
                "accept"
            } else {
                "approve"
            };
            out.push_str("<form class=\"act\" method=\"post\" action=\"");
            out.push_str(&escape(path));
            out.push_str("\"><button class=\"approve\" type=\"submit\">");
            out.push_str(word);
            out.push_str("</button></form>");
        }
        if let Some(path) = &job.return_path {
            out.push_str("<form class=\"act\" method=\"post\" action=\"");
            out.push_str(&escape(path));
            out.push_str(
                "\"><input name=\"text\" maxlength=\"4000\" required><button class=\"fix\" type=\"submit\">send back</button></form>",
            );
        }
        out.push_str("</div>");
    }
    out.push_str("</li>\n");
    out
}

fn plan_doc(plan: &PlanView) -> Value {
    let points: Vec<Value> = plan
        .open_points
        .iter()
        .map(|point| {
            json!({
                "id": point.id,
                "text": point.text,
                "status": point.status,
            })
        })
        .collect();
    json!({
        "keel": 1,
        "kind": "plan",
        "item_id": plan.id,
        "job_id": Value::Null,
        "rev": plan.plan_rev,
        "state": plan.state,
        "title": plan.title,
        "updated_at": plan.updated_at,
        "summary": plan.summary,
        "open_points": points,
        "jobs": jobs_json(&plan.jobs),
        "diff": Value::Null,
        "verdict": Value::Null,
    })
}

fn jobs_json(jobs: &[PlanJobView]) -> Vec<Value> {
    jobs.iter()
        .map(|job| {
            json!({
                "id": job.id,
                "parent_id": job.parent_id,
                "title": job.title,
                "acceptance": job.acceptance,
                "kind": job.kind,
            })
        })
        .collect()
}

fn sections_html(sections: &[PlanSection]) -> String {
    let mut out = String::new();
    for section in sections {
        out.push_str("  <section><h2>");
        out.push_str(&escape(&section.heading));
        out.push_str("</h2><pre class=\"body\">");
        out.push_str(&escape(&section.body));
        out.push_str("</pre></section>\n");
    }
    out
}

fn points_html(points: &[PointView]) -> String {
    let mut out = String::new();
    for point in points {
        out.push_str("    <li><span class=\"mono dim\">");
        out.push_str(&escape(&point.id));
        out.push_str("</span><span class=\"chip\">");
        out.push_str(&escape(&point.status));
        out.push_str("</span><span class=\"grow\">");
        out.push_str(&escape(&point.text));
        out.push_str("</span></li>\n");
    }
    out
}

fn jobs_html(jobs: &[PlanJobView]) -> String {
    let mut out = String::new();
    for job in jobs {
        // A set parent is a leaf under a container, before or after rows exist.
        if job.parent_id.is_some() {
            out.push_str("    <li class=\"sub\">");
        } else {
            out.push_str("    <li>");
        }
        if let Some(id) = &job.id {
            out.push_str("<span class=\"mono dim\">");
            out.push_str(&escape(id));
            out.push_str("</span>");
        }
        if job.container {
            out.push_str("<span class=\"chip\">container</span>");
        } else if !job.kind.is_empty() {
            out.push_str("<span class=\"chip\">");
            out.push_str(&escape(&job.kind));
            out.push_str("</span>");
        }
        out.push_str("<span class=\"grow\">");
        out.push_str(&escape(&job.title));
        out.push_str("</span><span class=\"dim\">");
        out.push_str(&escape(&job.acceptance));
        out.push_str("</span></li>\n");
    }
    out
}

fn card_doc(card: &CardView) -> Value {
    let points: Vec<Value> = card
        .open_points
        .iter()
        .map(|point| {
            json!({
                "id": point.id,
                "text": point.text,
                "status": point.status,
            })
        })
        .collect();
    json!({
        "keel": 1,
        "kind": "card",
        "item_id": card.id,
        "job_id": Value::Null,
        "rev": card.plan_rev,
        "state": card.state,
        "title": card.title,
        "updated_at": card.updated_at,
        "summary": card.plan_summary.as_deref().unwrap_or(&card.summary),
        "open_points": points,
        "jobs": jobs_json(&card.plan_jobs),
        "verdict": Value::Null,
        "fixer_passes": card.fixer.map(|count| count.passes),
        "fixer_cap": card.fixer.map(|count| count.cap),
        "pr_url": card.pr_url,
        "item_kind": card.kind,
        "link": card.link,
        "drop_reason": card.drop_reason,
        "project": card.project,
        "question": card.question,
        "diff": card.diff,
        "failures": card.failures.iter().map(|(title, reason)| json!({
            "title": title,
            "reason": reason,
        })).collect::<Vec<_>>(),
    })
}

/// Header policy. A document that embeds the keep-place script is allowed to
/// run that exact source. Every other document stays closed.
pub(crate) fn csp_header(body: &str) -> String {
    if body.contains(KEEP_PLACE) {
        live_csp()
    } else {
        "default-src 'none'; style-src 'unsafe-inline'; img-src data:; script-src 'none'".into()
    }
}

fn live_policy_meta() -> String {
    format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">",
        live_csp()
    )
}

fn live_csp() -> String {
    format!(
        "default-src 'none'; style-src 'unsafe-inline'; img-src data:; manifest-src 'self'; script-src 'sha256-{}'",
        sha256_b64(KEEP_PLACE.as_bytes())
    )
}

fn keep_tag() -> String {
    format!("<script>{KEEP_PLACE}</script>\n")
}

fn sha256_b64(data: &[u8]) -> String {
    b64(&sha256(data))
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h = [
        0x6a09e667_u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).saturating_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0_u32; 64];
        for i in 0..16 {
            let mut word = [0_u8; 4];
            word.copy_from_slice(&chunk[i * 4..i * 4 + 4]);
            w[i] = u32::from_be_bytes(word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0_u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn b64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | bytes[i + 2] as u32;
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 6) & 63) as usize] as char);
        out.push(ALPHABET[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem > 0 {
        let mut n = (bytes[i] as u32) << 16;
        if rem == 2 {
            n |= (bytes[i + 1] as u32) << 8;
        }
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        if rem == 2 {
            out.push(ALPHABET[((n >> 6) & 63) as usize] as char);
            out.push('=');
        } else {
            out.push('=');
            out.push('=');
        }
    }
    out
}

/// One pass. A value that itself contains `{{` is not expanded again.
fn fill(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 1024);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = &after[..end];
        if let Some((_, value)) = pairs.iter().find(|(name, _)| *name == key) {
            out.push_str(value);
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// `<` inside the JSON block would close the script element. The escape stays valid JSON.
fn json_for_html(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c")
}

pub fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_titled_finding_counts_as_risk_and_keeps_its_fix() {
        let review = serde_json::json!({
            "verdict": "request_changes",
            "summary": "one change",
            "findings": [{"severity": "medium", "file": "pom.xml", "title": "Version moves", "detail": "bc 1.70", "fix": "pin it"}],
            "residual_risk": "none"
        })
        .to_string();
        assert!(review_has_risk(&review));
        let (_, note) = review_feedback(&review).unwrap();
        assert!(note.contains("[medium] Version moves: bc 1.70 (pom.xml) Fix: pin it"), "{note}");
        let odd = serde_json::json!({"findings": [{"where": "a.rs"}], "residual_risk": "none"}).to_string();
        assert!(review_has_risk(&odd));
    }

    use super::*;

    fn sample_card() -> CardView {
        CardView {
            id: "k_abc".into(),
            title: "Pin <walk>".into(),
            body: "</script><script>alert(1)</script> & \"x\"".into(),
            source: "cli".into(),
            repo: None,
            target_branch: None,
            state: "inbox".into(),
            summary: "".into(),
            plan_rev: 0,
            created_at: "2026-11-25T00:00:00Z".into(),
            updated_at: "2026-11-25T00:00:00Z".into(),
            open_points: vec![],
            turns: vec![
                DiscussionTurn {
                    who: "you".into(),
                    text: "keep the <wire>".into(),
                    dim: true,
                },
                DiscussionTurn {
                    who: "revise".into(),
                    text: "Ship it".into(),
                    dim: false,
                },
            ],
            fixer: None,
            pr_url: None,
            failures: vec![("Leaf".into(), "herdr <agent> failed".into())],
            results: vec![],
            kind: "code".into(),
            diff: None,
            ops_ready: true,
            ops_note: None,
            needs: Vec::new(),
            link: None,
            drop_reason: None,
            messages: Vec::new(),
            teams_on: false,
            can_compose: false,
            project: Some("plant".into()),
            question: None,
            pane_wait: None,
            drop_word: Some("drop".into()),
            plan_summary: None,
            sections: vec![],
            plan_jobs: vec![],
            previous_plan_url: None,
        }
    }

    #[test]
    fn a_dry_run_that_is_not_ready_has_reject_and_no_approve() {
        let mut card = sample_card();
        card.state = "awaiting_approval".into();
        card.ops_ready = false;
        card.ops_note = Some("not ready: prod <change>".into());
        card.diff = Some("NOT READY".into());
        let html = card_page(&card);
        assert!(!html.contains("action=\"/i/k_abc/apply\""));
        assert!(html.contains("action=\"/i/k_abc/reject\""));
        assert!(html.contains("not ready: prod &lt;change&gt;"));
        assert!(!html.contains("prod <change>"));
    }

    #[test]
    fn a_reply_preview_sends_once_and_hides_the_button_when_notify_is_off() {
        let mut card = sample_card();
        card.teams_on = true;
        card.can_compose = true;
        card.messages = vec![MessageView {
            id: "m_one".into(),
            recipient: "Yuki · chat".into(),
            text: "Opened <https://github.com/example/repo/pull/9>".into(),
            state: "draft".into(),
            note: None,
        }];
        let html = card_page(&card);
        assert!(html.contains("action=\"/i/k_abc/messages/m_one/send\""));
        assert!(html.contains("action=\"/i/k_abc/messages/m_one/discard\""));
        assert!(html.contains("action=\"/i/k_abc/message\""));
        assert!(html.contains(">send</button>"));
        assert!(html.contains(">discard</button>"));
        assert!(html.contains("Opened &lt;https://github.com/example/repo/pull/9&gt;"));
        assert!(!html.contains("Opened <https://"));

        card.teams_on = false;
        let html = card_page(&card);
        assert!(html.contains("Teams sending is off."));
        assert!(!html.contains("action=\"/i/k_abc/messages/m_one/send\""));
        assert!(!html.contains("action=\"/i/k_abc/message\""));

        card.messages[0].state = "queued".into();
        card.messages[0].text = "🤖 Opened <url>".into();
        card.messages[0].note = Some("queued".into());
        card.teams_on = true;
        let html = card_page(&card);
        assert!(html.contains("queued"));
        assert!(html.contains("🤖 Opened &lt;url&gt;"));
        assert!(!html.contains("action=\"/i/k_abc/messages/m_one/send\""));
    }

    #[test]
    fn card_escapes_text_and_embeds_keel_doc() {
        let html = card_page(&sample_card());
        assert!(html.contains("--bg: #0B0D10"));
        assert!(html.contains("color-scheme: dark"));
        assert!(!html.contains("fonts.googleapis.com"));
        assert_keep_place(&html);
        assert!(html.contains("action=\"/i/k_abc/note\""));
        assert!(html.contains(">comment</button>"));
        assert!(html.contains("action=\"/i/k_abc/drop\""));
        assert!(html.contains(">type drop<"));
        let mut held = sample_card();
        held.drop_word = Some("drop force".into());
        assert!(card_page(&held).contains(">type drop force<"));
        let mut finished = sample_card();
        finished.state = "dropped".into();
        finished.drop_word = Some("drop".into());
        assert!(!card_page(&finished).contains("action=\"/i/k_abc/drop\""));
        let mut closed = sample_card();
        closed.state = "pr_closed".into();
        closed.drop_word = Some("drop".into());
        let closed = card_page(&closed);
        assert!(closed.contains("action=\"/i/k_abc/drop\""));
        assert!(closed.contains("action=\"/i/k_abc/note\""));
        assert!(html.contains("keep the &lt;wire&gt;"));
        assert!(html.contains("Leaf: herdr &lt;agent&gt; failed"));
        assert!(!html.contains("herdr <agent>"));
        assert!(html.contains("<span class=\"who\">revise</span>"));
        assert!(html.contains("Ship it"));
        assert!(html.contains("class=\"dim\""));
        assert!(html.contains("Pin &lt;walk&gt;"));
        assert!(html.contains("&lt;/script&gt;"));
        let body_at = html.find("&lt;/script&gt;").unwrap();
        let thread_at = html.find("<ul class=\"thread\">").unwrap();
        assert!(
            body_at < thread_at,
            "without a plan the filed text stays above the thread"
        );
        assert!(!html.contains("<h2>jobs</h2>"));
        assert!(html.contains("unset"));
        assert!(html.contains("action=\"/i/k_abc/repo\""));
        assert!(html.contains(">set repo</button>"));
        let mut placed = sample_card();
        placed.repo = Some("/tmp/repo".into());
        placed.target_branch = Some("feat/named".into());
        let placed_html = card_page(&placed);
        assert!(placed_html.contains("/tmp/repo / feat/named"));
        assert!(!placed_html.contains("action=\"/i/k_abc/repo\""));
        assert!(!html.contains("</script><script>"));
        let doc = doc_json(&html);
        assert_eq!(doc["keel"], 1);
        assert_eq!(doc["kind"], "card");
        assert_eq!(doc["item_id"], "k_abc");
        assert!(doc["job_id"].is_null());
        assert_eq!(doc["jobs"], json!([]));
        assert!(doc["diff"].is_null());
        assert!(doc["verdict"].is_null());
        assert_eq!(doc["title"], "Pin <walk>");
        assert_eq!(doc["project"], "plant");
        assert!(html.contains("<span class=\"chip\">#plant</span>"));
        assert_eq!(doc["failures"][0]["reason"], "herdr <agent> failed");
        assert!(doc["body"].is_null());
        assert!(doc["question"].is_null());
    }

    #[test]
    fn a_question_form_hides_the_pane_text() {
        let mut card = sample_card();
        card.pane_wait = Some("session waiting in pane w:p1\nAsk <now>".into());
        let waiting = card_page(&card);
        assert!(waiting.contains("session waiting in pane w:p1"));
        assert!(waiting.contains("Ask &lt;now&gt;"));
        assert!(!waiting.contains("action=\"/i/k_abc/answer\""));
        card.question = Some(serde_json::json!({
            "questions": [{
                "question": "Which <lib>?",
                "header": "Library",
                "multi": false,
                "options": [{"label": "React", "description": "ui", "preview": "<App>"}]
            }]
        }));
        let html = card_page(&card);
        assert!(html.contains("action=\"/i/k_abc/answer\""));
        assert!(html.contains("Which &lt;lib&gt;?"));
        assert!(html.contains("value=\"React\""));
        assert!(html.contains("&lt;App&gt;"));
        assert!(!html.contains("session waiting in pane"));
        assert!(!html.contains("<App>"));
        let doc = serde_json::from_str::<serde_json::Value>(
            html.split("id=\"keel-doc\">")
                .nth(1)
                .unwrap()
                .split("</script>")
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(doc["question"]["questions"][0]["header"], "Library");
    }

    #[test]
    fn the_card_puts_the_current_plan_above_the_comment() {
        let mut card = sample_card();
        card.plan_rev = 2;
        card.summary = "column summary".into();
        card.plan_summary = Some("One <plan>".into());
        card.body = "filed body".into();
        card.sections = vec![PlanSection {
            heading: "Scope <a>".into(),
            body: "no twin".into(),
        }];
        card.open_points = vec![PointView {
            id: "p1".into(),
            text: "still open".into(),
            status: "open".into(),
        }];
        card.plan_jobs = vec![PlanJobView {
            id: Some("j1".into()),
            parent_id: None,
            title: "Walk".into(),
            acceptance: "listed".into(),
            kind: "code".into(),
            container: false,
        }];
        card.previous_plan_url = Some("http://127.0.0.1:7431/i/k_abc/plan/r/1".into());
        let html = card_page(&card);
        let details = html.find("<h2>details</h2>").unwrap();
        let plan = html.find("One &lt;plan&gt;").unwrap();
        let section = html.find("Scope &lt;a&gt;").unwrap();
        let points = html.find("<h2>open points</h2>").unwrap();
        let jobs = html.find("<h2>jobs</h2>").unwrap();
        let thread = html.find("<ul class=\"thread\">").unwrap();
        let comment = html.find("action=\"/i/k_abc/note\"").unwrap();
        let filed = html.find("<pre class=\"body\">filed body</pre>").unwrap();
        assert!(details < plan && plan < section && section < points && points < jobs);
        assert!(jobs < thread && thread < comment && comment < filed);
        assert!(html.contains("href=\"/i/k_abc/plan/r/1\""));
        assert!(!html.contains("href=\"/i/k_abc/plan\""));
        let doc = doc_json(&html);
        assert_eq!(doc["summary"], "One <plan>");
        assert_eq!(doc["jobs"][0]["title"], "Walk");
        assert_eq!(doc["jobs"][0]["id"], "j1");
    }

    #[test]
    fn queue_rows_are_links_without_controls() {
        let html = queue_page(&QueueView {
            heading: "awaiting plan review".into(),
            name: "plan-review".into(),
            rows: vec![QueueLink {
                id: "k_abc".into(),
                title: "A <b>".into(),
                summary: "sum".into(),
                url: "http://127.0.0.1:7431/i/k_abc/plan".into(),
                item_id: None,
            }],
        });
        assert!(!html.to_ascii_lowercase().contains("<button"));
        assert!(!html.to_ascii_lowercase().contains("<form"));
        assert!(html.contains("script-src 'none'"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("awaiting plan review"));
        assert!(html.contains("A &lt;b&gt;"));
        assert!(html.contains("href=\"/i/k_abc/plan\""));
        assert!(html.contains("http://127.0.0.1:7431/i/k_abc/plan"));
        let doc = doc_json(&html);
        assert_eq!(doc["kind"], "queue");
        assert_eq!(doc["items"][0]["title"], "A <b>");
        assert_eq!(doc["items"][0]["summary"], "sum");
    }

    #[test]
    fn plan_jobs_chip_a_container_and_indent_its_leaves() {
        let html = plan_page(&PlanView {
            id: "k_abc".into(),
            title: "Nested".into(),
            state: "awaiting_plan_review".into(),
            summary: "s".into(),
            plan_rev: 2,
            updated_at: "2026-11-25T00:00:00Z".into(),
            previous_url: Some("http://127.0.0.1:7431/i/k_abc/plan/r/1".into()),
            open_points: vec![],
            sections: vec![],
            jobs: vec![
                PlanJobView {
                    id: None,
                    parent_id: None,
                    title: "box".into(),
                    acceptance: "hold".into(),
                    kind: "code".into(),
                    container: true,
                },
                PlanJobView {
                    id: None,
                    parent_id: Some("box".into()),
                    title: "leaf".into(),
                    acceptance: "done".into(),
                    kind: "findings".into(),
                    container: false,
                },
            ],
        });
        assert!(html.contains("<span class=\"chip\">container</span>"));
        assert!(html.contains("<span class=\"chip\">findings</span>"));
        assert!(html.contains("<li class=\"sub\">"));
        assert!(html.contains("padding-left: 1.25rem"));
        assert!(html.contains("flex-direction: column"));
        assert!(html.contains("href=\"/i/k_abc/plan/r/1\""));
        assert!(!html.contains("href=\"http://127.0.0.1:7431/i/k_abc/plan/r/1\""));
        assert!(html.contains("script-src 'none'"));
        assert!(!html.contains("<script>"));
        assert!(csp_header(&html).contains("script-src 'none'"));
        let doc = doc_json(&html);
        assert_eq!(doc["jobs"][1]["parent_id"], "box");
        assert!(doc["jobs"][0]["parent_id"].is_null());
    }

    #[test]
    fn the_inbox_column_files_from_the_page() {
        let html = board_page(&BoardView {
            columns: vec!["inbox".into(), "planning".into()],
            items: vec![],
        });
        let form_at = html.find("action=\"/board/inbox\"").unwrap();
        assert!(
            form_at < html.find("<div class=\"board\">").unwrap(),
            "{html}"
        );
        assert!(!html.contains("data-state="), "{html}");
        assert!(!html.contains("class=\"col"), "{html}");
        assert_eq!(html.matches("action=\"/board/inbox\"").count(), 1, "{html}");
        assert!(html.contains("name=\"text\""), "{html}");
        assert!(
            html.contains("placeholder=\"what should change\""),
            "{html}"
        );
        assert!(html.contains("No matching repo stays here."), "{html}");
        assert!(!html.contains("name=\"title\""), "{html}");
        assert!(!html.contains("<summary>details</summary>"), "{html}");
        assert!(!html.contains("default (grok)"), "{html}");

        let bad = board_page_with(
            &BoardView {
                columns: vec!["inbox".into()],
                items: vec![],
            },
            &InboxForm {
                error: Some("text is empty".into()),
                text: "see <b>".into(),
            },
        );
        assert!(bad.contains("text is empty"), "{bad}");
        assert!(bad.contains("see &lt;b&gt;"), "{bad}");
        assert!(!bad.contains("<details"), "{bad}");
    }

    #[test]
    fn awaiting_merge_shows_why_it_is_waiting() {
        let html = board_page(&BoardView {
            columns: vec!["awaiting_merge".into()],
            items: vec![BoardItemView {
                id: "k_wait".into(),
                title: "Wait".into(),
                state: "awaiting_merge".into(),
                updated_at: "2026-11-25T00:00:00Z".into(),
                card_url: "http://127.0.0.1:7431/i/k_wait/card".into(),
                plan_url: None,
                pr_url: None,
                jobs: vec![],
                latest: None,
                integrate_worktree: None,
                fixer: None,
                diff: None,
                ops_ready: true,
                ops_note: None,
                needs: Vec::new(),
                link: None,
                reason: None,
                note: Some("target branch feat is checked out at /tmp/held <x>".into()),
                project: None,
                question: None,
                pane_wait: None,
            }],
        });
        assert!(
            html.contains("target branch feat is checked out at /tmp/held &lt;x&gt;"),
            "{html}"
        );
        assert!(!html.contains("/tmp/held <x>"), "{html}");
    }

    #[test]
    fn board_indents_a_leaf_and_does_not_chip_its_container() {
        let columns = [
            "inbox",
            "planning",
            "awaiting_plan_review",
            "revision_requested",
            "revising",
            "awaiting_implementation",
            "implementing",
            "awaiting_merge",
            "merge_conflict",
            "merged",
            "preparing",
            "awaiting_approval",
            "applying",
            "done",
            "dropped",
        ];
        let html = board_page(&BoardView {
            columns: columns.iter().map(|name| (*name).to_string()).collect(),
            items: vec![
                BoardItemView {
                    id: "k_box".into(),
                    title: "Pin <walk>".into(),
                    state: "inbox".into(),
                    updated_at: "2026-11-25T09:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_box/card".into(),
                    plan_url: Some("http://127.0.0.1:7431/i/k_box/plan".into()),
                    pr_url: None,
                    latest: Some("keep the <wire>".into()),
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![
                        BoardJobView {
                            id: "j_box".into(),
                            title: "Hold".into(),
                            state: "implementing".into(),
                            parent_id: None,
                            container: true,
                            kind: "code".into(),
                            review_url: None,
                            accept_path: None,
                            fix_path: None,
                            return_path: None,
                            outcome: None,
                            failure: None,
                        },
                        BoardJobView {
                            id: "j_leaf".into(),
                            title: "Leaf <x>".into(),
                            state: "feedback_pending".into(),
                            parent_id: Some("j_box".into()),
                            container: false,
                            kind: "code".into(),
                            review_url: Some(
                                "http://127.0.0.1:7431/i/k_box/jobs/j_leaf/review".into(),
                            ),
                            accept_path: Some("/i/k_box/jobs/j_leaf/accept".into()),
                            fix_path: Some("/i/k_box/jobs/j_leaf/fix".into()),
                            return_path: None,
                            outcome: None,
                            failure: Some("herdr <down>".into()),
                        },
                        BoardJobView {
                            id: "j_stop".into(),
                            title: "Stop".into(),
                            state: "cancelled".into(),
                            parent_id: Some("j_box".into()),
                            container: false,
                            kind: "code".into(),
                            review_url: None,
                            accept_path: None,
                            fix_path: None,
                            return_path: None,
                            outcome: None,
                            failure: None,
                        },
                    ],
                    diff: None,
                    ops_ready: true,
                    ops_note: None,
                    needs: Vec::new(),
                    link: None,
                    reason: None,
                    note: None,
                    project: Some("plant".into()),
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_merge".into(),
                    title: "Stuck".into(),
                    state: "merge_conflict".into(),
                    updated_at: "2026-11-25T01:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_merge/card".into(),
                    plan_url: None,
                    pr_url: None,
                    latest: None,
                    integrate_worktree: Some("/tmp/keel/worktrees/k_merge/integrate".into()),
                    fixer: Some(FixerCount { passes: 2, cap: 3 }),
                    jobs: vec![],
                    diff: None,
                    ops_ready: true,
                    ops_note: None,
                    needs: Vec::new(),
                    link: None,
                    reason: None,
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_plan".into(),
                    title: "Review me".into(),
                    state: "awaiting_plan_review".into(),
                    updated_at: "2026-11-25T02:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_plan/card".into(),
                    plan_url: Some("http://127.0.0.1:7431/i/k_plan/plan".into()),
                    pr_url: None,
                    latest: None,
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![],
                    diff: None,
                    ops_ready: true,
                    ops_note: None,
                    needs: Vec::new(),
                    link: None,
                    reason: None,
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_done".into(),
                    title: "Done".into(),
                    state: "merged".into(),
                    updated_at: "2026-11-25T03:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_done/card".into(),
                    plan_url: None,
                    pr_url: Some("https://github.com/example/repo/pull/9".into()),
                    latest: None,
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![],
                    diff: None,
                    ops_ready: true,
                    ops_note: None,
                    needs: Vec::new(),
                    link: None,
                    reason: None,
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_ops".into(),
                    title: "Flag".into(),
                    state: "awaiting_approval".into(),
                    updated_at: "2026-11-25T06:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_ops/card".into(),
                    plan_url: None,
                    pr_url: None,
                    latest: None,
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![],
                    diff: Some("cms <diff>".into()),
                    ops_ready: true,
                    ops_note: None,
                    needs: Vec::new(),
                    link: Some("https://teams.example/m/1".into()),
                    reason: None,
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_skip".into(),
                    title: "Thanks".into(),
                    state: "dropped".into(),
                    updated_at: "2026-11-25T00:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_skip/card".into(),
                    plan_url: None,
                    pr_url: None,
                    latest: None,
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![],
                    diff: None,
                    ops_ready: true,
                    ops_note: None,
                    needs: Vec::new(),
                    link: None,
                    reason: Some("chatter".into()),
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_hold".into(),
                    title: "Hold".into(),
                    state: "awaiting_approval".into(),
                    updated_at: "2026-11-25T04:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_hold/card".into(),
                    plan_url: None,
                    pr_url: None,
                    latest: None,
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![],
                    diff: Some("NOT READY".into()),
                    ops_ready: false,
                    ops_note: Some("not ready: prod <would> change".into()),
                    needs: Vec::new(),
                    link: None,
                    reason: None,
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
                BoardItemView {
                    id: "k_fail".into(),
                    title: "Retry".into(),
                    state: "awaiting_approval".into(),
                    updated_at: "2026-11-25T05:00:00Z".into(),
                    card_url: "http://127.0.0.1:7431/i/k_fail/card".into(),
                    plan_url: None,
                    pr_url: None,
                    latest: None,
                    integrate_worktree: None,
                    fixer: None,
                    jobs: vec![],
                    diff: Some("old=0 new=1".into()),
                    ops_ready: true,
                    ops_note: Some("not applied: the flag stayed 0".into()),
                    needs: Vec::new(),
                    link: None,
                    reason: None,
                    note: None,
                    project: None,
                    question: None,
                    pane_wait: None,
                },
            ],
        });
        assert_keep_place(&html);
        assert!(html.contains("class=\"card bad\" data-state=\"merge_conflict\""));
        assert!(html.contains("class=\"card wait\" data-state=\"awaiting_plan_review\""));
        assert!(html.contains("class=\"card wait\" data-state=\"inbox\""));
        assert!(html.contains("class=\"card dim\" data-state=\"merged\""));
        assert!(html.contains("class=\"card dim\" data-state=\"dropped\""));
        assert!(html.contains("<p class=\"stop\">merge</p>"));
        assert!(html.contains("<p class=\"stop\">plan</p>"));
        assert!(html.contains("<p class=\"stop\">inbox</p>"));
        let dropped = html.find("data-state=\"dropped\"").unwrap();
        let dropped_end = html[dropped..].find("</article>").unwrap();
        assert!(!html[dropped..dropped + dropped_end].contains("class=\"stop\""));
        assert!(!html.contains("class=\"rail\""));
        assert!(!html.contains("class=\"step"));
        let stuck = html.find(">Stuck</a>").unwrap();
        let review = html.find(">Review me</a>").unwrap();
        let flag = html.find(">Flag</a>").unwrap();
        let retry = html.find(">Retry</a>").unwrap();
        let hold = html.find(">Hold</a>").unwrap();
        let pin = html.find(">Pin &lt;walk&gt;</a>").unwrap();
        let done = html.find(">Done</a>").unwrap();
        let thanks = html.find(">Thanks</a>").unwrap();
        assert!(stuck < review && review < flag && flag < retry && retry < hold);
        assert!(hold < pin && pin < done && done < thanks);
        assert!(!html.contains("action=\"/i/k_box/note\""));
        assert!(html.contains("herdr &lt;down&gt;"));
        assert!(!html.contains("herdr <down>"));
        assert!(!html.contains(">comment</button>"));
        assert!(html.contains("keep the &lt;wire&gt;"));
        assert!(html.contains("href=\"/i/k_box/card\""));
        assert!(html.contains("action=\"/i/k_plan/approve\""));
        assert!(html.contains(">approve</button>"));
        assert!(!html.contains("action=\"/i/k_box/approve\""));
        assert!(!html.contains("action=\"/i/k_done/approve\""));
        assert_eq!(script_count(&html), 1);
        assert!(!html.contains("<h2>inbox</h2>"));
        assert!(html.contains("Pin &lt;walk&gt;"));
        assert!(html.contains("<span class=\"tag\">#plant</span>"));
        assert!(html.contains("href=\"/i/k_box/card\""));
        assert!(!html.contains(">plan</a>"));
        assert!(!html.contains("href=\"/i/k_box/plan\""));
        assert!(html.contains("http://127.0.0.1:7431/i/k_box/card"));
        assert!(html.contains("http://127.0.0.1:7431/i/k_box/plan"));
        assert!(html.contains("Leaf &lt;x&gt;"));
        assert!(html.contains("<li class=\"sub\">"));
        assert!(html.contains("href=\"/i/k_box/jobs/j_leaf/review\""));
        assert!(html.contains(">review</a>"));
        assert!(html.contains("action=\"/i/k_box/jobs/j_leaf/accept\""));
        assert!(html.contains("action=\"/i/k_box/jobs/j_leaf/fix\""));
        assert!(html.contains(">fix</button>"));
        assert!(html.contains("<span class=\"chip\">feedback_pending</span>"));
        assert!(!html.contains("<span class=\"chip\">implementing</span>"));
        assert!(html.contains("class=\"sub cancelled\""));
        assert!(html.contains("padding-left: 1.25rem"));
        assert!(html.contains("/tmp/keel/worktrees/k_merge/integrate"));
        let pin_card = html.find("data-state=\"inbox\"").expect("inbox card");
        let accept_at = html[pin_card..]
            .find("action=\"/i/k_box/jobs/j_leaf/accept\"")
            .expect("accept");
        let details_at = html[pin_card..]
            .find("<details class=\"more\">")
            .expect("details");
        assert!(accept_at < details_at, "accept stays outside the fold");
        assert!(html.contains("<summary>2 jobs</summary>"));
        assert!(html.contains("<summary>worktree</summary>"));
        assert!(!html.contains("data-nudge"));
        assert!(!html.contains("shift+scroll"));
        assert!(html.contains("rel=\"manifest\" href=\"/manifest.webmanifest\""));
        assert!(html.contains("rel=\"apple-touch-icon\" href=\"/icon-192.png\""));
        assert!(!html.contains("serviceWorker"));
        assert!(csp_header(&html).contains("manifest-src 'self'"));
        assert!(KEEP_PLACE.contains("scrollY"));
        assert!(!KEEP_PLACE.contains("data-nudge"));
        assert!(!KEEP_PLACE.contains("shiftKey"));
        assert!(!html.contains("<summary>more</summary>"));
        assert!(html.contains("href=\"https://github.com/example/repo/pull/9\">pr</a>"));
        assert!(!html.contains("href=\"/example/repo/pull/9\""));
        assert!(html.contains("action=\"/i/k_done/resolve-pr\""));
        assert!(html.contains(">resolve conflicts</button>"));
        assert!(!html.contains("action=\"/i/k_merge/resolve-pr\""));
        assert!(!html.contains("action=\"/i/k_plan/resolve-pr\""));
        assert!(html.contains("<p class=\"mono dim passes\">fixer 2 of 3</p>"));
        assert!(!html.contains("fixer stopped"));
        let doc = doc_json(&html);
        assert_eq!(doc["keel"], 1);
        assert_eq!(doc["kind"], "board");
        assert_eq!(doc["columns"].as_array().unwrap().len(), columns.len());
        assert_eq!(doc["columns"][0], "inbox");
        assert_eq!(doc["columns"][10], "preparing");
        assert_eq!(doc["columns"][14], "dropped");
        assert!(html.contains("action=\"/i/k_ops/apply\""));
        assert!(html.contains("action=\"/i/k_ops/reject\""));
        assert!(!html.contains("action=\"/i/k_hold/apply\""));
        assert!(html.contains("action=\"/i/k_hold/reject\""));
        assert!(html.contains("not ready: prod &lt;would&gt; change"));
        assert!(!html.contains("prod <would>"));
        assert!(html.contains("action=\"/i/k_fail/apply\""));
        assert!(html.contains("not applied: the flag stayed 0"));
        assert!(html.contains("cms &lt;diff&gt;"));
        assert!(!html.contains("cms <diff>"));
        assert!(html.contains("href=\"https://teams.example/m/1\""));
        assert!(html.contains("skipped: chatter"));
        assert_eq!(doc["items"][0]["title"], "Pin <walk>");
        assert_eq!(doc["items"][0]["jobs"][0]["container"], true);
        assert_eq!(doc["items"][0]["jobs"][0]["state"], "implementing");
        assert!(doc["items"][0]["jobs"][0]["parent_id"].is_null());
        assert_eq!(doc["items"][0]["jobs"][1]["parent_id"], "j_box");
        assert_eq!(doc["items"][0]["jobs"][1]["container"], false);
        assert_eq!(
            doc["items"][0]["plan_url"],
            "http://127.0.0.1:7431/i/k_box/plan"
        );
        assert!(doc["items"][1]["plan_url"].is_null());
        assert_eq!(doc["items"][1]["fixer_passes"], 2);
        assert_eq!(doc["items"][1]["fixer_cap"], 3);
        assert!(doc["items"][0]["fixer_passes"].is_null());
        assert_eq!(
            doc["items"][3]["pr_url"],
            "https://github.com/example/repo/pull/9"
        );
    }

    #[test]
    fn card_names_fixer_passes_only_during_a_conflict() {
        let quiet = card_page(&sample_card());
        assert!(!quiet.contains(">fixer<"));
        assert!(!quiet.contains("fixer "));
        let quiet_doc = doc_json(&quiet);
        assert!(quiet_doc["fixer_passes"].is_null());
        assert!(quiet_doc["fixer_cap"].is_null());

        let mut card = sample_card();
        card.state = "merge_conflict".into();
        card.fixer = Some(FixerCount { passes: 2, cap: 3 });
        let html = card_page(&card);
        assert!(html.contains("<dt>fixer</dt><dd class=\"mono\">fixer 2 of 3</dd>"));
        let doc = doc_json(&html);
        assert_eq!(doc["fixer_passes"], 2);
        assert_eq!(doc["fixer_cap"], 3);

        card.fixer = Some(FixerCount { passes: 3, cap: 3 });
        let stopped = card_page(&card);
        assert!(stopped.contains("<dd class=\"mono\">fixer stopped, 3 of 3</dd>"));
        assert_eq!(doc_json(&stopped)["fixer_passes"], 3);

        let review = review_page(&ReviewView {
            item_id: "k_abc".into(),
            job_id: "j_leaf".into(),
            title: "Leaf".into(),
            state: "feedback_pending".into(),
            summary: "ok".into(),
            rev: 1,
            updated_at: "2026-11-25T00:00:00Z".into(),
            verdict: "approve".into(),
            base: "aaa".into(),
            head: "bbb".into(),
            stat: "1 file".into(),
            stored: json!({"verdict": "approve", "summary": "ok"}),
            fixer: Some(FixerCount { passes: 3, cap: 3 }),
        });
        assert!(review.contains("<span class=\"mono dim\">fixer stopped, 3 of 3</span>"));
        assert!(review.contains("script-src 'none'"));
        assert!(!review.contains("<script>"));
        let review_doc = doc_json(&review);
        assert_eq!(review_doc["fixer_passes"], 3);
        assert_eq!(review_doc["fixer_cap"], 3);
    }

    fn assert_keep_place(html: &str) {
        assert!(!html.contains("http-equiv=\"refresh\""));
        assert!(html.contains("script-src 'sha256-"));
        assert!(!html.contains("script-src 'none'"));
        assert!(!html.contains("fetch("));
        assert!(!html.contains("eval("));
        assert!(!html.contains("innerHTML"));
        assert_eq!(html.matches(&keep_tag()).count(), 1);
        assert_eq!(csp_header(html), live_csp());
        assert!(html.contains(&live_policy_meta()));
    }

    #[test]
    fn sha256_matches_the_empty_and_abc_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            b64(&sha256(b"")),
            "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
    }

    fn hex(bytes: &[u8]) -> String {
        const DIGITS: &[u8] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(DIGITS[(byte >> 4) as usize] as char);
            out.push(DIGITS[(byte & 0xf) as usize] as char);
        }
        out
    }

    fn script_count(html: &str) -> usize {
        let mut rest = html;
        let mut count = 0;
        while let Some(idx) = rest.find("<script") {
            let tail = &rest[idx..];
            if tail.starts_with("<script>") {
                let end = tail.find("</script>").expect("script closed");
                assert_eq!(&tail["<script>".len()..end], KEEP_PLACE);
            } else {
                count += 1;
                assert!(
                    tail.starts_with("<script type=\"application/json\" id=\"keel-doc\">"),
                    "executable script"
                );
            }
            rest = &rest[idx + 7..];
        }
        count
    }

    fn doc_json(html: &str) -> Value {
        let start = html
            .find(r#"<script type="application/json" id="keel-doc">"#)
            .unwrap();
        let rest = &html[start..];
        let json_start = rest.find('>').unwrap() + 1;
        let json_end = rest.find("</script>").unwrap();
        let raw = &rest[json_start..json_end];
        serde_json::from_str(raw).unwrap()
    }
}

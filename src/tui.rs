//! Ratatui board. One postcard session on the Unix socket.
//! The key handler does not touch a terminal, does not open SQLite, and does
//! not speak ACP. The screen is a list beside a card, the way a terminal
//! program is laid out: focus, a status line, and a prompt only while typing.
//! It is not a copy of the HTML page. `o` stays in the card pane.

mod calendar;
mod chat;
mod flash;
mod home;
mod seasonal;
mod serial;

use calendar::CalendarState;
use chat::{CardChoice as ChatCardChoice, ChatState};
use flash::{FlashAction, FlashView};
use home::{HomeFocus, HomeState, SyncStatus};
use seasonal::SeasonalState;
use serial::{SerialAction, SerialView};

use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use crate::cli::daemon_json;
use crate::config::Config;
use crate::db::{Error, Result};
use crate::md;
use crate::orchestrator_bridge::BridgeReply;
use crate::render::{self, RankFacts};

const POLL: Duration = Duration::from_secs(1);
const INBOX_CAP: usize = 32768;
const TEXT_CAP: usize = 4000;
const REPO_CAP: usize = 512;
const BRANCH_CAP: usize = 100;
const DROP_CAP: usize = 32;
const SEARCH_CAP: usize = 80;

const SECTIONS: [&str; 5] = ["facts", "plan", "jobs", "talk", "rest"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Item,
    Job,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    List,
    Card,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Home,
    Board,
    Calendar,
    Chat,
    Flash,
    Serial,
}

#[derive(Clone, Debug, Default)]
pub struct TuiOptions {
    pub wire: Option<String>,
    pub token: Option<String>,
    pub local: bool,
}

impl TuiOptions {
    pub fn remote(&self) -> bool {
        !self.local && self.wire.is_some()
    }

    pub fn host_label(&self) -> Option<String> {
        self.wire.as_deref().map(|wire| {
            wire.split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(wire)
                .split(':')
                .next()
                .unwrap_or(wire)
                .to_string()
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Facts,
    Plan,
    Jobs,
    Talk,
    Rest,
}

impl Section {
    fn index(self) -> usize {
        match self {
            Section::Facts => 0,
            Section::Plan => 1,
            Section::Jobs => 2,
            Section::Talk => 3,
            Section::Rest => 4,
        }
    }

    fn from_index(index: usize) -> Self {
        match index % 5 {
            0 => Section::Facts,
            1 => Section::Plan,
            2 => Section::Jobs,
            3 => Section::Talk,
            _ => Section::Rest,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    All,
    NeedsYou,
    PlanReview,
    Feedback,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Filter::All => "all",
            Filter::NeedsYou => "needs you",
            Filter::PlanReview => "plan review",
            Filter::Feedback => "feedback",
        }
    }

    fn next(self) -> Self {
        match self {
            Filter::All => Filter::NeedsYou,
            Filter::NeedsYou => Filter::PlanReview,
            Filter::PlanReview => Filter::Feedback,
            Filter::Feedback => Filter::All,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub kind: Kind,
    pub id: String,
    pub card_id: Option<String>,
    pub state: String,
    pub title: String,
    pub mark: char,
    pub stop: Option<&'static str>,
    pub detail: Option<String>,
    pub permit_kind: Option<String>,
    pub ask_options: Vec<String>,
    pub ops_ready: bool,
    pub drop_word: Option<String>,
    pub pr_url: Option<String>,
    pub focus_job: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Edit {
    Inbox,
    Comment,
    Reject,
    Return { job: String },
    Drop { expected: String },
    Repo { repo: String, branch: String, branch_field: bool },
    Send { message: String },
    Compose,
    Other { part: usize },
    Notes,
    Search,
}

impl Edit {
    fn multiline(&self) -> bool {
        !matches!(self, Edit::Drop { .. } | Edit::Repo { .. } | Edit::Search)
    }

    fn cap(&self) -> usize {
        match self {
            Edit::Inbox => INBOX_CAP,
            Edit::Drop { .. } => DROP_CAP,
            Edit::Search => SEARCH_CAP,
            Edit::Repo { branch_field, .. } => {
                if *branch_field {
                    BRANCH_CAP
                } else {
                    REPO_CAP
                }
            }
            _ => TEXT_CAP,
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Edit::Inbox => "file a card",
            Edit::Comment => "comment",
            Edit::Reject => "reject",
            Edit::Return { .. } => "send back",
            Edit::Drop { .. } => "drop",
            Edit::Repo { .. } => "repo",
            Edit::Send { .. } => "send",
            Edit::Compose => "new message",
            Edit::Other { .. } => "other",
            Edit::Notes => "notes",
            Edit::Search => "search",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Normal,
    Confirm { prompt: String, effect: Effect },
    Help,
    Edit(Edit),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeChoice {
    Board,
    Projects,
    Calendar,
    Chat,
    Flash,
    Serial,
    Home,
}

const MODE_ENTRIES: [(ModeChoice, &str, &str); 7] = [
    (ModeChoice::Board, "Board", "tasks and card view"),
    (ModeChoice::Projects, "Projects", "pick a project view"),
    (ModeChoice::Calendar, "Calendar", "month and agenda"),
    (ModeChoice::Chat, "Orchestrator chat", "discussion with the orchestrator"),
    (ModeChoice::Flash, "Flash", "firmware manifest and flashing"),
    (ModeChoice::Serial, "Serial monitor", "UART monitor"),
    (ModeChoice::Home, "Home", "start page and live overview"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModesPanel {
    Main { selected: usize },
    Projects { selected: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Char(char),
    Enter,
    Backspace,
    Esc,
    Up,
    Down,
    Left,
    Right,
    ResizeLeft,
    ResizeRight,
    PageUp,
    PageDown,
    HalfUp,
    HalfDown,
    Tab,
    BackTab,
    Submit,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    Quit,
    Refresh,
    LoadCard { id: String },
    LoadPlan { id: String, rev: Option<u32> },
    LoadReview { item_id: String, job_id: String },
    Inbox { text: String },
    Note { id: String, text: String },
    Approve { id: String },
    Apply { id: String },
    Reject { id: String, text: String },
    Drop { id: String, word: String },
    Repo { id: String, repo: String, branch: String },
    ResolvePr { id: String },
    Merge { id: String },
    Accept { item_id: String, job_id: String },
    Fix { item_id: String, job_id: String },
    Return { item_id: String, job_id: String, text: String },
    Send { item_id: String, message_id: String, text: String },
    Discard { item_id: String, message_id: String },
    Compose { id: String, text: String },
    Answer { kind: Kind, id: String, picks: Vec<Vec<String>>, others: Vec<String>, notes: String },
    Permit { kind: Kind, id: String, choice: String },
    LoadCalendar { from: String, to: String },
    CalendarAdd { draft: keel_wire::CalendarDraft },
    CalendarUpdate { id: String, draft: keel_wire::CalendarDraft },
    CalendarDelete { id: String },
    CalendarDone { id: String, done: bool },
    CalendarLink { entry_id: String, item_id: String },
    CalendarUnlink { entry_id: String, item_id: String },
    RetryNeeds { id: String },
    ShowCard { id: String },
    /// Start planning an inbox card. Admin route, so the wire stays v7.
    Plan { id: String },
    /// Close one open note. Admin route, the same as `keel waive`.
    Waive { id: String, point_id: String },
    /// Move a card to a project, or clear it with "". Admin route, the same as `keel project set`.
    SetProject { id: String, project: String },
}

struct BoardCache {
    items: Vec<keel_wire::BoardRow>,
    permits: Vec<keel_wire::PermitMark>,
    plan_review: Vec<String>,
    feedback: Vec<keel_wire::FeedbackRow>,
}

struct App {
    cache: BoardCache,
    rows: Vec<Row>,
    selected: usize,
    filter: Filter,
    /// Title text kept after `/`. Empty shows every row the filter allows.
    query: String,
    /// `P` narrows the list to one project. `None` is every project.
    scope: Option<String>,
    /// The right pane shows the scoped project until a card is opened.
    show_project: bool,
    focus: Focus,
    section: Section,
    mode: Mode,
    modes: Option<ModesPanel>,
    buffer: String,
    message: String,
    card: Option<keel_wire::CardSnap>,
    plan: Option<keel_wire::PlanSnap>,
    reviews: Vec<(String, keel_wire::ReviewSnap)>,
    job_cursor: usize,
    talk_cursor: usize,
    scroll: [u16; 5],
    picks: Vec<Vec<String>>,
    others: Vec<String>,
    notes: String,
    pending_job: Option<String>,
    list_width: u16,
    help_scroll: u16,
    follow_cursor: bool,
    view_lines: usize,
    view_height: u16,
    review_pending: bool,
    view: View,
    calendar: CalendarState,
    chat: Option<ChatState>,
    chat_error: Option<String>,
    flash: FlashView,
    serial: SerialView,
    seasonal: SeasonalState,
    home: HomeState,
    return_view: View,
    reopen_serial_after_flash: bool,
    config: Option<Config>,
    options: TuiOptions,
    pending_effect: Option<Effect>,
    /// Who to tell what Keel did with `pending_effect`, when the chat proposed it.
    pending_chat_reply: Option<ChatReply>,
    pending_rpc: usize,
}

const LIST_WIDTH: u16 = 36;
const LIST_MIN: u16 = 20;
const LIST_MAX: u16 = 80;
const CARD_MIN: u16 = 24;

pub fn run(config: &Config, options: TuiOptions) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err(Error::Invalid("keel tui needs a tty".into()));
    }
    let mut app = App::with_start(config.tui.start);
    app.config = Some(config.clone());
    app.options = options.clone();
    let no_color = std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty());
    let dumb_term = std::env::var("TERM")
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("dumb"));
    app.seasonal = SeasonalState::from_config(
        &config.tui,
        crate::calendar::today(),
        no_color,
        dumb_term,
        seasonal::session_seed(),
    );
    let worker = RpcWorker::spawn(config.clone(), options);
    app.pending_rpc = 1;
    worker.send(RpcCmd::Reload);
    let mut terminal = ratatui::try_init().map_err(Error::Io)?;
    let result = event_loop(config, &mut terminal, &mut app, &worker);
    ratatui::restore();
    result
}

fn event_loop(
    _config: &Config,
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    worker: &RpcWorker,
) -> Result<()> {
    let mut next_poll = Instant::now() + POLL;
    loop {
        drain_rpc(app, worker);
        if let Some(effect) = app.pending_effect.take() {
            let reply = app.pending_chat_reply.take();
            if enqueue_replying(app, worker, vec![effect], reply) {
                return Ok(());
            }
        }
        if matches!(app.view, View::Home | View::Board | View::Calendar)
            && app.modes.is_none()
        {
            app.seasonal.advance(Instant::now());
        }
        terminal.draw(|frame| draw(frame, app))?;
        let wait = next_poll.saturating_duration_since(Instant::now());
        if event::poll(wait.min(Duration::from_millis(200)))? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let Some(mapped) = map_key(key.code, key.modifiers) else {
                continue;
            };
            let effects = app.on_key(mapped);
            if enqueue_effects(app, worker, effects) {
                return Ok(());
            }
            continue;
        }
        if Instant::now() >= next_poll && app.mode_allows_poll() && app.pending_rpc == 0 {
            send_reload(app, worker);
            next_poll = Instant::now() + POLL;
        }
    }
}

fn send_reload(app: &mut App, worker: &RpcWorker) {
    worker.send(RpcCmd::Reload);
    app.pending_rpc += 1;
}

fn enqueue_effects(app: &mut App, worker: &RpcWorker, effects: Vec<Effect>) -> bool {
    enqueue_replying(app, worker, effects, None)
}

/// As `enqueue_effects`. `reply` hears Keel's answer to the first request, or
/// what happened instead.
fn enqueue_replying(
    app: &mut App,
    worker: &RpcWorker,
    effects: Vec<Effect>,
    mut reply: Option<ChatReply>,
) -> bool {
    for effect in effects {
        if matches!(effect, Effect::Quit) {
            return true;
        }
        if matches!(effect, Effect::Refresh) {
            send_reload(app, worker);
            continue;
        }
        let Some(request) = effect_request(&effect) else {
            app.message = "bad id".into();
            if let Some(reply) = reply.take() {
                reply.answer(Err("bad id".into()));
            }
            continue;
        };
        if matches!(effect, Effect::ShowCard { .. }) {
            app.view = View::Board;
            app.focus = Focus::Card;
            app.pending_job = None;
        }
        worker.send(RpcCmd::Request {
            request,
            timeout: effect_timeout(&effect),
            reply: reply.take(),
        });
        app.pending_rpc += 1;
    }
    if let Some(reply) = reply {
        reply.answer(Ok(None));
    }
    false
}

fn drain_rpc(app: &mut App, worker: &RpcWorker) {
    while let Ok(event) = worker.events.try_recv() {
        match event {
            RpcEvent::Frame(Ok(response)) => {
                let done = matches!(response, keel_wire::Response::Done { .. });
                match response {
                    keel_wire::Response::Board(board) => {
                        app.home.sync = SyncStatus::Connected;
                        app.home.ever_loaded = true;
                        apply_board(app, board);
                        if let Some(id) = stale_open_card(app) {
                            worker.send(RpcCmd::Request {
                                request: keel_wire::Request::Card { id },
                                timeout: Duration::from_secs(5),
                                reply: None,
                            });
                            app.pending_rpc += 1;
                        }
                    }
                    keel_wire::Response::Card(_) => {
                        apply_frame(app, response);
                    }
                    other => apply_frame(app, other),
                }
                if app.review_pending {
                    app.review_pending = false;
                    let extra = app.review_effect();
                    let _ = enqueue_effects(app, worker, extra);
                }
                if done {
                    if app.view == View::Calendar {
                        let extra = app.calendar.reload_effect();
                        let _ = enqueue_effects(app, worker, extra);
                    } else {
                        send_reload(app, worker);
                    }
                }
            }
            RpcEvent::Frame(Err(err)) => {
                let message = one_line(&err);
                app.message = message.clone();
                app.home.sync = SyncStatus::Error(message);
            }
            RpcEvent::Idle => {
                app.pending_rpc = app.pending_rpc.saturating_sub(1);
            }
        }
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    draw_view(frame, app);
    if let Some(panel) = app.modes.clone() {
        draw_modes(frame, app, &panel);
    }
}

fn draw_view(frame: &mut Frame, app: &mut App) {
    if app.view == View::Home {
        let area = frame.area();
        let editing = matches!(app.mode, Mode::Edit(_));
        let prompt_h = if editing { editor_height(app) } else { 0 };
        let chunks = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(prompt_h),
            Constraint::Length(1),
        ])
        .split(area);
        home::draw(frame, chunks[0], app);
        if let Mode::Edit(edit) = &app.mode {
            draw_prompt(frame, app, edit, chunks[1]);
        }
        if matches!(app.mode, Mode::Help) {
            draw_help(frame, chunks[0], app.help_scroll);
        }
        frame.render_widget(
            Paragraph::new(status_line(app, chunks[2].width as usize)),
            chunks[2],
        );
        return;
    }
    if app.view == View::Chat {
        if app.chat.is_none() && app.chat_error.is_none() {
            match app.config.clone().map(|cfg| ChatState::new(&cfg)) {
                Some(Ok(chat)) => app.chat = Some(chat),
                Some(Err(err)) => app.chat_error = Some(err.to_string()),
                None => app.chat_error = Some("chat needs the TUI config".into()),
            }
        }
        let choices: Vec<ChatCardChoice> = app
            .cache
            .items
            .iter()
            .map(|item| ChatCardChoice {
                id: item.id.clone(),
                title: item.title.clone(),
                project: item.project.clone(),
                state: item.state.clone(),
                updated_at: item.updated_at.clone(),
                rank: render::attention_rank(row_facts(item)).min(9) as u8,
            })
            .collect();
        let active_id = match app.focus {
            Focus::Card => app.card_id(),
            Focus::List => app
                .selected_item()
                .map(|row| row.id.clone())
                .or_else(|| app.rows.get(app.selected).and_then(|row| row.card_id.clone())),
        };
        if let Some(chat) = app.chat.as_mut() {
            chat.set_card_choices(choices, active_id.as_deref());
            chat.poll();
            if let Some((label, effect)) = chat.take_decision() {
                app.pending_effect = Some(effect);
                app.pending_chat_reply = chat.take_reply().map(|tx| ChatReply { label, tx });
            }
        }
        let area = frame.area();
        if let Some(chat) = app.chat.as_mut() {
            chat.draw(frame, area);
        } else {
            let text = app
                .chat_error
                .clone()
                .unwrap_or_else(|| "chat is not available".into());
            let block = Block::default()
                .title(" chat ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red));
            frame.render_widget(Paragraph::new(text).block(block), area);
        }
        return;
    }
    if app.view == View::Calendar {
        let area = frame.area();
        let chunks = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).split(area);
        app.calendar.draw_with_seasonal(frame, chunks[0], &app.seasonal);
        frame.render_widget(
            Paragraph::new(app.calendar.status_line(chunks[1].width as usize)),
            chunks[1],
        );
        return;
    }
    if app.view == View::Flash {
        let area = frame.area();
        let finished = app.flash.poll();
        if finished == Some(true) && app.reopen_serial_after_flash {
            app.reopen_serial_after_flash = false;
            app.serial.reopen_after_flash();
            app.view = View::Serial;
            app.serial.poll();
            app.serial.draw(frame, area);
            return;
        }
        app.flash.draw(frame, area);
        return;
    }
    if app.view == View::Serial {
        let area = frame.area();
        app.serial.poll();
        app.serial.draw(frame, area);
        return;
    }
    let area = frame.area();
    let editing = matches!(app.mode, Mode::Edit(_));
    let prompt_h = if editing { editor_height(app) } else { 0 };
    let chunks =
        Layout::vertical([Constraint::Min(3), Constraint::Length(prompt_h), Constraint::Length(1)])
            .split(area);
    if area.width >= 80 {
        let list_width = list_pane_width(app.list_width, area.width);
        let split = Layout::horizontal([Constraint::Length(list_width), Constraint::Min(CARD_MIN)])
            .split(chunks[0]);
        draw_list(frame, app, split[0]);
        draw_card(frame, app, split[1]);
    } else {
        let split =
            Layout::vertical([Constraint::Percentage(40), Constraint::Min(5)]).split(chunks[0]);
        draw_list(frame, app, split[0]);
        draw_card(frame, app, split[1]);
    }
    if let Mode::Edit(edit) = &app.mode {
        draw_prompt(frame, app, edit, chunks[1]);
    }
    if matches!(app.mode, Mode::Help) {
        draw_help(frame, chunks[0], app.help_scroll);
    }
    frame.render_widget(Paragraph::new(status_line(app, chunks[2].width as usize)), chunks[2]);
}

fn list_pane_width(wanted: u16, total: u16) -> u16 {
    let room = total.saturating_sub(CARD_MIN);
    wanted.clamp(LIST_MIN, LIST_MAX).min(room.max(LIST_MIN))
}

fn chrome(title: Line<'static>, focused: bool) -> Block<'static> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(if focused { BorderType::Thick } else { BorderType::Rounded })
        .border_style(if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        })
}

fn draw_help(frame: &mut Frame, area: Rect, scroll: u16) {
    let width = area.width.min(64);
    let lines = help_lines();
    let max_height = area.height.saturating_sub(4).max(6);
    let height = (lines.len() as u16 + 2).min(max_height);
    let inner = height.saturating_sub(2) as usize;
    let max_scroll = (lines.len().saturating_sub(inner)) as u16;
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect { x, y, width, height };
    frame.render_widget(Clear, popup);
    let help = Paragraph::new(lines)
        .block(
            Block::default()
                .title(Span::styled(
                    " keys  j/k scroll ",
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Double)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll.min(max_scroll), 0));
    frame.render_widget(help, popup);
}

fn draw_modes(frame: &mut Frame, app: &App, panel: &ModesPanel) {
    let area = frame.area();
    let (title, width, entries, selected, hint) = match panel {
        ModesPanel::Main { selected } => {
            let current = match app.view {
                View::Home => ModeChoice::Home,
                View::Board if app.show_project => ModeChoice::Projects,
                View::Board => ModeChoice::Board,
                View::Calendar => ModeChoice::Calendar,
                View::Chat => ModeChoice::Chat,
                View::Flash => ModeChoice::Flash,
                View::Serial => ModeChoice::Serial,
            };
            let entries: Vec<Line<'static>> = MODE_ENTRIES
                .iter()
                .enumerate()
                .map(|(index, (choice, label, desc))| {
                    let active = index == *selected;
                    let marker = if active { "▌" } else { " " };
                    let mut suffix = String::new();
                    if *choice == current {
                        suffix.push_str("  current");
                    }
                    if *choice == ModeChoice::Chat && app.options.remote() {
                        suffix.push_str("  local only");
                    }
                    let text = format!("{marker} {}. {:<18} {}{}", index + 1, label, desc, suffix);
                    let style = if active {
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    Line::from(Span::styled(text, style))
                })
                .collect();
            (
                " modes ",
                72u16,
                entries,
                *selected,
                "j/k move · enter open · 1-7 jump · M/Esc close",
            )
        }
        ModesPanel::Projects { selected } => {
            let choices = app.project_choices();
            let files = app.project_files();
            let current = app.scope.as_deref();
            let selected = (*selected).min(choices.len().saturating_sub(1));
            let entries: Vec<Line<'static>> = choices
                .iter()
                .enumerate()
                .map(|(index, choice)| {
                    let active = index == selected;
                    let marker = if active { "▌" } else { " " };
                    let (label, desc) = match choice {
                        None => ("all projects".to_string(), "show every project".to_string()),
                        Some(name) if crate::project::is_quick(Some(name)) => {
                            (name.clone(), "ops asks and small tasks".to_string())
                        }
                        Some(name) => {
                            let title = files
                                .iter()
                                .find(|file| &file.name == name)
                                .map(|file| file.title.clone())
                                .filter(|title| !title.is_empty())
                                .unwrap_or_else(|| "project tag".into());
                            (name.clone(), title)
                        }
                    };
                    let suffix = if choice.as_deref() == current { "  current" } else { "" };
                    let text = format!("{marker} {:<24} {}{}", label, desc, suffix);
                    let style = if active {
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    Line::from(Span::styled(text, style))
                })
                .collect();
            (
                " modes · projects ",
                70u16,
                entries,
                selected,
                "j/k move · enter show · Esc back · M close",
            )
        }
    };
    let max_height = area.height.saturating_sub(4).max(6);
    let inner_cap = (max_height as usize).saturating_sub(2);
    let max_entries = inner_cap.saturating_sub(2).max(1);
    let shown = entries.len().min(max_entries);
    let start = if selected >= shown { selected + 1 - shown } else { 0 };
    let mut lines: Vec<Line<'static>> =
        entries.into_iter().skip(start).take(shown).collect();
    if lines.len() < inner_cap {
        lines.push(Line::from(""));
    }
    if lines.len() < inner_cap {
        lines.push(Line::from(Span::styled(hint, md::dim())));
    }
    let height = (lines.len() as u16 + 2).min(max_height);
    let width = width.min(area.width.saturating_sub(2)).max(1);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect { x, y, width, height };
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(
            title,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(Color::Cyan));
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
        popup,
    );
}

fn help_lines() -> Vec<Line<'static>> {
    HELP.lines()
        .map(|line| {
            let Some(body) = line.strip_prefix("  ") else {
                return Line::from(Span::styled(
                    line.to_string(),
                    Style::default().add_modifier(Modifier::BOLD),
                ));
            };
            let split = body.find("  ").unwrap_or(body.len());
            let key = body[..split].trim_end();
            let desc = body[split..].trim_start();
            if key.is_empty() {
                Line::from(Span::styled(line.to_string(), md::dim()))
            } else {
                Line::from(vec![
                    Span::styled(format!("  {key:<8}"), Style::default().fg(Color::Cyan)),
                    Span::raw(desc.to_string()),
                ])
            }
        })
        .collect()
}

fn editor_height(app: &App) -> u16 {
    let lines = app.buffer.lines().count().max(1) as u16;
    if matches!(
        app.mode,
        Mode::Edit(Edit::Drop { .. } | Edit::Repo { .. } | Edit::Search)
    ) {
        3
    } else {
        lines.saturating_add(2).clamp(4, 12)
    }
}

fn draw_list(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::List && !matches!(app.mode, Mode::Edit(_));
    let title = Line::from(vec![
        Span::styled(
            " keel ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::styled(list_heading(app), md::dim()),
    ]);
    let block = chrome(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let (lines, scroll) = list_lines(app, inner.width as usize, inner.height as usize);
    let used_rows = (lines.len() as u16).saturating_sub(scroll).min(inner.height);
    let paragraph = Paragraph::new(lines).scroll((scroll, 0));
    frame.render_widget(paragraph, inner);
    let density = seasonal::screen_density(frame.area());
    if density > 0 && !(app.rows.is_empty() && !app.query.is_empty()) {
        if app.rows.is_empty() && app.query.is_empty() {
            let below = Rect {
                x: inner.x,
                y: inner.y.saturating_add(1),
                width: inner.width,
                height: inner.height.saturating_sub(1),
            };
            if below.height > 0 {
                let avoid = seasonal::paint_snowman(frame.buffer_mut(), below, &app.seasonal);
                seasonal::paint_snow(frame.buffer_mut(), below, &app.seasonal, avoid, density);
            }
        } else if used_rows < inner.height {
            let trailing = Rect {
                x: inner.x,
                y: inner.y + used_rows,
                width: inner.width,
                height: inner.height - used_rows,
            };
            seasonal::paint_snow(frame.buffer_mut(), trailing, &app.seasonal, None, density);
        }
    }
}

fn list_lines(app: &App, width: usize, height: usize) -> (Vec<Line<'static>>, u16) {
    let mut lines = Vec::new();
    let mut selected_at = 0u16;
    for (index, row) in app.rows.iter().enumerate() {
        if index == app.selected {
            selected_at = lines.len() as u16;
        }
        let selected = index == app.selected;
        let style = if selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let glyph = if row.mark == ' ' { '·' } else { row.mark };
        let mark = Span::styled(
            if selected { format!("▌{glyph}") } else { format!("{glyph} ") },
            if selected {
                mark_style(glyph).add_modifier(Modifier::REVERSED)
            } else {
                mark_style(glyph)
            },
        );
        let status = list_status(row);
        let title_width = width.saturating_sub(2 + status.chars().count() + 1).max(1);
        let title = clip(&row.title, title_width);
        let gap = title_width.saturating_sub(title.chars().count());
        let mut status_style = list_status_style(row);
        if selected {
            status_style = status_style.add_modifier(Modifier::REVERSED);
        }
        let mut spans = vec![
            mark,
            Span::styled(title, style),
            Span::styled(" ".repeat(gap), style),
            Span::styled(format!(" {status}"), status_style),
        ];
        pad_line(&mut spans, width, style);
        lines.push(Line::from(spans));
        if selected {
            if let Some(detail) = row.detail.as_deref().map(first_line) {
                if !detail.is_empty() {
                    let detail_style =
                        Style::default().fg(Color::DarkGray).add_modifier(Modifier::REVERSED);
                    let text = format!("  {}", clip(&detail, width.saturating_sub(2)));
                    let mut spans = vec![Span::styled(text, detail_style)];
                    pad_line(&mut spans, width, detail_style);
                    lines.push(Line::from(spans));
                }
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled("· no cards", md::dim())));
    }
    let end =
        if app.rows.get(app.selected).is_some_and(|row| {
            row.detail.as_deref().is_some_and(|text| !first_line(text).is_empty())
        }) {
            selected_at.saturating_add(1)
        } else {
            selected_at
        };
    let scroll = if height == 0 { 0 } else { end.saturating_sub(height.saturating_sub(1) as u16) };
    (lines, scroll)
}

fn list_heading(app: &App) -> String {
    let scope = app.scope.as_deref().map(|name| format!("#{name} · ")).unwrap_or_default();
    if app.query.is_empty() {
        format!("· {scope}{} ", app.filter.label())
    } else {
        format!("· {scope}{} · /{} ", app.filter.label(), app.query)
    }
}

fn list_status(row: &Row) -> String {
    let word = if row.kind == Kind::Job {
        match row.permit_kind.as_deref() {
            Some("permission") => "permit",
            Some("question" | "ask") => "ask",
            Some(other) => other,
            None => "job",
        }
    } else {
        return clip(&human_state(&row.state), 12);
    };
    clip(word, 12)
}

fn list_status_style(row: &Row) -> Style {
    if row.kind == Kind::Job {
        Style::default().fg(Color::Yellow)
    } else {
        state_style(&row.state)
    }
}

fn human_state(state: &str) -> String {
    match state {
        "awaiting_plan_review" => "plan review",
        "revision_requested" => "revise",
        "awaiting_implementation" => "to build",
        "implementing" => "building",
        "awaiting_merge" => "to merge",
        "merge_conflict" => "conflict",
        "awaiting_approval" => "approval",
        "feedback_pending" => "review",
        "awaiting_accept" => "to accept",
        "ready_for_review" => "to review",
        "in_review" => "reviewing",
        other => return other.replace('_', " "),
    }
    .to_string()
}

fn state_style(state: &str) -> Style {
    match state {
        "merge_conflict" | "failed" | "fail_clean" | "cancelled" | "stuck" => {
            Style::default().fg(Color::Red)
        }
        "done" | "accepted" | "delivered" | "applied" | "merged" | "remote_merged" => {
            Style::default().fg(Color::Green)
        }
        "dropped" | "discarded" | "skipped" | "waived" => Style::default().fg(Color::DarkGray),
        "awaiting_plan_review"
        | "awaiting_approval"
        | "awaiting_accept"
        | "feedback_pending"
        | "revision_requested"
        | "ready_for_review" => Style::default().fg(Color::Yellow),
        "implementing" | "planning" | "revising" | "in_review" | "applying" | "preparing"
        | "queued" => Style::default().fg(Color::Cyan),
        "awaiting_merge" | "awaiting_implementation" => Style::default().fg(Color::Blue),
        _ => Style::default(),
    }
}

fn mark_style(mark: char) -> Style {
    match mark {
        '!' => Style::default().fg(Color::Red),
        '*' => Style::default().fg(Color::Yellow),
        '·' => md::dim(),
        _ => Style::default(),
    }
}

fn pad_line(spans: &mut Vec<Span<'static>>, width: usize, style: Style) {
    let used: usize = spans.iter().map(|span| span.content.chars().count()).sum();
    if width > used {
        spans.push(Span::styled(" ".repeat(width - used), style));
    }
}

fn draw_card(frame: &mut Frame, app: &mut App, area: Rect) {
    if app.focus == Focus::List {
        if let Some(row) = app
            .rows
            .get(app.selected)
            .filter(|row| row.permit_kind.is_some() || !row.ask_options.is_empty())
        {
            draw_permit_detail(frame, area, row);
            return;
        }
    }
    if app.focus == Focus::List && app.show_project {
        if let Some(name) = app.scope.clone() {
            let files = app.project_files();
            let lines = project_lines(&name, files.iter().find(|file| file.name == name), &app.cache.items);
            let title = Line::from(Span::styled(
                format!(" #{name} "),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ));
            let block = chrome(title, false);
            let inner = block.inner(area);
            frame.render_widget(block, area);
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            let density = seasonal::screen_density(frame.area());
            if density > 0 {
                let avoid = seasonal::paint_tree(frame.buffer_mut(), inner, &app.seasonal);
                if let Some(trailing) = seasonal::trailing_blank_rect(frame.buffer_mut(), inner) {
                    seasonal::paint_snow(
                        frame.buffer_mut(),
                        trailing,
                        &app.seasonal,
                        avoid,
                        density,
                    );
                }
            }
            return;
        }
    }
    let focused = app.focus == Focus::Card && !matches!(app.mode, Mode::Edit(_));
    let block = chrome(card_title(app), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 2 {
        return;
    }
    let header = if inner.height >= 3 { 2 } else { 1 };
    let parts = Layout::vertical([Constraint::Length(header), Constraint::Min(1)]).split(inner);
    let (tabs, rule) = tab_header(app.section.index(), parts[0].width as usize);
    if header == 2 {
        let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(parts[0]);
        frame.render_widget(Paragraph::new(tabs), rows[0]);
        frame.render_widget(Paragraph::new(rule), rows[1]);
    } else {
        frame.render_widget(Paragraph::new(tabs), parts[0]);
    }
    let pane = card_pane(app, parts[1].width as usize);
    let line_count = pane.lines.len();
    app.view_lines = line_count;
    app.view_height = parts[1].height;
    let scroll = section_scroll(app, pane.cursor, parts[1].height, line_count);
    let paragraph = Paragraph::new(pane.lines).scroll((scroll, 0));
    frame.render_widget(paragraph, parts[1]);
    let density = seasonal::screen_density(frame.area());
    if density > 0 {
        let avoid = seasonal::paint_tree(frame.buffer_mut(), parts[1], &app.seasonal);
        if app.card.is_none() {
            let below = Rect {
                x: parts[1].x,
                y: parts[1].y.saturating_add(1),
                width: parts[1].width,
                height: parts[1].height.saturating_sub(1),
            };
            if below.height > 0 {
                seasonal::paint_snow(frame.buffer_mut(), below, &app.seasonal, avoid, density);
            }
        } else {
            let used_rows = (line_count as u16).saturating_sub(scroll).min(parts[1].height);
            if used_rows < parts[1].height {
                let trailing = Rect {
                    x: parts[1].x,
                    y: parts[1].y + used_rows,
                    width: parts[1].width,
                    height: parts[1].height - used_rows,
                };
                seasonal::paint_snow(frame.buffer_mut(), trailing, &app.seasonal, avoid, density);
            }
        }
    }
}

/// The project pane: what the file says, then where its cards stand on the board.
fn project_lines(
    name: &str,
    file: Option<&crate::project::Project>,
    items: &[keel_wire::BoardRow],
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let bold = Style::default().add_modifier(Modifier::BOLD);
    match file {
        Some(file) => {
            lines.push(Line::from(Span::styled(file.title.clone(), bold)));
            if !file.description.is_empty() {
                lines.push(Line::from(file.description.clone()));
            }
            lines.push(Line::from(""));
            if !file.owners.is_empty() {
                lines.push(kv("owners", file.owners.join(", "), Style::default()));
            }
            for repo in &file.repos {
                lines.push(kv("repo", repo.display().to_string(), Style::default()));
            }
            for runbook in &file.runbooks {
                lines.push(kv("runbook", runbook.clone(), Style::default()));
            }
            if !file.components.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled("components", md::dim())));
                for component in &file.components {
                    let source = if component.source.is_empty() { "?" } else { component.source.as_str() };
                    lines.push(Line::from(format!(
                        "  {}  {} via {} [{}]",
                        component.name,
                        component.service,
                        source,
                        component.envs.join(", ")
                    )));
                }
            }
        }
        None if name == crate::project::QUICK => {
            lines.push(Line::from(Span::styled("Quick tasks", bold)));
            lines.push(Line::from("Ops asks and small tasks: cards no project file claims."));
        }
        None => {
            lines.push(Line::from(Span::styled(name.to_string(), bold)));
            lines.push(Line::from(Span::styled(
                "a tag with no project file. keel project check lists the files.",
                md::dim(),
            )));
        }
    }
    let cards: Vec<&keel_wire::BoardRow> = items.iter().filter(|item| in_scope(item, name)).collect();
    let count = |states: &[&str]| cards.iter().filter(|item| states.contains(&item.state.as_str())).count();
    let shipped = count(&["done", "merged", "remote_merged"]);
    let pr_open = count(&["pr_open"]);
    let review = count(&["awaiting_plan_review", "awaiting_approval"]);
    let needs = cards.iter().filter(|item| needs_you(item)).count();
    let open = cards.len().saturating_sub(shipped + pr_open + count(&["pr_closed"]));
    lines.push(Line::from(""));
    lines.push(kv("open", open.to_string(), Style::default()));
    lines.push(kv("needs you", needs.to_string(), Style::default().fg(Color::Yellow)));
    lines.push(kv("review", review.to_string(), Style::default()));
    lines.push(kv("pr open", pr_open.to_string(), Style::default()));
    lines.push(kv("shipped", shipped.to_string(), Style::default().fg(Color::Green)));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("P next project  enter opens a card", md::dim())));
    lines
}

fn draw_permit_detail(frame: &mut Frame, area: Rect, row: &Row) {
    let text = if matches!(row.permit_kind.as_deref(), Some("question" | "ask")) {
        " question "
    } else {
        " permit "
    };
    let title = Line::from(Span::styled(
        text,
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    let block = chrome(title, false);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut text = row.detail.clone().unwrap_or_default();
    if !row.ask_options.is_empty() {
        text.push_str("\n\n");
        for (index, label) in row.ask_options.iter().enumerate() {
            text.push_str(&format!("{}. {}\n", index + 1, label));
        }
    }
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
}

fn tab_header(selected: usize, width: usize) -> (Line<'static>, Line<'static>) {
    let mut tabs = Vec::new();
    let mut rule = Vec::new();
    for (index, name) in SECTIONS.iter().enumerate() {
        if index > 0 {
            tabs.push(Span::raw(" "));
            rule.push(Span::styled("─", md::dim()));
        }
        let label = format!(" {name} ");
        let width_of = label.chars().count();
        if index == selected {
            tabs.push(Span::styled(
                label,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
                    .add_modifier(Modifier::REVERSED),
            ));
            rule.push(Span::styled("━".repeat(width_of), Style::default().fg(Color::Cyan)));
        } else {
            tabs.push(Span::styled(label, md::dim()));
            rule.push(Span::styled("─".repeat(width_of), md::dim()));
        }
    }
    let used: usize = rule.iter().map(|span| span.content.chars().count()).sum();
    if width > used {
        rule.push(Span::styled("─".repeat(width - used), md::dim()));
    }
    (Line::from(tabs), Line::from(rule))
}

struct Pane {
    lines: Vec<Line<'static>>,
    cursor: Option<u16>,
}

/// Facts, plan, and rest scroll by line. Jobs and talk follow a cursor, and
/// the pane moves only far enough to keep that cursor on screen.
fn section_scroll(app: &mut App, cursor: Option<u16>, height: u16, lines: usize) -> u16 {
    let index = app.section.index();
    let max = lines.saturating_sub(height as usize) as u16;
    let top = if matches!(app.section, Section::Jobs | Section::Talk) && app.follow_cursor {
        reveal(app.scroll[index], cursor.unwrap_or(0), height)
    } else {
        app.scroll[index]
    };
    let top = top.min(max);
    app.scroll[index] = top;
    app.follow_cursor = false;
    top
}

fn reveal(top: u16, line: u16, height: u16) -> u16 {
    if height == 0 {
        return 0;
    }
    if line < top {
        line
    } else if line >= top.saturating_add(height) {
        line + 1 - height
    } else {
        top
    }
}

fn card_title(app: &App) -> Line<'static> {
    match app.card.as_ref() {
        Some(card) => Line::from(vec![
            Span::raw(" "),
            Span::styled(
                human_state(&card.state),
                state_style(&card.state).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("  {} ", clip(&card.title, 48))),
        ]),
        None => Line::from(" card "),
    }
}

fn card_pane(app: &App, width: usize) -> Pane {
    let Some(card) = app.card.as_ref() else {
        return present(
            vec![Line::from(Span::styled("enter opens the card here", md::dim()))],
            None,
            width,
        );
    };
    let (lines, cursor) = match app.section {
        Section::Facts => (facts_lines(card), None),
        Section::Plan => (plan_lines(app, card), None),
        Section::Jobs => jobs_lines(app, card),
        Section::Talk => talk_lines(app, card),
        Section::Rest => (rest_lines(card), None),
    };
    present(lines, cursor, width)
}

fn present(lines: Vec<Line<'static>>, cursor: Option<usize>, width: usize) -> Pane {
    let mut out = Vec::new();
    let mut mapped = None;
    for (index, line) in lines.into_iter().enumerate() {
        let wrapped = if width == 0 { vec![line] } else { md::wrap_line(line, width) };
        if cursor == Some(index) {
            mapped = Some(out.len() as u16);
        }
        if wrapped.is_empty() {
            out.push(Line::from(""));
        } else {
            out.extend(wrapped);
        }
    }
    if out.is_empty() {
        out.push(Line::from(""));
    }
    Pane { lines: out, cursor: mapped }
}

fn kv(label: &str, value: impl Into<String>, value_style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<10}"), md::dim()),
        Span::styled(value.into(), value_style),
    ])
}

fn short_time(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('Z');
    let Some((date, time)) = trimmed.split_once('T').or_else(|| trimmed.split_once(' ')) else {
        return raw.to_string();
    };
    let clock = time.split('.').next().unwrap_or(time);
    let hm = clock.get(..5).unwrap_or(clock);
    format!("{date} {hm}")
}

fn facts_lines(card: &keel_wire::CardSnap) -> Vec<Line<'static>> {
    let mut lines = vec![
        kv("state", human_state(&card.state), state_style(&card.state)),
        kv("id", card.id.clone(), md::dim()),
    ];
    if let Some(project) = card.project.as_deref() {
        lines.push(kv("project", format!("#{project}"), Style::default()));
    }
    lines.push(kv("source", card.source.clone(), Style::default()));
    lines.push(kv("created", short_time(&card.created_at), Style::default()));
    lines.push(kv("updated", short_time(&card.updated_at), md::dim()));
    if let Some(repo) = card.repo.as_deref() {
        lines.push(kv("repo", repo.to_string(), Style::default()));
    }
    if let Some(branch) = card.target_branch.as_deref() {
        lines.push(kv("branch", branch.to_string(), Style::default().fg(Color::Cyan)));
    }
    if !card.kind.is_empty() && card.kind != "code" {
        lines.push(kv("kind", card.kind.clone(), Style::default()));
    }
    if let Some(link) = card.link.as_deref() {
        lines.push(kv("link", link.to_string(), Style::default().fg(Color::Blue)));
    }
    if let Some(url) = card.pr_url.as_deref() {
        lines.push(kv("pr", url.to_string(), Style::default().fg(Color::Blue)));
    }
    if let Some(fixer) = card.fixer.as_deref() {
        lines.push(kv("fixer", fixer.to_string(), Style::default()));
    }
    if let Some(path) = card.integrate_worktree.as_deref() {
        lines.push(kv("worktree", path.to_string(), md::dim()));
    }
    if let Some(reason) = card.drop_reason.as_deref() {
        lines.push(kv("skipped", reason.to_string(), md::dim()));
    }
    if let Some(word) = card.drop_word.as_deref() {
        lines.push(kv("drop", format!("type {word}"), Style::default().fg(Color::Yellow)));
    }
    if let Some(note) = card.file_note.as_deref().filter(|text| !text.is_empty()) {
        lines.push(Line::from(""));
        lines.extend(md::render(note));
    }
    for row in &card.failures {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("failed  {}", row.title),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
        lines.extend(md::render(&row.text));
    }
    for row in &card.results {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("result  {}", row.title),
            Style::default().fg(Color::Green),
        )));
        lines.extend(md::render(&row.text));
    }
    lines
}

fn plan_lines(app: &App, card: &keel_wire::CardSnap) -> Vec<Line<'static>> {
    if let Some(plan) = app.plan.as_ref().filter(|plan| plan.id == card.id) {
        return render_plan(
            &plan.summary,
            &plan.sections,
            &plan.open_points,
            plan.rev,
            card.plan_rev,
        );
    }
    if !card.has_plan {
        return vec![Line::from(Span::styled("no plan yet", md::dim()))];
    }
    render_plan(&card.summary, &card.sections, &card.open_points, card.plan_rev, card.plan_rev)
}

fn render_plan(
    summary: &str,
    sections: &[keel_wire::Section],
    points: &[keel_wire::Point],
    rev: i64,
    current: i64,
) -> Vec<Line<'static>> {
    let rev_style = if rev == current { md::dim() } else { Style::default().fg(Color::Yellow) };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("rev {rev}"), rev_style),
        Span::styled(format!("  of {current}"), md::dim()),
    ])];
    if rev != current {
        lines.push(Line::from(Span::styled("P returns to the current revision", md::dim())));
    } else if rev > 1 {
        lines.push(Line::from(Span::styled("p previous revision", md::dim())));
    }
    if !summary.trim().is_empty() {
        lines.push(Line::from(""));
        lines.extend(md::render(summary));
    }
    for section in sections {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("▸ ", Style::default().fg(Color::Cyan)),
            Span::styled(
                section.heading.clone(),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
        ]));
        if !section.body.trim().is_empty() {
            lines.extend(md::render(&section.body));
        }
    }
    let open: Vec<_> = points.iter().filter(|point| point.status == "open").collect();
    if !open.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "▸ open",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )));
        for point in open {
            lines.extend(md::render(&format!("- {}", point.text)));
        }
    }
    lines
}

fn shown_job_count(card: &keel_wire::CardSnap) -> usize {
    if card.jobs.is_empty() {
        card.plan_jobs.len()
    } else {
        card.jobs.len()
    }
}

fn jobs_lines(app: &App, card: &keel_wire::CardSnap) -> (Vec<Line<'static>>, Option<usize>) {
    if card.jobs.is_empty() {
        if card.plan_jobs.is_empty() {
            return (vec![Line::from(Span::styled("no jobs", md::dim()))], None);
        }
        return planned_job_lines(app, card);
    }
    let mut lines = Vec::new();
    let mut cursor = None;
    for (index, job) in card.jobs.iter().enumerate() {
        if index > 0 {
            lines.push(Line::from(Span::styled("  · · ·", md::dim())));
        }
        if index == app.job_cursor {
            cursor = Some(lines.len());
        }
        let bar = if index == app.job_cursor { "▌ " } else { "  " };
        let bar_style =
            if index == app.job_cursor { Style::default().fg(Color::Cyan) } else { md::dim() };
        let mut spans = vec![
            Span::styled(bar, bar_style),
            Span::styled(format!("{:<12}", human_state(&job.state)), state_style(&job.state)),
            Span::styled(format!(" {}  ", job.kind), md::dim()),
            Span::styled(job.title.clone(), Style::default()),
        ];
        let mut hints = Vec::new();
        if job.can_accept {
            hints.push("a accept");
        }
        if job.can_fix {
            hints.push("F fix");
        }
        if job.can_return {
            hints.push("b return");
        }
        if !hints.is_empty() {
            spans.push(Span::styled(format!("  {}", hints.join("  ")), md::dim()));
        }
        lines.push(Line::from(spans));
        if let Some(outcome) = job.outcome.as_deref().filter(|text| !text.is_empty()) {
            lines.extend(indent_lines(md::render(outcome), 4));
        }
        if let Some(failure) = job.failure.as_deref().filter(|text| !text.is_empty()) {
            lines.extend(indent_lines(
                vec![Line::from(Span::styled(
                    failure.to_string(),
                    Style::default().fg(Color::Red),
                ))],
                4,
            ));
        }
        if index == app.job_cursor {
            if let Some((_, review)) = app.reviews.iter().find(|(id, _)| id == &job.id) {
                lines.push(indent_line(
                    Line::from(Span::styled(
                        review.verdict.clone(),
                        verdict_style(&review.verdict),
                    )),
                    4,
                ));
                if !review.summary.is_empty() {
                    lines.extend(indent_lines(md::render(&review.summary), 4));
                }
                if !review.findings.is_empty() {
                    lines.extend(indent_lines(md::render(&review.findings), 4));
                }
                if !review.residual.is_empty() {
                    lines.push(indent_line(
                        Line::from(vec![
                            Span::styled("residual  ", md::dim()),
                            Span::raw(review.residual.clone()),
                        ]),
                        4,
                    ));
                }
                if !review.base.is_empty() || !review.head.is_empty() {
                    lines.push(indent_line(
                        Line::from(Span::styled(
                            format!("{}..{}", review.base, review.head),
                            md::dim(),
                        )),
                        4,
                    ));
                }
                if !review.stat.is_empty() {
                    lines.extend(indent_lines(diff_lines(&review.stat), 4));
                }
            }
        }
    }
    (lines, cursor)
}

/// Plan-review jobs have no database row yet. They are listed, not acted on.
fn planned_job_lines(app: &App, card: &keel_wire::CardSnap) -> (Vec<Line<'static>>, Option<usize>) {
    let mut lines = Vec::new();
    let mut cursor = None;
    for (index, job) in card.plan_jobs.iter().enumerate() {
        if index > 0 {
            lines.push(Line::from(Span::styled("  · · ·", md::dim())));
        }
        if index == app.job_cursor {
            cursor = Some(lines.len());
        }
        let bar = if index == app.job_cursor { "▌ " } else { "  " };
        let bar_style =
            if index == app.job_cursor { Style::default().fg(Color::Cyan) } else { md::dim() };
        let nest = if job.parent_id.is_some() { "  " } else { "" };
        let mut spans = vec![
            Span::styled(bar, bar_style),
            Span::styled(nest, md::dim()),
            Span::styled(format!("{:<12}", "planned"), md::dim()),
            Span::styled(format!(" {}  ", job.kind), md::dim()),
            Span::styled(job.title.clone(), Style::default()),
        ];
        if job.container {
            spans.push(Span::styled("  container", md::dim()));
        }
        lines.push(Line::from(spans));
        if !job.acceptance.trim().is_empty() {
            lines.extend(indent_lines(md::render(&job.acceptance), 4));
        }
    }
    (lines, cursor)
}

fn verdict_style(verdict: &str) -> Style {
    let text = verdict.to_ascii_lowercase();
    if text.contains("approve") || text == "pass" {
        Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
    } else if text.contains("request") || text.contains("reject") || text.contains("fail") {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    }
}

fn talk_lines(app: &App, card: &keel_wire::CardSnap) -> (Vec<Line<'static>>, Option<usize>) {
    let blocks = talk_blocks(card);
    if blocks.is_empty() {
        let text = if card.comment_open { "n comments" } else { "nothing in the thread" };
        return (vec![Line::from(Span::styled(text, md::dim()))], None);
    }
    let mut lines = Vec::new();
    let mut cursor = None;
    for (index, block) in blocks.iter().enumerate() {
        if index == app.talk_cursor {
            cursor = Some(lines.len());
        }
        let on = index == app.talk_cursor;
        match block {
            Thread::Body => lines.extend(cursor_block(md::render(&card.body), on)),
            Thread::Wait => lines.extend(cursor_block(
                vec![Line::from(Span::styled(
                    card.pane_wait.clone().unwrap_or_default(),
                    Style::default().fg(Color::Yellow),
                ))],
                on,
            )),
            Thread::Question { part } => {
                if let Some(question) = card.ask.as_ref().and_then(|ask| ask.parts.get(*part)) {
                    let title = format!("Question {}: {}", part + 1, question.header);
                    lines.push(marked(
                        vec![Span::styled(
                            title,
                            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                        )],
                        on,
                    ));
                    if !question.body.trim().is_empty() {
                        lines.extend(indent_lines(md::render(&question.body), 2));
                    }
                    if question.multi {
                        lines.push(Line::from(Span::styled("  select any", md::dim())));
                    }
                }
            }
            Thread::Option { part, label, .. } => {
                let picked = app
                    .picks
                    .get(*part)
                    .is_some_and(|picks| picks.iter().any(|pick| pick == label));
                let box_style = if picked { Style::default().fg(Color::Green) } else { md::dim() };
                let option =
                    card.ask.as_ref().and_then(|ask| ask.parts.get(*part)).and_then(|question| {
                        question.options.iter().position(|option| &option.label == label)
                    });
                let number = option.map(|index| index + 1).unwrap_or(0);
                lines.push(marked(
                    vec![
                        Span::styled(if picked { "[x] " } else { "[ ] " }, box_style),
                        Span::raw(format!("{number}. ")),
                        Span::raw(label.clone()),
                    ],
                    on,
                ));
                if let Some(option) =
                    card.ask.as_ref().and_then(|ask| ask.parts.get(*part)).and_then(|question| {
                        question.options.iter().find(|option| &option.label == label)
                    })
                {
                    if !option.description.trim().is_empty() {
                        lines.extend(indent_lines(md::render(&option.description), 5));
                    }
                    if !option.preview.trim().is_empty() {
                        lines.extend(indent_lines(
                            vec![Line::from(Span::styled(option.preview.clone(), md::dim()))],
                            5,
                        ));
                    }
                }
            }
            Thread::Other { part } => {
                let text = app.others.get(*part).map(String::as_str).unwrap_or("");
                lines.push(marked(
                    vec![Span::styled("other  ", md::dim()), Span::raw(text.to_string())],
                    on,
                ));
            }
            Thread::Notes => lines.push(marked(
                vec![Span::styled("notes  ", md::dim()), Span::raw(app.notes.clone())],
                on,
            )),
            Thread::Turn(index) => {
                if let Some(turn) = card.turns.get(*index) {
                    let who =
                        if turn.dim { format!("{}  closed", turn.who) } else { turn.who.clone() };
                    let who_style = if turn.dim {
                        md::dim()
                    } else {
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                    };
                    lines.push(marked(vec![Span::styled(who, who_style)], on));
                    if !turn.text.is_empty() {
                        lines.extend(indent_lines(md::render(&turn.text), 2));
                    }
                }
            }
            Thread::Message(index) => {
                if let Some(message) = card.messages.get(*index) {
                    let note =
                        message.note.as_deref().filter(|text| !text.is_empty()).unwrap_or("");
                    let mut spans = vec![Span::styled(
                        format!("{:<10}", human_state(&message.state)),
                        state_style(&message.state),
                    )];
                    if !note.is_empty() && note != message.state {
                        spans.push(Span::styled(format!("{note}  "), md::dim()));
                    }
                    spans.push(Span::styled(message.recipient.clone(), md::dim()));
                    lines.push(marked(spans, on));
                    if !message.text.is_empty() {
                        lines.extend(indent_lines(md::render(&message.text), 2));
                    }
                }
            }
        }
    }
    (lines, cursor)
}

fn rest_lines(card: &keel_wire::CardSnap) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if card.has_plan && !card.body.is_empty() {
        lines.extend(md::render(&card.body));
    }
    if let Some(note) = card.ops_note.as_deref().filter(|text| !text.is_empty()) {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.extend(md::render(note));
    }
    if card.state == "awaiting_approval" && !card.needs.is_empty() {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            "NEEDS YOU",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )));
        for step in &card.needs {
            lines.push(Line::from(Span::styled(
                format!("  {}", step.label),
                Style::default().fg(Color::Yellow),
            )));
            lines.push(Line::from(Span::styled(
                format!("    run: {}", step.command),
                Style::default(),
            )));
            if !step.check.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("    check: {}", step.check),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        lines.push(Line::from(Span::styled(
            "  R done, retry (no note)",
            Style::default().fg(Color::Cyan),
        )));
    }
    if let Some(diff) = card.diff.as_deref().filter(|text| !text.is_empty()) {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.extend(diff_lines(diff));
    }
    if lines.is_empty() {
        vec![Line::from(Span::styled("nothing else on this card", md::dim()))]
    } else {
        lines
    }
}

fn diff_lines(text: &str) -> Vec<Line<'static>> {
    text.lines()
        .map(|line| {
            let style = if line.starts_with("@@")
                || line.starts_with("diff ")
                || line.starts_with("index ")
            {
                Style::default().fg(Color::Cyan)
            } else if (line.starts_with('+') && !line.starts_with("+++")) || line.starts_with("+++")
            {
                if line.starts_with("+++") {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default().fg(Color::Green)
                }
            } else if line.starts_with("---") {
                Style::default().fg(Color::DarkGray)
            } else if line.starts_with('-') {
                Style::default().fg(Color::Red)
            } else {
                md::dim()
            };
            Line::from(Span::styled(line.to_string(), style))
        })
        .collect()
}

fn indent_lines(lines: Vec<Line<'static>>, n: usize) -> Vec<Line<'static>> {
    lines.into_iter().map(|line| indent_line(line, n)).collect()
}

fn indent_line(mut line: Line<'static>, n: usize) -> Line<'static> {
    line.spans.insert(0, Span::raw(" ".repeat(n)));
    line
}

fn cursor_block(lines: Vec<Line<'static>>, on: bool) -> Vec<Line<'static>> {
    let lines = if lines.is_empty() { vec![Line::from("")] } else { lines };
    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| marked(line.spans, on && index == 0))
        .collect()
}

fn marked(spans: Vec<Span<'static>>, on: bool) -> Line<'static> {
    let mark = if on { "▌ " } else { "  " };
    let style = if on { Style::default().fg(Color::Cyan) } else { md::dim() };
    let mut all = vec![Span::styled(mark, style)];
    all.extend(spans);
    Line::from(all)
}

fn draw_prompt(frame: &mut Frame, app: &App, edit: &Edit, area: Rect) {
    let hint = match edit {
        Edit::Search => "enter keeps   esc clears".into(),
        Edit::Drop { expected } => format!("type {expected}   enter sends   esc cancels"),
        Edit::Repo { branch_field, .. } => {
            if *branch_field {
                "branch   tab switches   enter sends   esc cancels".into()
            } else {
                "repo   tab switches   enter sends   esc cancels".into()
            }
        }
        _ => "ctrl-s sends   enter is a new line   esc cancels".into(),
    };
    let block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                format!(" {} ", edit.title()),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(hint, md::dim()),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(app.buffer.as_str()).wrap(Wrap { trim: false }), inner);
    if let Some((x, y)) = caret(&app.buffer, inner) {
        frame.set_cursor_position((x, y));
    }
}

fn caret(text: &str, area: Rect) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let width = area.width as usize;
    let mut row = 0usize;
    let mut col = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        if col >= width {
            row += 1;
            col = 0;
        }
        col += 1;
    }
    if col >= width {
        row += 1;
        col = 0;
    }
    let row = row.min(area.height as usize - 1);
    let col = col.min(area.width as usize - 1);
    Some((area.x + col as u16, area.y + row as u16))
}

fn status_line(app: &App, width: usize) -> Line<'static> {
    if app.view == View::Calendar {
        return app.calendar.status_line(width);
    }
    if app.view == View::Home {
        let mode = match &app.mode {
            Mode::Normal => "HOME",
            Mode::Confirm { .. } => "CONFIRM",
            Mode::Help => "HELP",
            Mode::Edit(_) => "EDIT",
        };
        let hints = match &app.mode {
            Mode::Help => "j/k scroll  esc closes".to_string(),
            Mode::Edit(_) => "ctrl-s  esc".to_string(),
            Mode::Confirm { prompt, .. } => prompt.clone(),
            Mode::Normal if width < 78 => {
                "j/k · enter · 1-6 · tab · r · M · ? · q".to_string()
            }
            Mode::Normal => "j/k move  enter open  1-6 jump  tab attention  i file  r refresh  M modes  ? help  q quit".to_string(),
        };
        let bar = Style::default().bg(Color::DarkGray).fg(Color::White);
        let hint_style = Style::default().bg(Color::DarkGray).fg(Color::Gray);
        let mode_style = match &app.mode {
            Mode::Confirm { .. } => Style::default().fg(Color::Yellow).add_modifier(Modifier::REVERSED),
            Mode::Help => Style::default().add_modifier(Modifier::REVERSED),
            Mode::Edit(_) | Mode::Normal => Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED),
        };
        let mut spans = vec![Span::styled(format!(" {mode} "), mode_style)];
        if let Some(host) = app.options.host_label() {
            spans.push(Span::styled(
                format!(" remote:{host} "),
                Style::default().fg(Color::Yellow),
            ));
        }
        if app.message.is_empty() {
            spans.push(Span::styled(format!(" {hints}"), hint_style));
        } else {
            spans.push(Span::styled(format!(" {}", clip(&app.message, 80)), bar));
            spans.push(Span::styled(format!("  {hints}"), hint_style));
        }
        pad_line(&mut spans, width, bar);
        return Line::from(spans);
    }
    let mode = match &app.mode {
        Mode::Normal => match app.focus {
            Focus::List => "LIST",
            Focus::Card => "CARD",
        },
        Mode::Confirm { .. } => "CONFIRM",
        Mode::Help => "HELP",
        Mode::Edit(_) => "EDIT",
    };
    let hints = match (&app.mode, app.focus, app.section) {
        (Mode::Help, _, _) => "j/k scroll  esc closes",
        (Mode::Edit(_), _, _) => "ctrl-s  esc",
        (Mode::Confirm { prompt, .. }, _, _) => prompt.as_str(),
        (Mode::Normal, Focus::List, _)
            if app.rows.get(app.selected).is_some_and(|row| row.permit_kind.is_some()) =>
        {
            "y allow  n deny  A always  enter card  ? help"
        }
        (Mode::Normal, Focus::List, _) => {
            "j/k  enter card  / search  i file  f filter  M modes  ? help  q quit"
        }
        (Mode::Normal, Focus::Card, Section::Jobs) => {
            "[ ] section  j/k job  ctrl-d/u scroll  a accept  A all  F fix  b return  esc list"
        }
        (Mode::Normal, Focus::Card, Section::Talk) => {
            "[ ] section  j/k  ctrl-d/u scroll  space  s send  c compose  n comment"
        }
        (Mode::Normal, Focus::Card, Section::Plan) => {
            "[ ] section  j/k  ctrl-d/u scroll  p older  P current  n comment"
        }
        (Mode::Normal, Focus::Card, _) => {
            "[ ] section  j/k  ctrl-d/u scroll  n comment  d drop  e repo  ? help"
        }
    };
    let bar = Style::default().bg(Color::DarkGray).fg(Color::White);
    let hint_style = Style::default().bg(Color::DarkGray).fg(Color::Gray);
    let mode_style = match &app.mode {
        Mode::Confirm { .. } => Style::default().fg(Color::Yellow).add_modifier(Modifier::REVERSED),
        Mode::Help => Style::default().add_modifier(Modifier::REVERSED),
        Mode::Edit(_) | Mode::Normal => {
            Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED)
        }
    };
    let mut spans = vec![Span::styled(format!(" {mode} "), mode_style)];
    if let Some(host) = app.options.host_label() {
        spans.push(Span::styled(
            format!(" remote:{host} "),
            Style::default().fg(Color::Yellow),
        ));
    }
    if app.message.is_empty() {
        spans.push(Span::styled(format!(" {hints}"), hint_style));
    } else {
        spans.push(Span::styled(format!(" {}", clip(&app.message, 80)), bar));
        spans.push(Span::styled(format!("  {hints}"), hint_style));
    }
    pad_line(&mut spans, width, bar);
    Line::from(spans)
}

const HELP: &str = "\
home
  j k     move in modes or needs you
  enter   open the selected mode or card
  1-6     jump to Board, Projects, Calendar, Orchestrator chat, Flash, Serial
  tab     switch between modes and needs you (h/l also)
  b n     board all / needs you
  i       file a card
  r       refresh or reconnect
  H       return to home from any mode
  M       modes menu (0 or 7 opens home)
  *       toggle seasonal visuals
  ?       this help
  q       quit

list
  j k     move
  enter   open the card in the pane
  i       file a card
  /       search titles. enter keeps it, esc clears it
  f       all / needs you / plan review / feedback
  P       one project at a time, then quick, then all; the pane shows the project
  *       toggle seasonal visuals
  a       approve a plan, or apply a ready dry-run
  x       reject a dry-run
  d       drop (the prompt shows the word)
  M       modes menu: board, projects, calendar, orchestrator chat, flash, serial, home
  m       merge locally (asks first, nothing is pushed)
  y n A   permit
  1-9     one question
  r       refresh or reconnect
  < >     list width (shift-left/right also works)
  shift←→ list width in list or card
  tab     card

card
  [ ]     section
  j k     scroll, or move the job / thread cursor
  ctrl-d  scroll down inside a tall section
  ctrl-u  scroll up inside a tall section
  pgdn    page down
  pgup    page up
  n       comment
  e       repo and branch, when the card has none
  a       accept the selected job, otherwise approve
  A       accept every ready job. A selected permit still takes A as always
  F       send a review back
  b       send a manual job back
  s       edit and send the draft under the cursor
  D       discard the draft under the cursor (asks first)
  c       new message, when the card has a recipient
  C       resolve a pull-request conflict (asks first; this can push)
  R       retry a waiting needs step (asks first)
  S       start planning an inbox card (asks first)
  W       close the first open note; approve waits on open notes (asks first)
  p P     older plan / current plan
  M       modes menu
  space   toggle a question option
  ctrl-s  send the answer, or the text you are typing
  esc     back to the list

flash view
  t target  l layout  p/P port  b baud  d dry-run  o reopen monitor
  r refresh  enter/s flash (confirms)  M modes  esc back

serial view
  v mode  t timestamps  a autoscroll  space pause  x clear  w save log
  / filter  i send line  s raw send  e eol  D DTR  R RTS  ! reset  o connect
  p port  b baud  M modes  esc back

The browser board is still there. This screen is the one to use.
";

/// The loaded card, when the list now shows a different state or time.
/// Unchanged rows are not fetched again on the one-second poll.
fn stale_open_card(app: &App) -> Option<String> {
    let card = app.card.as_ref()?;
    let row = app.cache.items.iter().find(|item| item.id == card.id)?;
    if row.state != card.state || row.updated_at != card.updated_at {
        Some(card.id.clone())
    } else {
        None
    }
}

fn apply_board(app: &mut App, board: keel_wire::BoardSnap) {
    let previous = app.rows.get(app.selected).map(|row| (row.kind, row.id.clone()));
    app.cache = BoardCache {
        items: board.items,
        permits: board.permits,
        plan_review: board.plan_review,
        feedback: board.feedback,
    };
    app.rows = scoped_rows(&app.cache, app.filter, &app.query, app.scope.as_deref());
    app.selected = restored_index(&app.rows, previous);
}

fn in_scope(item: &keel_wire::BoardRow, scope: &str) -> bool {
    if scope == crate::project::QUICK {
        return crate::project::is_quick(item.project.as_deref());
    }
    item.project.as_deref() == Some(scope)
}

/// `visible_rows` over the cards of one project, with their permits.
fn scoped_rows(cache: &BoardCache, filter: Filter, query: &str, scope: Option<&str>) -> Vec<Row> {
    let Some(scope) = scope else {
        return visible_rows(cache, filter, query);
    };
    let items: Vec<keel_wire::BoardRow> =
        cache.items.iter().filter(|item| in_scope(item, scope)).cloned().collect();
    let kept = |id: &str| items.iter().any(|item| item.id == id);
    let scoped = BoardCache {
        permits: cache
            .permits
            .iter()
            .filter(|permit| kept(permit.item_id.as_deref().unwrap_or(&permit.id)))
            .cloned()
            .collect(),
        plan_review: cache.plan_review.iter().filter(|id| kept(id)).cloned().collect(),
        feedback: cache.feedback.iter().filter(|row| kept(&row.item_id)).cloned().collect(),
        items,
    };
    visible_rows(&scoped, filter, query)
}

/// Project files first, then other tags on the board, then `quick`.
fn project_order(files: &[String], items: &[keel_wire::BoardRow]) -> Vec<String> {
    let mut order: Vec<String> = files.to_vec();
    let mut tags: Vec<String> = items
        .iter()
        .filter_map(|item| item.project.clone())
        .filter(|tag| !crate::project::is_quick(Some(tag)) && !order.contains(tag))
        .collect();
    tags.sort();
    tags.dedup();
    order.extend(tags);
    order.push(crate::project::QUICK.to_string());
    order
}

/// Project files first, then other tags on the board, then `quick`, then every project.
fn next_scope(current: Option<&str>, files: &[String], items: &[keel_wire::BoardRow]) -> Option<String> {
    let order = project_order(files, items);
    match current {
        None => order.first().cloned(),
        Some(current) => {
            let at = order.iter().position(|name| name == current);
            at.and_then(|index| order.get(index + 1).cloned())
        }
    }
}

fn visible_rows(cache: &BoardCache, filter: Filter, query: &str) -> Vec<Row> {
    let items = match filter {
        Filter::All => {
            let mut items = cache.items.clone();
            items.sort_by(|left, right| {
                render::attention_rank(row_facts(left))
                    .cmp(&render::attention_rank(row_facts(right)))
                    .then_with(|| right.updated_at.cmp(&left.updated_at))
            });
            items.into_iter().map(|item| item_row(&item, None)).collect()
        }
        Filter::NeedsYou => {
            let item_permits: Vec<&str> = cache
                .permits
                .iter()
                .filter(|permit| permit.kind == keel_wire::TargetKind::Item)
                .map(|permit| permit.id.as_str())
                .collect();
            let mut items: Vec<keel_wire::BoardRow> = cache
                .items
                .iter()
                .filter(|item| {
                    needs_you(item) || item_permits.contains(&item.id.as_str())
                })
                .cloned()
                .collect();
            items.sort_by(|left, right| {
                render::attention_rank(row_facts(left))
                    .cmp(&render::attention_rank(row_facts(right)))
                    .then_with(|| right.updated_at.cmp(&left.updated_at))
            });
            items.into_iter().map(|item| item_row(&item, None)).collect()
        }
        Filter::PlanReview => cache
            .plan_review
            .iter()
            .filter_map(|id| cache.items.iter().find(|item| &item.id == id))
            .map(|item| item_row(item, None))
            .collect(),
        Filter::Feedback => {
            let mut rows: Vec<Row> = cache
                .feedback
                .iter()
                .filter_map(|row| {
                    cache
                        .items
                        .iter()
                        .find(|item| item.id == row.item_id)
                        .map(|item| item_row(item, Some(row.job_id.clone())))
                })
                .collect();
            for item in &cache.items {
                if item.state != "awaiting_approval" {
                    continue;
                }
                if rows.iter().any(|row| row.id == item.id) {
                    continue;
                }
                rows.push(item_row(item, None));
            }
            rows
        }
    };
    let mut items = place_permits(items, &cache.permits);
    let needle = query.trim();
    if !needle.is_empty() {
        items.retain(|row| title_matches(&row.title, needle));
    }
    items
}

fn title_matches(title: &str, needle: &str) -> bool {
    title.to_lowercase().contains(&needle.to_lowercase())
}

fn needs_you(item: &keel_wire::BoardRow) -> bool {
    render::attention_rank(row_facts(item)) <= 4
        || item.state == "revision_requested"
        || item.jobs.iter().any(|job| {
            job.can_accept
                || job.can_fix
                || job.can_return
                || job.state == "feedback_pending"
                || job.state == "awaiting_accept"
                || (job.kind == "manual" && job.state == "queued")
        })
}

fn row_facts(item: &keel_wire::BoardRow) -> RankFacts<'_> {
    RankFacts {
        state: &item.state,
        has_question: item.has_question,
        has_pane_wait: item.pane_wait.is_some(),
        job_waiting_accept: item.jobs.iter().any(|job| job.can_accept),
    }
}

fn item_row(item: &keel_wire::BoardRow, focus_job: Option<String>) -> Row {
    let rank = render::attention_rank(row_facts(item));
    let mark = if rank == 0 {
        '!'
    } else if (1..=4).contains(&rank) {
        '*'
    } else {
        ' '
    };
    let detail = item.latest.clone().or_else(|| item.note.clone()).or_else(|| item.reason.clone());
    Row {
        kind: Kind::Item,
        id: item.id.clone(),
        card_id: Some(item.id.clone()),
        state: item.state.clone(),
        title: item.title.clone(),
        mark,
        stop: render::stop_name(&item.state),
        detail,
        permit_kind: None,
        ask_options: Vec::new(),
        ops_ready: item.ops_ready,
        drop_word: item.drop_word.clone(),
        pr_url: item.pr_url.clone(),
        focus_job,
    }
}

fn place_permits(mut rows: Vec<Row>, permits: &[keel_wire::PermitMark]) -> Vec<Row> {
    for permit in permits {
        if permit.kind == keel_wire::TargetKind::Item {
            if let Some(row) =
                rows.iter_mut().find(|row| row.kind == Kind::Item && row.id == permit.id)
            {
                row.permit_kind = Some(permit.permit_kind.clone());
                row.ask_options = permit.options.clone();
                row.detail = Some(permit.text.clone());
                if row.mark == ' ' {
                    row.mark = '*';
                }
            }
            continue;
        }
        let row = permit_row(permit);
        if let Some(parent) = permit.item_id.as_deref() {
            if let Some(pos) =
                rows.iter().position(|row| row.kind == Kind::Item && row.id == parent)
            {
                let mut at = pos + 1;
                while at < rows.len()
                    && rows[at].kind == Kind::Job
                    && rows[at].card_id.as_deref() == Some(parent)
                {
                    at += 1;
                }
                rows.insert(at, row);
                continue;
            }
        }
        rows.push(row);
    }
    rows
}

fn permit_row(permit: &keel_wire::PermitMark) -> Row {
    let word = if permit.permit_kind == "ask" { "question" } else { "permit" };
    Row {
        kind: Kind::Job,
        id: permit.id.clone(),
        card_id: permit.item_id.clone(),
        state: word.into(),
        title: first_line(&permit.text),
        mark: '*',
        stop: None,
        detail: Some(permit.text.clone()),
        permit_kind: Some(permit.permit_kind.clone()),
        ask_options: permit.options.clone(),
        ops_ready: false,
        drop_word: None,
        pr_url: None,
        focus_job: Some(permit.id.clone()),
    }
}

fn restored_index(rows: &[Row], previous: Option<(Kind, String)>) -> usize {
    if rows.is_empty() {
        return 0;
    }
    previous
        .and_then(|(kind, id)| rows.iter().position(|row| row.kind == kind && row.id == id))
        .unwrap_or(0)
        .min(rows.len() - 1)
}

fn apply_frame(app: &mut App, response: keel_wire::Response) {
    match response {
        keel_wire::Response::Pong
        | keel_wire::Response::FirmwareManifest(_)
        | keel_wire::Response::FirmwareChunk(_) => {}
        keel_wire::Response::Board(board) => apply_board(app, board),
        keel_wire::Response::Card(card) => {
            let changed = app.card.as_ref().is_none_or(|loaded| loaded.id != card.id);
            let previous_ask = app.card.as_ref().and_then(|loaded| loaded.ask.clone());
            // p/P holds an older revision. A new plan_rev makes that copy stale.
            let plan_moved = app
                .card
                .as_ref()
                .is_some_and(|loaded| loaded.id == card.id && loaded.plan_rev != card.plan_rev);
            if changed || plan_moved {
                app.plan = None;
            }
            if changed {
                app.reviews.clear();
                app.job_cursor = 0;
                app.talk_cursor = 0;
                app.scroll = [0; 5];
                app.follow_cursor = true;
            }
            if let Some(job) = app.pending_job.take() {
                if let Some(index) = card.jobs.iter().position(|row| row.id == job) {
                    app.job_cursor = index;
                    app.section = Section::Jobs;
                    app.review_pending = true;
                }
            }
            let parts = card.ask.as_ref().map(|ask| ask.parts.len()).unwrap_or(0);
            if changed || previous_ask != card.ask {
                reset_answer(app, parts);
            }
            app.card = Some(card);
        }
        keel_wire::Response::Plan(plan) => app.plan = Some(plan),
        keel_wire::Response::Review(review) => {
            app.reviews.retain(|(id, _)| id != &review.job_id);
            app.reviews.push((review.job_id.clone(), review));
        }
        keel_wire::Response::Done { detail, .. } => {
            app.message = one_line(&detail);
        }
        keel_wire::Response::Calendar(entries) => app.calendar.set_entries(entries),
    }
}

fn reset_answer(app: &mut App, parts: usize) {
    app.picks = vec![Vec::new(); parts];
    app.others = vec![String::new(); parts];
    app.notes.clear();
}

impl App {
    fn with_start(start: crate::config::TuiStart) -> Self {
        let mut app = Self::new();
        if matches!(start, crate::config::TuiStart::Home) {
            app.view = View::Home;
        }
        app
    }

    fn new() -> Self {
        Self {
            cache: BoardCache {
                items: Vec::new(),
                permits: Vec::new(),
                plan_review: Vec::new(),
                feedback: Vec::new(),
            },
            rows: Vec::new(),
            selected: 0,
            filter: Filter::All,
            query: String::new(),
            scope: None,
            show_project: false,
            focus: Focus::List,
            section: Section::Facts,
            mode: Mode::Normal,
            modes: None,
            buffer: String::new(),
            message: String::new(),
            card: None,
            plan: None,
            reviews: Vec::new(),
            job_cursor: 0,
            talk_cursor: 0,
            scroll: [0; 5],
            picks: Vec::new(),
            others: Vec::new(),
            notes: String::new(),
            pending_job: None,
            list_width: LIST_WIDTH,
            help_scroll: 0,
            follow_cursor: true,
            view_lines: 0,
            view_height: 0,
            review_pending: false,
            view: View::Board,
            calendar: CalendarState::new(),
            chat: None,
            chat_error: None,
            flash: FlashView::default(),
            serial: SerialView::default(),
            seasonal: SeasonalState::disabled(),
            home: HomeState::new(),
            return_view: View::Board,
            reopen_serial_after_flash: false,
            config: None,
            options: TuiOptions::default(),
            pending_effect: None,
            pending_chat_reply: None,
            pending_rpc: 0,
        }
    }

    fn resize_list(&mut self, delta: i16) {
        let next = (self.list_width as i16 + delta).clamp(LIST_MIN as i16, LIST_MAX as i16);
        self.list_width = next as u16;
        self.message = format!("list width {}", self.list_width);
    }

    fn mode_allows_poll(&self) -> bool {
        matches!(self.view, View::Home | View::Board)
            && matches!(self.mode, Mode::Normal | Mode::Help)
    }

    fn open_calendar(&mut self) -> Vec<Effect> {
        self.view = View::Calendar;
        self.calendar.open_effect()
    }

    fn open_chat(&mut self) -> Vec<Effect> {
        if self.options.remote() {
            self.message = "chat is local-only in remote TUI".into();
            return vec![];
        }
        self.view = View::Chat;
        vec![]
    }

    fn open_flash(&mut self) -> Vec<Effect> {
        if let Some(config) = self.config.clone() {
            self.flash.ensure(&config, &self.options);
        }
        if matches!(self.view, View::Home | View::Board) {
            self.return_view = self.view;
        }
        self.view = View::Flash;
        vec![]
    }

    fn open_serial(&mut self) -> Vec<Effect> {
        if let Some(config) = self.config.clone() {
            self.serial.ensure(&config, &self.options);
        }
        if matches!(self.view, View::Home | View::Board) {
            self.return_view = self.view;
        }
        self.view = View::Serial;
        vec![]
    }

    fn toggle_seasonal(&mut self) {
        let on = self.seasonal.toggle();
        self.message = if on {
            "seasonal visuals on".into()
        } else {
            "seasonal visuals off".into()
        };
    }

    fn can_open_modes(&self) -> bool {
        match self.view {
            View::Home => matches!(self.mode, Mode::Normal),
            View::Board => matches!(self.mode, Mode::Normal),
            View::Calendar => self.calendar.can_open_modes(),
            View::Chat => self.chat.as_ref().map_or(true, |chat| chat.can_open_modes()),
            View::Flash => self.flash.can_open_modes(),
            View::Serial => self.serial.can_open_modes(),
        }
    }

    fn open_modes(&mut self) {
        let selected = match self.view {
            View::Home => 6,
            View::Board if self.show_project => 1,
            View::Board => 0,
            View::Calendar => 2,
            View::Chat => 3,
            View::Flash => 4,
            View::Serial => 5,
        };
        self.modes = Some(ModesPanel::Main { selected });
    }

    fn project_choices(&self) -> Vec<Option<String>> {
        let files: Vec<String> = self.project_files().into_iter().map(|project| project.name).collect();
        let mut choices = vec![None];
        choices.extend(project_order(&files, &self.cache.items).into_iter().map(Some));
        choices
    }

    fn select_mode(&mut self, choice: ModeChoice) -> Vec<Effect> {
        match choice {
            ModeChoice::Board => {
                self.view = View::Board;
                vec![Effect::Refresh]
            }
            ModeChoice::Projects => {
                let choices = self.project_choices();
                let selected = self
                    .scope
                    .as_deref()
                    .and_then(|scope| choices.iter().position(|choice| choice.as_deref() == Some(scope)))
                    .unwrap_or(0);
                self.modes = Some(ModesPanel::Projects { selected });
                vec![]
            }
            ModeChoice::Calendar => {
                self.view = View::Calendar;
                self.calendar.open_effect()
            }
            ModeChoice::Chat => {
                if self.options.remote() {
                    self.view = View::Board;
                    self.message = "chat is local-only in remote TUI".into();
                    vec![]
                } else {
                    self.view = View::Chat;
                    vec![]
                }
            }
            ModeChoice::Flash => self.open_flash(),
            ModeChoice::Serial => self.open_serial(),
            ModeChoice::Home => {
                self.view = View::Home;
                self.focus = Focus::List;
                self.home.focus = HomeFocus::Modes;
                vec![]
            }
        }
    }

    fn home_open_mode(&mut self, choice: ModeChoice) -> Vec<Effect> {
        if choice == ModeChoice::Chat && self.options.remote() {
            self.message = "chat is local-only in remote TUI".into();
            return vec![];
        }
        self.select_mode(choice)
    }

    fn on_home_key(&mut self, key: Key) -> Vec<Effect> {
        let attention_len = visible_rows(&self.cache, Filter::NeedsYou, "").len();
        self.home.clamp_attention(attention_len);
        match key {
            Key::Up | Key::Char('k') => {
                match self.home.focus {
                    HomeFocus::Modes => {
                        let max = MODE_ENTRIES.len().min(6).saturating_sub(1);
                        self.home.mode_cursor = self.home.mode_cursor.min(max).saturating_sub(1);
                    }
                    HomeFocus::Attention => {
                        self.home.attention_cursor = self.home.attention_cursor.saturating_sub(1);
                    }
                }
                vec![]
            }
            Key::Down | Key::Char('j') => {
                match self.home.focus {
                    HomeFocus::Modes => {
                        let max = MODE_ENTRIES.len().min(6).saturating_sub(1);
                        self.home.mode_cursor = (self.home.mode_cursor + 1).min(max);
                    }
                    HomeFocus::Attention => {
                        if attention_len > 0 {
                            self.home.attention_cursor =
                                (self.home.attention_cursor + 1).min(attention_len - 1);
                        }
                    }
                }
                vec![]
            }
            Key::Tab | Key::BackTab => {
                if attention_len > 0 {
                    self.home.focus = match self.home.focus {
                        HomeFocus::Modes => HomeFocus::Attention,
                        HomeFocus::Attention => HomeFocus::Modes,
                    };
                }
                vec![]
            }
            Key::Char('h') | Key::Left => {
                self.home.focus = HomeFocus::Modes;
                vec![]
            }
            Key::Char('l') | Key::Right => {
                if attention_len > 0 {
                    self.home.focus = HomeFocus::Attention;
                }
                vec![]
            }
            Key::Enter | Key::Char('o') => match self.home.focus {
                HomeFocus::Modes => {
                    let index = self.home.mode_cursor.min(MODE_ENTRIES.len().min(6) - 1);
                    let (choice, _, _) = MODE_ENTRIES[index];
                    self.home_open_mode(choice)
                }
                HomeFocus::Attention => self.open_home_attention(),
            },
            Key::Char(ch @ ('1'..='6')) => {
                let index = (ch as u8 - b'1') as usize;
                if let Some((choice, _, _)) = MODE_ENTRIES.get(index).copied() {
                    self.home_open_mode(choice)
                } else {
                    vec![]
                }
            }
            Key::Char('b') => {
                self.view = View::Board;
                self.filter = Filter::All;
                self.query.clear();
                self.scope = None;
                self.show_project = false;
                self.focus = Focus::List;
                self.refilter();
                vec![Effect::Refresh]
            }
            Key::Char('n') => {
                self.view = View::Board;
                self.filter = Filter::NeedsYou;
                self.query.clear();
                self.scope = None;
                self.show_project = false;
                self.focus = Focus::List;
                self.refilter();
                vec![Effect::Refresh]
            }
            Key::Char('v') => self.open_calendar(),
            Key::Char('g') => {
                if self.options.remote() {
                    self.message = "chat is local-only in remote TUI".into();
                    vec![]
                } else {
                    self.view = View::Chat;
                    vec![]
                }
            }
            Key::Char('i') => {
                self.mode = Mode::Edit(Edit::Inbox);
                self.buffer.clear();
                self.message.clear();
                vec![]
            }
            Key::Char('r') => vec![Effect::Refresh],
            Key::Char('?') => {
                self.mode = Mode::Help;
                self.help_scroll = 0;
                vec![]
            }
            Key::Char('q') => vec![Effect::Quit],
            Key::Esc => vec![],
            _ => vec![],
        }
    }

    fn open_home_attention(&mut self) -> Vec<Effect> {
        let rows = visible_rows(&self.cache, Filter::NeedsYou, "");
        if rows.is_empty() {
            return vec![];
        }
        let row = rows[self.home.attention_cursor.min(rows.len() - 1)].clone();
        self.view = View::Board;
        self.filter = Filter::NeedsYou;
        self.scope = None;
        self.show_project = false;
        self.query.clear();
        self.refilter();
        if let Some(index) = self
            .rows
            .iter()
            .position(|candidate| candidate.kind == row.kind && candidate.id == row.id)
        {
            self.selected = index;
        }
        if row.kind == Kind::Item {
            self.open_card()
        } else {
            self.focus = Focus::List;
            vec![]
        }
    }

    fn on_modes_key(&mut self, key: Key) -> Vec<Effect> {
        let Some(panel) = self.modes.take() else {
            return vec![];
        };
        match panel {
            ModesPanel::Main { selected } => {
                let last = MODE_ENTRIES.len() - 1;
                let selected = match key {
                    Key::Esc | Key::Char('q' | 'M') => return vec![],
                    Key::Up | Key::Char('k') => {
                        self.modes = Some(ModesPanel::Main { selected: selected.saturating_sub(1) });
                        return vec![];
                    }
                    Key::Down | Key::Char('j') | Key::Tab => {
                        self.modes = Some(ModesPanel::Main { selected: (selected + 1).min(last) });
                        return vec![];
                    }
                    Key::BackTab => {
                        self.modes = Some(ModesPanel::Main { selected: selected.saturating_sub(1) });
                        return vec![];
                    }
                    Key::Enter | Key::Char(' ') => selected,
                    Key::Char('0') => MODE_ENTRIES.len() - 1,
                    Key::Char(ch) if ('1'..='7').contains(&ch) => {
                        (ch as u8 - b'1') as usize
                    }
                    _ => {
                        self.modes = Some(ModesPanel::Main { selected });
                        return vec![];
                    }
                };
                let Some((choice, _, _)) = MODE_ENTRIES.get(selected).copied() else {
                    return vec![];
                };
                self.select_mode(choice)
            }
            ModesPanel::Projects { selected } => {
                let choices = self.project_choices();
                let last = choices.len().saturating_sub(1);
                let selected = selected.min(last);
                let selected = match key {
                    Key::Esc | Key::Left | Key::Char('h') => {
                        self.modes = Some(ModesPanel::Main { selected: 1 });
                        return vec![];
                    }
                    Key::Char('q' | 'M') => return vec![],
                    Key::Up | Key::Char('k') => {
                        self.modes = Some(ModesPanel::Projects { selected: selected.saturating_sub(1) });
                        return vec![];
                    }
                    Key::Down | Key::Char('j') | Key::Tab => {
                        self.modes = Some(ModesPanel::Projects { selected: (selected + 1).min(last) });
                        return vec![];
                    }
                    Key::BackTab => {
                        self.modes = Some(ModesPanel::Projects { selected: selected.saturating_sub(1) });
                        return vec![];
                    }
                    Key::Enter | Key::Char(' ') => selected,
                    _ => {
                        self.modes = Some(ModesPanel::Projects { selected });
                        return vec![];
                    }
                };
                let Some(choice) = choices.get(selected).cloned() else {
                    return vec![];
                };
                self.scope = choice;
                self.show_project = self.scope.is_some();
                self.view = View::Board;
                self.focus = Focus::List;
                self.refilter();
                self.message = match &self.scope {
                    Some(name) => format!("project {name}: {} rows", self.rows.len()),
                    None => "every project".into(),
                };
                vec![Effect::Refresh]
            }
        }
    }

    fn on_flash_key(&mut self, key: Key) -> Vec<Effect> {
        match self.flash.on_key(key) {
            FlashAction::None => vec![],
            FlashAction::Back => {
                self.view = self.return_view;
                vec![Effect::Refresh]
            }
            FlashAction::StartRun => {
                self.reopen_serial_after_flash = self.flash.reopen_monitor() && !self.flash.dry_run();
                if !self.flash.dry_run() {
                    self.serial.close();
                }
                self.flash.begin_run();
                vec![]
            }
        }
    }

    fn on_serial_key(&mut self, key: Key) -> Vec<Effect> {
        match self.serial.on_key(key) {
            SerialAction::None => vec![],
            SerialAction::Back => {
                self.view = self.return_view;
                vec![Effect::Refresh]
            }
        }
    }

    fn on_chat_key(&mut self, key: Key) -> Vec<Effect> {
        if key == Key::Char('V')
            && !self.chat.as_ref().is_some_and(|chat| chat.is_typing())
        {
            self.view = View::Board;
            return vec![Effect::Refresh];
        }
        let Some(chat) = self.chat.as_mut() else {
            if key == Key::Char('q') || key == Key::Quit {
                return vec![Effect::Quit];
            }
            return vec![];
        };
        if chat.on_key(key) {
            return vec![Effect::Quit];
        }
        vec![]
    }

    fn on_key(&mut self, key: Key) -> Vec<Effect> {
        if key == Key::Quit {
            return vec![Effect::Quit];
        }
        if self.modes.is_some() {
            return self.on_modes_key(key);
        }
        if key == Key::Char('M') && self.can_open_modes() {
            self.open_modes();
            return vec![];
        }
        if key == Key::Char('*') {
            if matches!(self.view, View::Home | View::Board)
                && matches!(self.mode, Mode::Normal)
            {
                self.toggle_seasonal();
                return vec![];
            }
            if self.view == View::Calendar && self.calendar.can_open_modes() {
                let on = self.seasonal.toggle();
                self.calendar.set_message(if on {
                    "seasonal visuals on"
                } else {
                    "seasonal visuals off"
                });
                return vec![];
            }
        }
        if key == Key::Char('H') && self.view != View::Home && self.can_open_modes() {
            self.view = View::Home;
            self.mode = Mode::Normal;
            self.home.focus = HomeFocus::Modes;
            return vec![];
        }
        if self.view == View::Chat {
            return self.on_chat_key(key);
        }
        if self.view == View::Calendar {
            if key == Key::Char('v') && self.calendar.accepts_view_switch() {
                self.view = View::Board;
                return vec![Effect::Refresh];
            }
            return self.calendar.on_key(key, &self.cache.items);
        }
        if self.view == View::Flash {
            return self.on_flash_key(key);
        }
        if self.view == View::Serial {
            return self.on_serial_key(key);
        }
        match &self.mode {
            Mode::Help => {
                match key {
                    Key::Esc | Key::Char('q' | '?') => self.mode = Mode::Normal,
                    Key::Down | Key::Char('j') => {
                        self.help_scroll = self.help_scroll.saturating_add(1)
                    }
                    Key::Up | Key::Char('k') => {
                        self.help_scroll = self.help_scroll.saturating_sub(1)
                    }
                    Key::PageDown | Key::HalfDown => {
                        self.help_scroll = self.help_scroll.saturating_add(10)
                    }
                    Key::PageUp | Key::HalfUp => {
                        self.help_scroll = self.help_scroll.saturating_sub(10)
                    }
                    _ => {}
                }
                vec![]
            }
            Mode::Confirm { .. } => self.on_confirm(key),
            Mode::Edit(_) => self.on_edit(key),
            Mode::Normal if self.view == View::Home => self.on_home_key(key),
            Mode::Normal => match self.focus {
                Focus::List => self.on_list(key),
                Focus::Card => self.on_card(key),
            },
        }
    }

    fn on_confirm(&mut self, key: Key) -> Vec<Effect> {
        let Mode::Confirm { effect, .. } = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return vec![];
        };
        if matches!(key, Key::Char('y') | Key::Enter) {
            vec![effect]
        } else {
            self.message = "cancelled".into();
            vec![]
        }
    }

    fn on_list(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Up | Key::Char('k') => {
                self.move_by(-1);
                vec![]
            }
            Key::Down | Key::Char('j') => {
                self.move_by(1);
                vec![]
            }
            Key::PageDown | Key::HalfDown => {
                self.move_by(10);
                vec![]
            }
            Key::PageUp | Key::HalfUp => {
                self.move_by(-10);
                vec![]
            }
            Key::ResizeLeft | Key::Char('<') => {
                self.resize_list(-4);
                vec![]
            }
            Key::ResizeRight | Key::Char('>') => {
                self.resize_list(4);
                vec![]
            }
            Key::Char('q') => vec![Effect::Quit],
            Key::Char('r') => vec![Effect::Refresh],
            Key::Char('v') => self.open_calendar(),
            Key::Char('g') => self.open_chat(),
            Key::Char('?') => {
                self.mode = Mode::Help;
                self.help_scroll = 0;
                vec![]
            }
            Key::Char('f') => {
                self.filter = self.filter.next();
                self.refilter();
                self.message = format!("filter {}", self.filter.label());
                vec![]
            }
            Key::Char('/') => self.begin_search(),
            Key::Char('P') => self.cycle_scope(),
            Key::Enter | Key::Char('o') | Key::Tab => self.open_card(),
            Key::Char('i') => self.begin_inbox(),
            Key::Char('a') => self.list_approve(),
            Key::Char('x') => self.begin_reject(),
            Key::Char('d') => self.begin_drop(),
            Key::Char('m') => self.arm_merge(),
            Key::Char(ch @ ('y' | 'n' | 'A')) => {
                let effects = self.permit(ch);
                if effects.is_empty() && ch == 'n' {
                    self.message = "comment is on the card".into();
                }
                effects
            }
            Key::Char(ch) if ch.is_ascii_digit() && ch != '0' => self.digit(ch),
            _ => vec![],
        }
    }

    fn on_card(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Esc => {
                self.focus = Focus::List;
                vec![]
            }
            Key::Tab => {
                self.focus = Focus::List;
                vec![]
            }
            Key::Char('q') => vec![Effect::Quit],
            Key::Char('r') => vec![Effect::Refresh],
            Key::Char('v') => self.open_calendar(),
            Key::Char('g') => self.open_chat(),
            Key::Char('?') => {
                self.mode = Mode::Help;
                self.help_scroll = 0;
                vec![]
            }
            Key::ResizeLeft | Key::Char('<') => {
                self.resize_list(-4);
                vec![]
            }
            Key::ResizeRight | Key::Char('>') => {
                self.resize_list(4);
                vec![]
            }
            Key::Char('[') | Key::Left => self.change_section(-1),
            Key::Char(']') | Key::Right => {
                if self.section == Section::Talk && self.question_parts() > 1 && key == Key::Right {
                    return self.shift_part(1);
                }
                self.change_section(1)
            }
            Key::Char('h') if self.section == Section::Talk && self.question_parts() > 1 => {
                self.shift_part(-1)
            }
            Key::Char('l') if self.section == Section::Talk && self.question_parts() > 1 => {
                self.shift_part(1)
            }
            Key::Up | Key::Char('k') => self.card_move(-1),
            Key::Down | Key::Char('j') => self.card_move(1),
            Key::PageDown | Key::HalfDown => {
                let step = if key == Key::HalfDown {
                    (self.view_height / 2).max(1) as isize
                } else {
                    self.view_height.max(1) as isize
                };
                self.scroll_by(step);
                vec![]
            }
            Key::PageUp | Key::HalfUp => {
                let step = if key == Key::HalfUp {
                    (self.view_height / 2).max(1) as isize
                } else {
                    self.view_height.max(1) as isize
                };
                self.scroll_by(-step);
                vec![]
            }
            Key::Char('n') => self.begin_comment(),
            Key::Char('e') => self.begin_repo(),
            Key::Char('a') => self.card_approve(),
            Key::Char('A') => {
                let permit = self.permit('A');
                if !permit.is_empty() {
                    return permit;
                }
                self.accept_ready_jobs()
            }
            Key::Char('F') => self.fix_job(),
            Key::Char('b') => self.begin_return(),
            Key::Char('s') => self.begin_send(),
            Key::Char('D') => self.discard_draft(),
            Key::Char('c') => self.begin_compose(),
            Key::Char('C') => self.resolve_pr(),
            Key::Char('R') => self.retry_needs(),
            Key::Char('S') => self.start_plan(),
            Key::Char('W') => self.waive_note(),
            Key::Char('p') => self.older_plan(),
            Key::Char('P') => self.current_plan(),
            Key::Char(' ') => self.toggle_option(),
            Key::Char('i') => self.begin_answer_text(),
            Key::Submit => self.submit_answer(),
            Key::Char('x') => self.begin_reject(),
            Key::Char('d') => self.begin_drop(),
            Key::Char('m') => self.arm_merge(),
            Key::Char('y') => self.permit('y'),
            Key::Char(ch) if ch.is_ascii_digit() && ch != '0' => self.digit(ch),
            _ => vec![],
        }
    }

    fn change_section(&mut self, delta: isize) -> Vec<Effect> {
        let next =
            (self.section.index() as isize + delta).rem_euclid(SECTIONS.len() as isize) as usize;
        self.section = Section::from_index(next);
        self.follow_cursor = true;
        if self.section == Section::Jobs {
            self.review_effect()
        } else {
            vec![]
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        let index = self.section.index();
        let max = self.view_lines.saturating_sub(self.view_height as usize) as u16;
        let slot = &mut self.scroll[index];
        if delta < 0 {
            *slot = slot.saturating_sub((-delta) as u16);
        } else {
            *slot = slot.saturating_add(delta as u16).min(max);
        }
        self.follow_cursor = false;
    }

    fn begin_confirm(&mut self, prompt: impl Into<String>, effect: Effect) {
        self.mode = Mode::Confirm { prompt: prompt.into(), effect };
        self.message.clear();
    }

    fn begin_search(&mut self) -> Vec<Effect> {
        self.buffer = self.query.clone();
        self.mode = Mode::Edit(Edit::Search);
        self.message.clear();
        vec![]
    }

    fn refilter(&mut self) {
        let previous = self.rows.get(self.selected).map(|row| (row.kind, row.id.clone()));
        self.rows = scoped_rows(&self.cache, self.filter, &self.query, self.scope.as_deref());
        self.selected = restored_index(&self.rows, previous);
    }

    fn on_search(&mut self, key: Key) -> Vec<Effect> {
        match key {
            Key::Esc => {
                self.mode = Mode::Normal;
                self.buffer.clear();
                self.query.clear();
                self.refilter();
                self.message = "search cleared".into();
            }
            Key::Enter | Key::Submit => {
                self.query = self.buffer.trim().to_string();
                self.mode = Mode::Normal;
                self.buffer.clear();
                self.refilter();
                self.message = if self.query.is_empty() {
                    "search cleared".into()
                } else {
                    format!("search {}", self.query)
                };
            }
            Key::Backspace => {
                self.buffer.pop();
                self.query = self.buffer.clone();
                self.refilter();
            }
            Key::Char(ch) if !ch.is_control() && self.buffer.chars().count() < SEARCH_CAP => {
                self.buffer.push(ch);
                self.query = self.buffer.clone();
                self.refilter();
            }
            _ => {}
        }
        vec![]
    }

    fn on_edit(&mut self, key: Key) -> Vec<Effect> {
        if matches!(self.mode, Mode::Edit(Edit::Search)) {
            return self.on_search(key);
        }
        let Some(edit) = self.edit_kind() else {
            return vec![];
        };
        match key {
            Key::Esc => {
                self.mode = Mode::Normal;
                self.buffer.clear();
                self.message = "cancelled".into();
                vec![]
            }
            Key::Submit => self.submit_edit(),
            Key::Enter if !edit.multiline() => self.submit_edit(),
            Key::Enter => {
                if self.buffer.chars().count() < edit.cap() {
                    self.buffer.push('\n');
                }
                vec![]
            }
            Key::Backspace => {
                self.buffer.pop();
                vec![]
            }
            Key::Tab => self.tab_repo(),
            Key::Char(ch) => {
                if self.buffer.chars().count() < edit.cap() {
                    self.buffer.push(ch);
                }
                vec![]
            }
            _ => vec![],
        }
    }

    fn edit_kind(&self) -> Option<Edit> {
        match &self.mode {
            Mode::Edit(edit) => Some(edit.clone()),
            _ => None,
        }
    }

    fn tab_repo(&mut self) -> Vec<Effect> {
        let Mode::Edit(Edit::Repo { repo, branch, branch_field }) = &mut self.mode else {
            return vec![];
        };
        if *branch_field {
            *branch = std::mem::take(&mut self.buffer);
            self.buffer = std::mem::take(repo);
            *branch_field = false;
        } else {
            *repo = std::mem::take(&mut self.buffer);
            self.buffer = std::mem::take(branch);
            *branch_field = true;
        }
        vec![]
    }

    fn submit_edit(&mut self) -> Vec<Effect> {
        let Some(edit) = self.edit_kind() else {
            return vec![];
        };
        let text = self.buffer.clone();
        self.mode = Mode::Normal;
        self.buffer.clear();
        match edit {
            Edit::Inbox => {
                if text.trim().is_empty() {
                    self.message = "text is empty".into();
                    return vec![];
                }
                vec![Effect::Inbox { text }]
            }
            Edit::Comment => self.text_effect(&text, |id, text| Effect::Note { id, text }),
            Edit::Reject => self.text_effect(&text, |id, text| Effect::Reject { id, text }),
            Edit::Return { job } => {
                if text.trim().is_empty() {
                    self.message = "return text is empty".into();
                    return vec![];
                }
                let Some(item) = self.card_id() else {
                    self.message = "open the card first".into();
                    return vec![];
                };
                vec![Effect::Return { item_id: item, job_id: job, text }]
            }
            Edit::Drop { expected } => {
                let Some(id) = self.item_id_for_drop() else {
                    self.message = "drop takes a card".into();
                    return vec![];
                };
                if text.trim() != expected {
                    self.message = format!("type {expected}");
                    return vec![];
                }
                vec![Effect::Drop { id, word: text.trim().to_string() }]
            }
            Edit::Repo { repo, branch, branch_field } => {
                let (repo, branch) = if branch_field { (repo, text) } else { (text, branch) };
                if repo.trim().is_empty() || branch.trim().is_empty() {
                    self.message = "repo and branch are both required".into();
                    return vec![];
                }
                let Some(id) = self.card_id() else {
                    self.message = "open the card first".into();
                    return vec![];
                };
                vec![Effect::Repo {
                    id,
                    repo: repo.trim().to_string(),
                    branch: branch.trim().to_string(),
                }]
            }
            Edit::Send { message } => {
                if text.trim().is_empty() {
                    self.message = "message is empty".into();
                    return vec![];
                }
                let Some(item) = self.card_id() else {
                    self.message = "open the card first".into();
                    return vec![];
                };
                vec![Effect::Send { item_id: item, message_id: message, text }]
            }
            Edit::Compose => {
                if text.trim().is_empty() {
                    self.message = "message is empty".into();
                    return vec![];
                }
                let Some(id) = self.card_id() else {
                    self.message = "open the card first".into();
                    return vec![];
                };
                vec![Effect::Compose { id, text }]
            }
            Edit::Other { part } => {
                if self.others.len() <= part {
                    self.others.resize(part + 1, String::new());
                }
                self.others[part] = text.trim().to_string();
                self.mode = Mode::Normal;
                vec![]
            }
            Edit::Search => vec![],
            Edit::Notes => {
                self.notes = text.trim().to_string();
                self.mode = Mode::Normal;
                vec![]
            }
        }
    }

    fn text_effect(&mut self, text: &str, build: impl Fn(String, String) -> Effect) -> Vec<Effect> {
        if text.trim().is_empty() {
            self.message = "text is empty".into();
            return vec![];
        }
        let id = match self.focus {
            Focus::Card => self.card_id(),
            Focus::List => self.selected_item().map(|row| row.id.clone()),
        };
        let Some(id) = id else {
            self.message = "open the card first".into();
            return vec![];
        };
        vec![build(id, text.to_string())]
    }

    fn project_files(&self) -> Vec<crate::project::Project> {
        self.config
            .as_ref()
            .map(|config| crate::project::load_all(&config.config_dir).projects)
            .unwrap_or_default()
    }

    fn cycle_scope(&mut self) -> Vec<Effect> {
        let files: Vec<String> = self.project_files().into_iter().map(|file| file.name).collect();
        self.scope = next_scope(self.scope.as_deref(), &files, &self.cache.items);
        self.show_project = self.scope.is_some();
        self.refilter();
        self.message = match self.scope.as_deref() {
            Some(name) => format!("project {name}: {} rows", self.rows.len()),
            None => "every project".into(),
        };
        vec![]
    }

    fn open_card(&mut self) -> Vec<Effect> {
        self.show_project = false;
        let Some(row) = self.rows.get(self.selected) else {
            return vec![];
        };
        let Some(id) = row.card_id.clone() else {
            self.message = "that job has no card".into();
            return vec![];
        };
        self.pending_job = row.focus_job.clone();
        self.focus = Focus::Card;
        self.follow_cursor = true;
        if self.card.as_ref().is_some_and(|card| card.id == id) {
            if let Some(job) = self.pending_job.take() {
                if let Some(card) = self.card.as_ref() {
                    if let Some(index) = card.jobs.iter().position(|row| row.id == job) {
                        self.job_cursor = index;
                        self.section = Section::Jobs;
                    }
                }
            }
            return self.review_effect();
        }
        vec![Effect::LoadCard { id }]
    }

    fn begin_inbox(&mut self) -> Vec<Effect> {
        if self.rows.get(self.selected).is_some_and(|row| row.kind == Kind::Job) {
            self.message = "file a card from the list, not a job".into();
            return vec![];
        }
        self.mode = Mode::Edit(Edit::Inbox);
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn list_approve(&mut self) -> Vec<Effect> {
        if self.job_selected() {
            self.message = "that key is for a card".into();
            return vec![];
        }
        self.approve_item()
    }

    fn card_approve(&mut self) -> Vec<Effect> {
        if self.section == Section::Jobs {
            if let Some(card) = self.card.as_ref() {
                if let Some(job) = card.jobs.get(self.job_cursor) {
                    if job.can_accept {
                        return vec![Effect::Accept {
                            item_id: card.id.clone(),
                            job_id: job.id.clone(),
                        }];
                    }
                }
            }
        }
        self.approve_item()
    }

    /// Every job the board would show an accept control for. A permit still
    /// owns capital A, so this runs only when the selected row is not one.
    fn accept_ready_jobs(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            self.message = "open the card first".into();
            return vec![];
        };
        let ready: Vec<String> =
            card.jobs.iter().filter(|job| job.can_accept).map(|job| job.id.clone()).collect();
        if ready.is_empty() {
            self.message = "no job is ready to accept".into();
            return vec![];
        }
        let item_id = card.id.clone();
        ready
            .into_iter()
            .map(|job_id| Effect::Accept { item_id: item_id.clone(), job_id })
            .collect()
    }

    fn approve_item(&mut self) -> Vec<Effect> {
        if self.focus == Focus::Card {
            if let Some(card) = &self.card {
                if card.state == "awaiting_plan_review" {
                    return vec![Effect::Approve { id: card.id.clone() }];
                }
                if card.state == "awaiting_approval" && card.ops_ready {
                    return vec![Effect::Apply { id: card.id.clone() }];
                }
            }
            self.message = "nothing to approve on this card".into();
            return vec![];
        }
        let Some(row) = self.selected_item() else {
            self.message = "nothing selected".into();
            return vec![];
        };
        if row.state == "awaiting_plan_review" {
            return vec![Effect::Approve { id: row.id.clone() }];
        }
        if row.state == "awaiting_approval" && row.ops_ready {
            return vec![Effect::Apply { id: row.id.clone() }];
        }
        self.message = "nothing to approve on this card".into();
        vec![]
    }

    fn begin_reject(&mut self) -> Vec<Effect> {
        if self.focus == Focus::List && self.job_selected() {
            self.message = "that key is for a card".into();
            return vec![];
        }
        let state = if self.focus == Focus::Card {
            self.card.as_ref().map(|card| card.state.clone())
        } else {
            self.selected_item().map(|row| row.state.clone())
        };
        if state.as_deref() != Some("awaiting_approval") {
            self.message = "reject is for a dry-run".into();
            return vec![];
        }
        self.mode = Mode::Edit(Edit::Reject);
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn begin_drop(&mut self) -> Vec<Effect> {
        if self.focus == Focus::List && self.job_selected() {
            self.message = "that key is for a card".into();
            return vec![];
        }
        let word = self
            .focused_item()
            .and_then(|row| row.drop_word.clone())
            .or_else(|| self.card.as_ref().and_then(|card| card.drop_word.clone()));
        let Some(expected) = word else {
            self.message = "this card cannot be dropped".into();
            return vec![];
        };
        self.mode = Mode::Edit(Edit::Drop { expected });
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn arm_merge(&mut self) -> Vec<Effect> {
        if self.focus == Focus::List && self.job_selected() {
            self.message = "that key is for a card".into();
            return vec![];
        }
        let target = if self.focus == Focus::Card {
            self.card.as_ref().map(|card| (card.id.clone(), card.state.clone()))
        } else {
            self.focused_item().map(|row| (row.id.clone(), row.state.clone()))
        };
        let Some((id, state)) = target else {
            self.message = "nothing selected".into();
            return vec![];
        };
        if state == "awaiting_merge" {
            self.begin_confirm(
                "merge locally; nothing is pushed. y confirms, esc cancels",
                Effect::Merge { id },
            );
        } else {
            self.message = "merge confirm is only for awaiting_merge".into();
        }
        vec![]
    }

    fn begin_comment(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            self.message = "open the card first".into();
            return vec![];
        };
        if !card.comment_open {
            self.message = "comment is closed on this card".into();
            return vec![];
        }
        self.mode = Mode::Edit(Edit::Comment);
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn begin_repo(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            self.message = "open the card first".into();
            return vec![];
        };
        if !card.repo_open {
            self.message = "repo is already set".into();
            return vec![];
        }
        self.mode = Mode::Edit(Edit::Repo {
            repo: String::new(),
            branch: String::new(),
            branch_field: false,
        });
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn fix_job(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let Some(job) = card.jobs.get(self.job_cursor) else {
            self.message = if card.jobs.is_empty() && !card.plan_jobs.is_empty() {
                "this job is only planned".into()
            } else {
                "no job selected".into()
            };
            return vec![];
        };
        if !job.can_fix {
            self.message = "this job cannot be sent back".into();
            return vec![];
        }
        vec![Effect::Fix { item_id: card.id.clone(), job_id: job.id.clone() }]
    }

    fn begin_return(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let Some(job) = card.jobs.get(self.job_cursor) else {
            self.message = if card.jobs.is_empty() && !card.plan_jobs.is_empty() {
                "this job is only planned".into()
            } else {
                "no job selected".into()
            };
            return vec![];
        };
        if !job.can_return {
            self.message = "this job cannot be sent back".into();
            return vec![];
        }
        let job_id = job.id.clone();
        self.mode = Mode::Edit(Edit::Return { job: job_id });
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn begin_send(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        if !card.teams_on {
            self.message = "Teams sending is off.".into();
            return vec![];
        }
        let draft = {
            let Some(message) = self.current_message() else {
                self.message = "move to a draft first".into();
                return vec![];
            };
            if message.state != "draft" {
                self.message = "send takes a draft".into();
                return vec![];
            }
            (message.id.clone(), message.text.clone())
        };
        self.buffer = draft.1;
        self.mode = Mode::Edit(Edit::Send { message: draft.0 });
        self.message.clear();
        vec![]
    }

    fn discard_draft(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        if !card.teams_on {
            self.message = "Teams sending is off.".into();
            return vec![];
        }
        let Some(message) = self.current_message() else {
            self.message = "move to a draft first".into();
            return vec![];
        };
        if message.state != "draft" {
            self.message = "discard takes a draft".into();
            return vec![];
        }
        let item_id = card.id.clone();
        let message_id = message.id.clone();
        self.begin_confirm(
            "discard this draft. y confirms, esc cancels",
            Effect::Discard { item_id, message_id },
        );
        vec![]
    }

    fn begin_compose(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        if !card.teams_on {
            self.message = "Teams sending is off.".into();
            return vec![];
        }
        if !card.can_compose {
            self.message = "this card has no recipient".into();
            return vec![];
        }
        self.mode = Mode::Edit(Edit::Compose);
        self.buffer.clear();
        self.message.clear();
        vec![]
    }

    fn resolve_pr(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        if !matches!(card.state.as_str(), "merged" | "pr_open") || card.pr_url.is_none() {
            self.message = "resolve is for a merged card with a pull request".into();
            return vec![];
        }
        let id = card.id.clone();
        self.begin_confirm(
            "resolve PR conflicts; this can push the feature branch. y confirms, esc cancels",
            Effect::ResolvePr { id },
        );
        vec![]
    }

    fn retry_needs(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        if card.state != "awaiting_approval" || card.needs.is_empty() {
            self.message = "no needs step on this card".into();
            return vec![];
        }
        let id = card.id.clone();
        self.begin_confirm(
            "retry the blocked step with no note. y confirms, esc cancels",
            Effect::RetryNeeds { id },
        );
        vec![]
    }

    fn start_plan(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        if card.state != "inbox" {
            self.message = "planning starts only from inbox".into();
            return vec![];
        }
        let id = card.id.clone();
        self.begin_confirm(
            "start planning with the card's worker. y confirms, esc cancels",
            Effect::Plan { id },
        );
        vec![]
    }

    fn waive_note(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let open: Vec<&keel_wire::Point> =
            card.open_points.iter().filter(|point| point.status == "open").collect();
        let Some(point) = open.first() else {
            self.message = "no open note on this card".into();
            return vec![];
        };
        let prompt = format!(
            "close note {} of {} without a plan answer: {}. y confirms, esc cancels",
            1,
            open.len(),
            clip(&first_line(&point.text), 60)
        );
        let effect = Effect::Waive { id: card.id.clone(), point_id: point.id.clone() };
        self.begin_confirm(prompt, effect);
        vec![]
    }

    fn older_plan(&mut self) -> Vec<Effect> {
        if self.section != Section::Plan {
            return vec![];
        }
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let shown = self
            .plan
            .as_ref()
            .filter(|plan| plan.id == card.id)
            .map(|plan| plan.rev)
            .unwrap_or(card.plan_rev);
        if shown <= 1 {
            self.message = "this is the first revision".into();
            return vec![];
        }
        vec![Effect::LoadPlan { id: card.id.clone(), rev: Some((shown - 1) as u32) }]
    }

    fn current_plan(&mut self) -> Vec<Effect> {
        if self.section != Section::Plan {
            return vec![];
        }
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        self.plan = None;
        vec![Effect::LoadPlan { id: card.id.clone(), rev: None }]
    }

    fn card_move(&mut self, delta: isize) -> Vec<Effect> {
        match self.section {
            Section::Jobs => {
                let len = self.card.as_ref().map(shown_job_count).unwrap_or(0);
                if len == 0 {
                    return vec![];
                }
                let next = self.job_cursor as isize + delta;
                self.job_cursor = next.clamp(0, len as isize - 1) as usize;
                self.follow_cursor = true;
                self.review_effect()
            }
            Section::Talk => {
                let len = self.card.as_ref().map(|card| talk_blocks(card).len()).unwrap_or(0);
                if len == 0 {
                    return vec![];
                }
                let next = self.talk_cursor as isize + delta;
                self.talk_cursor = next.clamp(0, len as isize - 1) as usize;
                self.follow_cursor = true;
                vec![]
            }
            _ => {
                self.scroll_by(delta);
                vec![]
            }
        }
    }

    fn review_effect(&self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let Some(job) = card.jobs.get(self.job_cursor) else {
            return vec![];
        };
        if !job.has_review || self.reviews.iter().any(|(id, _)| id == &job.id) {
            return vec![];
        }
        vec![Effect::LoadReview { item_id: card.id.clone(), job_id: job.id.clone() }]
    }

    fn toggle_option(&mut self) -> Vec<Effect> {
        if self.section != Section::Talk {
            return vec![];
        }
        let Some(card) = self.card.clone() else {
            return vec![];
        };
        let blocks = talk_blocks(&card);
        let Some(Thread::Option { part, label, .. }) = blocks.get(self.talk_cursor) else {
            return vec![];
        };
        let multi =
            card.ask.as_ref().and_then(|ask| ask.parts.get(*part)).is_some_and(|part| part.multi);
        if self.picks.len() <= *part {
            self.picks.resize(*part + 1, Vec::new());
        }
        if multi {
            if let Some(index) = self.picks[*part].iter().position(|pick| pick == label) {
                self.picks[*part].remove(index);
            } else {
                self.picks[*part].push(label.clone());
            }
        } else {
            self.picks[*part] = vec![label.clone()];
        }
        vec![]
    }

    fn begin_answer_text(&mut self) -> Vec<Effect> {
        if self.section != Section::Talk {
            return vec![];
        }
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let blocks = talk_blocks(card);
        match blocks.get(self.talk_cursor) {
            Some(Thread::Other { part }) => {
                let part = *part;
                self.buffer = self.others.get(part).cloned().unwrap_or_default();
                self.mode = Mode::Edit(Edit::Other { part });
                self.message.clear();
            }
            Some(Thread::Notes) => {
                self.buffer = self.notes.clone();
                self.mode = Mode::Edit(Edit::Notes);
                self.message.clear();
            }
            _ => self.message = "i edits other or notes".into(),
        }
        vec![]
    }

    fn submit_answer(&mut self) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let Some(ask) = card.ask.as_ref() else {
            self.message = "no question on this card".into();
            return vec![];
        };
        if ask.parts.is_empty() {
            self.message = "no question on this card".into();
            return vec![];
        }
        for (index, part) in ask.parts.iter().enumerate() {
            let picked = self.picks.get(index).is_some_and(|picks| !picks.is_empty());
            let other = self.others.get(index).is_some_and(|text| !text.trim().is_empty());
            if !picked && !other {
                self.message = format!("{} needs an answer", part.header);
                return vec![];
            }
        }
        let mut others = self.others.clone();
        others.resize(ask.parts.len(), String::new());
        let mut picks = self.picks.clone();
        picks.resize(ask.parts.len(), Vec::new());
        vec![Effect::Answer {
            kind: Kind::Item,
            id: card.id.clone(),
            picks,
            others,
            notes: self.notes.clone(),
        }]
    }

    fn shift_part(&mut self, delta: isize) -> Vec<Effect> {
        let Some(card) = self.card.as_ref() else {
            return vec![];
        };
        let blocks = talk_blocks(card);
        let Some(current) = blocks.get(self.talk_cursor).and_then(Thread::part) else {
            return vec![];
        };
        let target = current as isize + delta;
        if target < 0 {
            return vec![];
        }
        if let Some(index) = blocks.iter().position(|block| block.part() == Some(target as usize)) {
            self.talk_cursor = index;
        }
        vec![]
    }

    fn question_parts(&self) -> usize {
        self.card
            .as_ref()
            .and_then(|card| card.ask.as_ref())
            .map(|ask| ask.parts.len())
            .unwrap_or(0)
    }

    fn permit(&mut self, choice: char) -> Vec<Effect> {
        let Some(row) = self.rows.get(self.selected) else {
            return vec![];
        };
        if row.permit_kind.as_deref().is_none_or(|kind| kind == "ask") {
            return vec![];
        }
        vec![Effect::Permit { kind: row.kind, id: row.id.clone(), choice: choice.to_string() }]
    }

    fn digit(&mut self, choice: char) -> Vec<Effect> {
        let Some(row) = self.rows.get(self.selected) else {
            return vec![];
        };
        if row.permit_kind.as_deref() == Some("ask") {
            let Some(index) = choice.to_digit(10) else {
                return vec![];
            };
            let Some(label) = row.ask_options.get(index as usize - 1) else {
                return vec![];
            };
            return vec![Effect::Answer {
                kind: row.kind,
                id: row.id.clone(),
                picks: vec![vec![label.clone()]],
                others: vec![String::new()],
                notes: String::new(),
            }];
        }
        if row.permit_kind.as_deref() == Some("question") {
            return self.permit(choice);
        }
        if self.focus == Focus::Card {
            if let Some(card) = self.card.clone() {
                if let Some(ask) = card.ask.as_ref() {
                    if ask.parts.len() == 1 && !ask.parts[0].multi {
                        let Some(index) = choice.to_digit(10) else {
                            return vec![];
                        };
                        let Some(option) = ask.parts[0].options.get(index as usize - 1) else {
                            return vec![];
                        };
                        return vec![Effect::Answer {
                            kind: Kind::Item,
                            id: card.id,
                            picks: vec![vec![option.label.clone()]],
                            others: vec![String::new()],
                            notes: String::new(),
                        }];
                    }
                }
            }
        }
        vec![]
    }

    fn move_by(&mut self, delta: isize) {
        if self.rows.is_empty() {
            self.selected = 0;
            return;
        }
        let next = self.selected as isize + delta;
        let last = self.rows.len() as isize - 1;
        self.selected = next.clamp(0, last) as usize;
    }

    fn selected_item(&self) -> Option<&Row> {
        self.rows.get(self.selected).filter(|row| row.kind == Kind::Item)
    }

    fn card_row(&self) -> Option<&Row> {
        let id = self.card.as_ref()?.id.as_str();
        self.rows.iter().find(|row| row.kind == Kind::Item && row.id == id)
    }

    fn focused_item(&self) -> Option<&Row> {
        match self.focus {
            Focus::Card => self.card_row(),
            Focus::List => self.selected_item(),
        }
    }

    fn job_selected(&self) -> bool {
        self.rows.get(self.selected).is_some_and(|row| row.kind == Kind::Job)
    }

    fn card_id(&self) -> Option<String> {
        self.card.as_ref().map(|card| card.id.clone())
    }

    fn item_id_for_drop(&self) -> Option<String> {
        self.focused_item().map(|row| row.id.clone()).or_else(|| self.card_id())
    }

    fn current_message(&self) -> Option<&keel_wire::Message> {
        let card = self.card.as_ref()?;
        let blocks = talk_blocks(card);
        match blocks.get(self.talk_cursor) {
            Some(Thread::Message(index)) => card.messages.get(*index),
            _ => None,
        }
    }
}

enum Thread {
    Body,
    Wait,
    Question { part: usize },
    Option { part: usize, label: String },
    Other { part: usize },
    Notes,
    Turn(usize),
    Message(usize),
}

impl Thread {
    fn part(&self) -> Option<usize> {
        match self {
            Thread::Question { part } | Thread::Option { part, .. } | Thread::Other { part } => {
                Some(*part)
            }
            _ => None,
        }
    }
}

fn talk_blocks(card: &keel_wire::CardSnap) -> Vec<Thread> {
    let mut blocks = Vec::new();
    if !card.has_plan && !card.body.is_empty() {
        blocks.push(Thread::Body);
    }
    if card.pane_wait.as_deref().is_some_and(|text| !text.is_empty()) {
        blocks.push(Thread::Wait);
    }
    if let Some(ask) = &card.ask {
        for (part, question) in ask.parts.iter().enumerate() {
            blocks.push(Thread::Question { part });
            for option in &question.options {
                blocks.push(Thread::Option { part, label: option.label.clone() });
            }
            blocks.push(Thread::Other { part });
        }
        if !ask.parts.is_empty() {
            blocks.push(Thread::Notes);
        }
    }
    for index in 0..card.turns.len() {
        blocks.push(Thread::Turn(index));
    }
    for index in 0..card.messages.len() {
        blocks.push(Thread::Message(index));
    }
    blocks
}

fn map_key(code: KeyCode, mods: KeyModifiers) -> Option<Key> {
    if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c' | 'C')) {
        return Some(Key::Quit);
    }
    if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('s' | 'S')) {
        return Some(Key::Submit);
    }
    if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('d' | 'D')) {
        return Some(Key::HalfDown);
    }
    if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('u' | 'U')) {
        return Some(Key::HalfUp);
    }
    if mods.contains(KeyModifiers::CONTROL) || mods.contains(KeyModifiers::ALT) {
        return None;
    }
    if mods.contains(KeyModifiers::SHIFT) {
        match code {
            KeyCode::Left => return Some(Key::ResizeLeft),
            KeyCode::Right => return Some(Key::ResizeRight),
            _ => {}
        }
    }
    match code {
        KeyCode::Char(ch) => Some(Key::Char(ch)),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Backspace => Some(Key::Backspace),
        KeyCode::Esc => Some(Key::Esc),
        KeyCode::Up => Some(Key::Up),
        KeyCode::Down => Some(Key::Down),
        KeyCode::Left => Some(Key::Left),
        KeyCode::Right => Some(Key::Right),
        KeyCode::PageUp => Some(Key::PageUp),
        KeyCode::PageDown => Some(Key::PageDown),
        KeyCode::Tab => Some(Key::Tab),
        KeyCode::BackTab => Some(Key::BackTab),
        _ => None,
    }
}

enum RpcCmd {
    Reload,
    Request {
        request: keel_wire::Request,
        timeout: Duration,
        reply: Option<ChatReply>,
    },
}

/// The chat caller of an accepted proposal, waiting for Keel's answer.
struct ChatReply {
    label: String,
    tx: std::sync::mpsc::Sender<BridgeReply>,
}

impl ChatReply {
    /// `Ok(Some(done))` is Keel's answer, `Ok(None)` a change with no request.
    fn answer(self, result: std::result::Result<Option<&keel_wire::Response>, String>) {
        let reply = match result {
            Ok(Some(keel_wire::Response::Done { state, detail, .. })) => BridgeReply {
                accepted: true,
                detail: format!("{}; keel: {detail} (now {state})", self.label),
            },
            Ok(_) => BridgeReply { accepted: true, detail: self.label },
            Err(err) => BridgeReply {
                accepted: false,
                detail: format!("you accepted, but keel refused: {err}"),
            },
        };
        let _ = self.tx.send(reply);
    }
}

enum RpcEvent {
    Frame(std::result::Result<keel_wire::Response, String>),
    Idle,
}

struct RpcWorker {
    commands: std::sync::mpsc::Sender<RpcCmd>,
    events: std::sync::mpsc::Receiver<RpcEvent>,
}

impl RpcWorker {
    fn spawn(config: Config, options: TuiOptions) -> Self {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<RpcCmd>();
        let (event_tx, event_rx) = std::sync::mpsc::channel::<RpcEvent>();
        std::thread::Builder::new()
            .name("keel-tui-rpc".into())
            .spawn(move || {
                let mut session = open_wire(&config, &options).ok();
                loop {
                    let command = match cmd_rx.recv_timeout(std::time::Duration::from_secs(30)) {
                        Ok(command) => command,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(live) = session.as_mut() {
                                if live.ping(std::time::Duration::from_secs(5)).is_err() {
                                    session = None;
                                }
                            }
                            continue;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if session.is_none() {
                        session = open_wire(&config, &options).ok();
                    }
                    match command {
                        RpcCmd::Reload => {
                            let mut broken = false;
                            let result = match session.as_mut() {
                                Some(live) => {
                                    let result = reload_requests(live);
                                    broken = live.broken;
                                    result
                                }
                                None => Err(Error::Invalid("daemon is not connected".into())),
                            };
                            match result {
                                Ok(frames) => {
                                    for response in frames {
                                        let _ = event_tx.send(RpcEvent::Frame(Ok(response)));
                                    }
                                }
                                Err(err) => {
                                    if broken {
                                        session = None;
                                    }
                                    let _ = event_tx
                                        .send(RpcEvent::Frame(Err(one_line(&err.to_string()))));
                                }
                            }
                            let _ = event_tx.send(RpcEvent::Idle);
                        }
                        RpcCmd::Request { request, timeout, reply } => {
                            let mut broken = false;
                            let result = match session.as_mut() {
                                Some(live) => {
                                    let result = live.call(&request, timeout);
                                    broken = live.broken;
                                    result
                                }
                                None => Err(Error::Invalid("daemon is not connected".into())),
                            };
                            match result {
                                Ok(response) => {
                                    if let Some(reply) = reply {
                                        reply.answer(Ok(Some(&response)));
                                    }
                                    let _ = event_tx.send(RpcEvent::Frame(Ok(response)));
                                }
                                Err(err) => {
                                    if broken {
                                        session = None;
                                    }
                                    let text = one_line(&err.to_string());
                                    if let Some(reply) = reply {
                                        reply.answer(Err(text.clone()));
                                    }
                                    let _ = event_tx.send(RpcEvent::Frame(Err(text)));
                                }
                            }
                            let _ = event_tx.send(RpcEvent::Idle);
                        }
                    }
                }
            })
            .expect("tui rpc thread");
        Self {
            commands: cmd_tx,
            events: event_rx,
        }
    }

    fn send(&self, command: RpcCmd) {
        let _ = self.commands.send(command);
    }
}

fn open_wire(config: &Config, options: &TuiOptions) -> Result<crate::wire_client::WireClient> {
    if options.remote() {
        let wire = options.wire.as_deref().unwrap_or("");
        let token = options.token.as_deref().unwrap_or("");
        return crate::wire_client::WireClient::connect_remote(wire, token, "keel-tui");
    }
    let _ = daemon_json(config, "GET", "/v1/status", None)?;
    crate::wire_client::WireClient::connect_unix(&config.socket_path)
}

fn reload_requests(session: &mut crate::wire_client::WireClient) -> Result<Vec<keel_wire::Response>> {
    let response = session.call(&keel_wire::Request::Board, Duration::from_secs(5))?;
    let keel_wire::Response::Board(board) = response else {
        return Err(Error::Invalid("board frame was not a board".into()));
    };
    Ok(vec![keel_wire::Response::Board(board)])
}

fn effect_timeout(effect: &Effect) -> Duration {
    match effect {
        Effect::Merge { .. } | Effect::ResolvePr { .. } => Duration::from_secs(30),
        Effect::Answer { .. } => Duration::from_secs(45),
        _ => Duration::from_secs(5),
    }
}

pub(crate) fn effect_request(effect: &Effect) -> Option<keel_wire::Request> {
    let kind = |kind: &Kind| match kind {
        Kind::Item => keel_wire::TargetKind::Item,
        Kind::Job => keel_wire::TargetKind::Job,
    };
    let request = match effect {
        Effect::LoadCard { id } if render::safe_id(id) => {
            keel_wire::Request::Card { id: id.clone() }
        }
        Effect::LoadPlan { id, rev } if render::safe_id(id) => {
            keel_wire::Request::Plan { id: id.clone(), rev: *rev }
        }
        Effect::LoadReview { item_id, job_id }
            if render::safe_id(item_id) && render::safe_id(job_id) =>
        {
            keel_wire::Request::Review { item_id: item_id.clone(), job_id: job_id.clone() }
        }
        Effect::Inbox { text } => keel_wire::Request::Inbox { text: text.clone() },
        Effect::Note { id, text } if render::safe_id(id) => {
            keel_wire::Request::Note { id: id.clone(), text: text.clone() }
        }
        Effect::Approve { id } if render::safe_id(id) => {
            keel_wire::Request::Approve { id: id.clone() }
        }
        Effect::Apply { id } if render::safe_id(id) => keel_wire::Request::Apply { id: id.clone() },
        Effect::Reject { id, text } if render::safe_id(id) => {
            keel_wire::Request::Reject { id: id.clone(), text: text.clone() }
        }
        Effect::Drop { id, word } if render::safe_id(id) => {
            keel_wire::Request::Drop { id: id.clone(), word: word.clone() }
        }
        Effect::Repo { id, repo, branch } if render::safe_id(id) => {
            keel_wire::Request::Repo { id: id.clone(), repo: repo.clone(), branch: branch.clone() }
        }
        Effect::ResolvePr { id } if render::safe_id(id) => {
            keel_wire::Request::ResolvePr { id: id.clone() }
        }
        Effect::Merge { id } if render::safe_id(id) => keel_wire::Request::Merge { id: id.clone() },
        Effect::Accept { item_id, job_id }
            if render::safe_id(item_id) && render::safe_id(job_id) =>
        {
            keel_wire::Request::Accept { item_id: item_id.clone(), job_id: job_id.clone() }
        }
        Effect::Fix { item_id, job_id } if render::safe_id(item_id) && render::safe_id(job_id) => {
            keel_wire::Request::Fix { item_id: item_id.clone(), job_id: job_id.clone() }
        }
        Effect::Return { item_id, job_id, text }
            if render::safe_id(item_id) && render::safe_id(job_id) =>
        {
            keel_wire::Request::Return {
                item_id: item_id.clone(),
                job_id: job_id.clone(),
                text: text.clone(),
            }
        }
        Effect::Send { item_id, message_id, text }
            if render::safe_id(item_id) && render::safe_id(message_id) =>
        {
            keel_wire::Request::Send {
                item_id: item_id.clone(),
                message_id: message_id.clone(),
                text: text.clone(),
            }
        }
        Effect::Discard { item_id, message_id }
            if render::safe_id(item_id) && render::safe_id(message_id) =>
        {
            keel_wire::Request::Discard { item_id: item_id.clone(), message_id: message_id.clone() }
        }
        Effect::Compose { id, text } if render::safe_id(id) => {
            keel_wire::Request::Compose { id: id.clone(), text: text.clone(), to: None }
        }
        Effect::Answer { kind: row_kind, id, picks, others, notes } if render::safe_id(id) => {
            keel_wire::Request::Answer {
                kind: kind(row_kind),
                id: id.clone(),
                picks: picks.clone(),
                others: others.clone(),
                notes: notes.clone(),
            }
        }
        Effect::Permit { kind: row_kind, id, choice } if render::safe_id(id) => {
            keel_wire::Request::Permit {
                kind: kind(row_kind),
                id: id.clone(),
                choice: choice.clone(),
            }
        }
        Effect::LoadCalendar { from, to } => keel_wire::Request::Calendar {
            from: from.clone(),
            to: to.clone(),
        },
        Effect::CalendarAdd { draft } => keel_wire::Request::CalendarAdd { draft: draft.clone() },
        Effect::CalendarUpdate { id, draft } if render::safe_id(id) => {
            keel_wire::Request::CalendarUpdate { id: id.clone(), draft: draft.clone() }
        }
        Effect::CalendarDelete { id } if render::safe_id(id) => {
            keel_wire::Request::CalendarDelete { id: id.clone() }
        }
        Effect::CalendarDone { id, done } if render::safe_id(id) => {
            keel_wire::Request::CalendarDone { id: id.clone(), done: *done }
        }
        Effect::CalendarLink { entry_id, item_id }
            if render::safe_id(entry_id) && render::safe_id(item_id) =>
        {
            keel_wire::Request::CalendarLink {
                entry_id: entry_id.clone(),
                item_id: item_id.clone(),
            }
        }
        Effect::CalendarUnlink { entry_id, item_id }
            if render::safe_id(entry_id) && render::safe_id(item_id) =>
        {
            keel_wire::Request::CalendarUnlink {
                entry_id: entry_id.clone(),
                item_id: item_id.clone(),
            }
        }
        Effect::RetryNeeds { id } if render::safe_id(id) => {
            keel_wire::Request::RetryNeeds { id: id.clone() }
        }
        Effect::ShowCard { id } if render::safe_id(id) => {
            keel_wire::Request::Card { id: id.clone() }
        }
        Effect::Plan { id } if render::safe_id(id) => {
            keel_wire::Request::StartPlan { id: id.clone() }
        }
        Effect::Waive { id, point_id }
            if render::safe_id(id) && render::safe_id(point_id) =>
        {
            keel_wire::Request::Waive {
                id: id.clone(),
                point_id: point_id.clone(),
                reason: None,
            }
        }
        Effect::SetProject { id, project } if render::safe_id(id) => {
            let project = project.trim();
            if project.is_empty() {
                keel_wire::Request::SetProject { id: id.clone(), project: None }
            } else if crate::state::normalize_project(project).is_ok() {
                keel_wire::Request::SetProject {
                    id: id.clone(),
                    project: Some(project.to_string()),
                }
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(request)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

fn clip(text: &str, cap: usize) -> String {
    let count = text.chars().count();
    if count <= cap {
        return text.to_string();
    }
    let mut shown: String = text.chars().take(cap.saturating_sub(1)).collect();
    shown.push('…');
    shown
}

fn one_line(text: &str) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    clip(&flat, 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_keeps_v_available_for_typing_and_leaves_only_when_not_typing() {
        let mut view = app(Vec::new());
        view.view = View::Chat;
        view.chat = Some(chat::ChatState::test_state());
        view.chat.as_mut().unwrap().on_key(Key::Char('i'));
        let effects = view.on_chat_key(Key::Char('V'));
        assert!(effects.is_empty());
        assert_eq!(view.view, View::Chat);
        assert_eq!(view.chat.as_ref().unwrap().input_text(), "V");
        view.on_chat_key(Key::Esc);
        let effects = view.on_chat_key(Key::Char('V'));
        assert!(effects.iter().any(|effect| matches!(effect, Effect::Refresh)));
        assert_eq!(view.view, View::Board);
    }

    #[test]
    fn a_chat_reply_carries_what_keel_did() {
        let answer = |result: std::result::Result<Option<&keel_wire::Response>, String>| {
            let (tx, rx) = std::sync::mpsc::channel();
            ChatReply { label: "accepted drop k_1".into(), tx }.answer(result);
            rx.try_recv().unwrap()
        };
        let done = keel_wire::Response::Done {
            id: "k_1".into(),
            state: "dropped".into(),
            detail: "dropped".into(),
        };
        let ok = answer(Ok(Some(&done)));
        assert!(ok.accepted);
        assert_eq!(ok.detail, "accepted drop k_1; keel: dropped (now dropped)");
        let refused = answer(Err("terminal items cannot be dropped".into()));
        assert!(!refused.accepted);
        assert!(refused.detail.contains("keel refused: terminal items cannot be dropped"));
    }

    fn item(id: &str, state: &str) -> Row {
        Row {
            kind: Kind::Item,
            id: id.into(),
            card_id: Some(id.into()),
            state: state.into(),
            title: "title".into(),
            mark: ' ',
            stop: None,
            detail: None,
            permit_kind: None,
            ask_options: Vec::new(),
            ops_ready: state == "awaiting_approval",
            drop_word: Some("drop".into()),
            pr_url: None,
            focus_job: None,
        }
    }

    fn job(id: &str, permit_kind: Option<&str>) -> Row {
        Row {
            kind: Kind::Job,
            id: id.into(),
            card_id: Some("k_parent".into()),
            state: "permit".into(),
            title: "grok:w".into(),
            mark: '*',
            stop: None,
            detail: Some("y / n / A".into()),
            permit_kind: permit_kind.map(str::to_string),
            ask_options: Vec::new(),
            ops_ready: false,
            drop_word: None,
            pr_url: None,
            focus_job: None,
        }
    }

    fn app(rows: Vec<Row>) -> App {
        let mut view = App::new();
        view.rows = rows;
        view
    }

    #[test]
    fn run_does_not_require_a_tty() {
        if io::stdout().is_terminal() {
            return;
        }
        let config = Config {
            profile: "default".into(),
            port: 7431,
            data_dir: std::path::PathBuf::from("/tmp/keel-tui-unused"),
            work_root: std::path::PathBuf::from("/tmp/keel-tui-unused"),
            runtime_dir: std::path::PathBuf::from("/tmp/keel-tui-unused"),
            socket_path: std::path::PathBuf::from("/tmp/keel-tui-unused/keel.sock"),
            lock_path: std::path::PathBuf::from("/tmp/keel-tui-unused/keel.lock"),
            db_path: std::path::PathBuf::from("/tmp/keel-tui-unused/keel.db"),
            docs_dir: std::path::PathBuf::from("/tmp/keel-tui-unused/docs"),
            publish_root: std::path::PathBuf::from("/tmp/keel-tui-unused/artifacts"),
            config_dir: std::path::PathBuf::from("/tmp/keel-tui-unused/config"),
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
            chat_skills: Vec::new(),
            remote: Default::default(),
            one_click_envs: Default::default(),
            artifacts: Default::default(),
            firmware: Default::default(),
            client: Default::default(),
            tui: Default::default(),
        };
        let err = run(&config, TuiOptions::default()).unwrap_err();
        assert!(err.to_string().contains("tty"), "{err}");
    }

    #[test]
    fn rpc_worker_drains_board_and_idle_events() {
        let _rm = crate::daemon::Rm(crate::daemon::scratch_dir());
        let (cfg, running) = crate::daemon::boot_at(&_rm.0).unwrap();
        let worker = RpcWorker::spawn(cfg, TuiOptions::default());
        worker.send(RpcCmd::Reload);
        let mut saw_board = false;
        let mut saw_idle = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && (!saw_board || !saw_idle) {
            while let Ok(event) = worker.events.try_recv() {
                match event {
                    RpcEvent::Frame(Ok(keel_wire::Response::Board(_))) => saw_board = true,
                    RpcEvent::Idle => saw_idle = true,
                    RpcEvent::Frame(Ok(_)) => {}
                    RpcEvent::Frame(Err(err)) => panic!("unexpected rpc error: {err}"),
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_board, "board frame was not delivered");
        assert!(saw_idle, "idle event was not delivered");
        drop(running);
    }

    #[test]
    fn the_list_approves_without_a_sha_and_the_comment_stays_on_the_card() {
        let mut app = app(vec![
            item("k_plan", "awaiting_plan_review"),
            item("k_merge", "awaiting_merge"),
            job("j_perm", Some("permission")),
            job("j_ask", Some("question")),
            job("j_idle", None),
        ]);
        assert_eq!(app.on_key(Key::Char('a')), vec![Effect::Approve { id: "k_plan".into() }]);
        assert!(app.on_key(Key::Char('n')).is_empty());
        assert_eq!(app.message, "comment is on the card");

        assert_eq!(app.on_key(Key::Char('o')), vec![Effect::LoadCard { id: "k_plan".into() }]);
        app.focus = Focus::Card;
        app.card = Some(sample_card("k_plan", "awaiting_plan_review"));
        app.on_key(Key::Char('n'));
        app.on_key(Key::Char('h'));
        app.on_key(Key::Char('i'));
        assert_eq!(
            app.on_key(Key::Submit),
            vec![Effect::Note { id: "k_plan".into(), text: "hi".into() }]
        );

        app.focus = Focus::List;
        assert!(app.on_key(Key::Char('m')).is_empty());
        assert_eq!(app.message, "merge confirm is only for awaiting_merge");
        app.on_key(Key::Down);
        assert!(app.on_key(Key::Char('m')).is_empty());
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        assert!(app.on_key(Key::Esc).is_empty());
        assert_eq!(app.message, "cancelled");
        app.on_key(Key::Char('m'));
        assert_eq!(app.on_key(Key::Char('y')), vec![Effect::Merge { id: "k_merge".into() }]);

        app.on_key(Key::Down);
        assert_eq!(
            app.on_key(Key::Char('y')),
            vec![Effect::Permit { kind: Kind::Job, id: "j_perm".into(), choice: "y".into() }]
        );
        assert_eq!(
            app.on_key(Key::Char('n')),
            vec![Effect::Permit { kind: Kind::Job, id: "j_perm".into(), choice: "n".into() }]
        );
        app.on_key(Key::Down);
        assert_eq!(
            app.on_key(Key::Char('2')),
            vec![Effect::Permit { kind: Kind::Job, id: "j_ask".into(), choice: "2".into() }]
        );
        app.on_key(Key::Down);
        let orphan = job("j_none", None);
        app.rows[4] = Row { card_id: None, ..orphan };
        assert!(app.on_key(Key::Char('o')).is_empty());
        assert_eq!(app.message, "that job has no card");
        assert!(app.on_key(Key::Char('a')).is_empty());
        assert!(app.on_key(Key::Char('d')).is_empty());
        assert!(app.on_key(Key::Char('i')).is_empty());
        assert_eq!(app.on_key(Key::Char('q')), vec![Effect::Quit]);
        assert_eq!(app.on_key(Key::Quit), vec![Effect::Quit]);
    }

    #[test]
    fn ctrl_s_submits_and_backspace_removes_one_scalar() {
        let mut app = app(vec![item("k_1", "inbox")]);
        app.focus = Focus::Card;
        app.card = Some(sample_card("k_1", "inbox"));
        app.on_key(Key::Char('n'));
        app.on_key(Key::Char('é'));
        assert_eq!(app.buffer, "é");
        app.on_key(Key::Backspace);
        assert!(app.buffer.is_empty());
        app.on_key(Key::Char('a'));
        app.on_key(Key::Enter);
        assert_eq!(app.buffer, "a\n");
        assert_eq!(map_key(KeyCode::Char('s'), KeyModifiers::CONTROL), Some(Key::Submit));
        assert_eq!(
            app.on_key(Key::Submit),
            vec![Effect::Note { id: "k_1".into(), text: "a\n".into() }]
        );
    }

    #[test]
    fn a_board_refresh_does_not_wipe_the_prompt() {
        let mut app = app(vec![item("k_1", "inbox")]);
        app.mode = Mode::Edit(Edit::Comment);
        app.buffer = "half".into();
        app.message = "noted inbox".into();
        apply_frame(
            &mut app,
            keel_wire::Response::Board(keel_wire::BoardSnap {
                items: vec![sample_board_row("k_1", "inbox")],
                permits: Vec::new(),
                plan_review: Vec::new(),
                feedback: Vec::new(),
            }),
        );
        assert_eq!(app.buffer, "half");
        assert!(matches!(app.mode, Mode::Edit(Edit::Comment)));
        assert_eq!(app.message, "noted inbox");
        assert_eq!(app.rows[0].id, "k_1");
    }

    #[test]
    fn needs_you_lists_human_actions_and_permits() {
        let mut conflict = sample_board_row("k_conflict", "merge_conflict");
        conflict.title = "Resolve me".into();
        let mut internal = sample_board_row("k_internal", "implementing");
        internal.title = "Agent working".into();
        let mut approval = sample_board_row("k_ok", "awaiting_approval");
        approval.title = "Approve me".into();
        let cache = BoardCache {
            items: vec![internal, conflict, approval],
            permits: vec![keel_wire::PermitMark {
                kind: keel_wire::TargetKind::Job,
                id: "j_permit".into(),
                item_id: Some("k_internal".into()),
                permit_kind: "permission".into(),
                text: "permit permission: bash".into(),
                options: Vec::new(),
            }],
            plan_review: Vec::new(),
            feedback: Vec::new(),
        };
        let rows = visible_rows(&cache, Filter::NeedsYou, "");
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert!(ids.contains(&"k_conflict"), "{ids:?}");
        assert!(ids.contains(&"k_ok"), "{ids:?}");
        assert!(ids.contains(&"j_permit"), "{ids:?}");
        assert!(!ids.contains(&"k_internal"), "{ids:?}");
        assert_eq!(rows[0].id, "k_conflict");
    }

    #[test]
    fn a_job_permit_stays_visible_in_a_filter_and_opens_its_parent() {
        let mut cache = BoardCache {
            items: vec![sample_board_row("k_1", "inbox")],
            permits: vec![keel_wire::PermitMark {
                kind: keel_wire::TargetKind::Job,
                id: "j_1".into(),
                item_id: Some("k_1".into()),
                permit_kind: "permission".into(),
                text: "permit permission: bash".into(),
                options: Vec::new(),
            }],
            plan_review: Vec::new(),
            feedback: Vec::new(),
        };
        let rows = visible_rows(&cache, Filter::All, "");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].kind, Kind::Job);
        assert_eq!(rows[1].card_id.as_deref(), Some("k_1"));
        cache.plan_review = vec!["k_1".into()];
        let filtered = visible_rows(&cache, Filter::PlanReview, "");
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[1].id, "j_1");
        let mut app = app(filtered);
        app.selected = 1;
        assert_eq!(app.on_key(Key::Enter), vec![Effect::LoadCard { id: "k_1".into() }]);
    }

    #[test]
    fn slash_narrows_by_title_and_escape_clears_it() {
        let mut keep = sample_board_row("k_keep", "inbox");
        keep.title = "Keep the row".into();
        let mut other = sample_board_row("k_other", "inbox");
        other.title = "Drop the latch".into();
        let mut app = app(Vec::new());
        app.cache.items = vec![keep, other];
        app.rows = visible_rows(&app.cache, Filter::All, "");
        assert_eq!(app.rows.len(), 2);
        app.focus = Focus::List;
        app.on_key(Key::Char('/'));
        for ch in ['k', 'e', 'e', 'p'] {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.rows.len(), 1);
        assert_eq!(app.rows[0].id, "k_keep");
        app.on_key(Key::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.query, "keep");
        assert_eq!(app.rows.len(), 1);
        app.on_key(Key::Char('/'));
        app.on_key(Key::Esc);
        assert!(app.query.is_empty());
        assert_eq!(app.rows.len(), 2);
    }

    #[test]
    fn feedback_lists_an_approval_card_beside_a_review() {
        let mut review = sample_board_row("k_job", "implementing");
        review.title = "Review the leaf".into();
        let mut approval = sample_board_row("k_ok", "awaiting_approval");
        approval.title = "Approve the dry run".into();
        let mut plan = sample_board_row("k_plan", "awaiting_plan_review");
        plan.title = "Plan stays on its own filter".into();
        let cache = BoardCache {
            items: vec![review, approval, plan],
            permits: Vec::new(),
            plan_review: vec!["k_plan".into()],
            feedback: vec![keel_wire::FeedbackRow {
                job_id: "j_1".into(),
                item_id: "k_job".into(),
            }],
        };
        let rows = visible_rows(&cache, Filter::Feedback, "");
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["k_job", "k_ok"]);
        let found = visible_rows(&cache, Filter::Feedback, "dry");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "k_ok");
    }

    #[test]
    fn actions_hit_the_frame_and_merge_does_not_push() {
        let merge = effect_request(&Effect::Merge { id: "k_1".into() }).unwrap();
        assert!(matches!(merge, keel_wire::Request::Merge { .. }));
        let rendered = format!("{merge:?}");
        assert!(!rendered.contains("push"));
        let approve = effect_request(&Effect::Approve { id: "k_1".into() }).unwrap();
        assert_eq!(approve, keel_wire::Request::Approve { id: "k_1".into() });
        assert!(effect_request(&Effect::Note { id: "a/b".into(), text: "x".into() }).is_none());
        let answer = effect_request(&Effect::Answer {
            kind: Kind::Item,
            id: "k_1".into(),
            picks: vec![vec!["React".into()]],
            others: vec![String::new()],
            notes: String::new(),
        })
        .unwrap();
        assert!(matches!(
            answer,
            keel_wire::Request::Answer { kind: keel_wire::TargetKind::Item, .. }
        ));
    }

    #[test]
    fn attention_order_matches_the_board_and_a_conflict_is_marked() {
        let mut cache = BoardCache {
            items: vec![
                sample_board_row("k_done", "done"),
                sample_board_row("k_bad", "merge_conflict"),
                sample_board_row("k_plan", "awaiting_plan_review"),
            ],
            permits: Vec::new(),
            plan_review: Vec::new(),
            feedback: Vec::new(),
        };
        cache.items[0].updated_at = "9".into();
        cache.items[1].updated_at = "1".into();
        cache.items[2].updated_at = "5".into();
        let rows = visible_rows(&cache, Filter::All, "");
        assert_eq!(rows[0].id, "k_bad");
        assert_eq!(rows[0].mark, '!');
        assert_eq!(rows[1].id, "k_plan");
        assert_eq!(rows[1].mark, '*');
        assert_eq!(rows[2].id, "k_done");
        assert_eq!(rows[2].mark, ' ');
    }

    fn lines_text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn card_actions_target_the_open_card_not_the_selected_row() {
        let mut app =
            app(vec![item("k_a", "awaiting_plan_review"), item("k_b", "awaiting_plan_review")]);
        app.selected = 1;
        app.focus = Focus::Card;
        app.card = Some(sample_card("k_a", "awaiting_plan_review"));
        assert_eq!(app.on_key(Key::Char('a')), vec![Effect::Approve { id: "k_a".into() }]);
        app.focus = Focus::List;
        assert_eq!(app.on_key(Key::Char('a')), vec![Effect::Approve { id: "k_b".into() }]);
    }

    #[test]
    fn a_card_reject_stays_on_the_open_card() {
        let mut app = app(vec![item("k_a", "awaiting_approval"), item("k_b", "awaiting_approval")]);
        app.selected = 1;
        app.focus = Focus::Card;
        app.card = Some(sample_card("k_a", "awaiting_approval"));
        assert!(app.on_key(Key::Char('x')).is_empty());
        assert!(matches!(app.mode, Mode::Edit(Edit::Reject)));
        app.buffer = "no".into();
        assert_eq!(
            app.on_key(Key::Submit),
            vec![Effect::Reject { id: "k_a".into(), text: "no".into() }]
        );
    }

    #[test]
    fn a_question_renders_its_header_body_description_and_preview() {
        let mut card = sample_card("k_q", "awaiting_plan_review");
        card.ask = Some(keel_wire::Ask {
            parts: vec![keel_wire::AskPart {
                header: "Pick one".into(),
                body: "The full question body".into(),
                multi: false,
                options: vec![keel_wire::AskOption {
                    label: "Keep".into(),
                    description: "Keeps the checkpoint".into(),
                    preview: "preview text".into(),
                }],
            }],
        });
        let mut view = App::new();
        view.card = Some(card.clone());
        let (lines, _) = talk_lines(&view, &card);
        let text = lines_text(&lines);
        assert!(text.contains("Question 1: Pick one"), "{text}");
        assert!(text.contains("The full question body"), "{text}");
        assert!(text.contains("1. Keep"), "{text}");
        assert!(text.contains("Keeps the checkpoint"), "{text}");
        assert!(text.contains("preview text"), "{text}");
    }

    #[test]
    fn an_unchanged_question_keeps_the_picks_and_notes() {
        let mut card = sample_card("k_q", "awaiting_plan_review");
        card.ask = Some(keel_wire::Ask {
            parts: vec![keel_wire::AskPart {
                header: "Pick one".into(),
                body: "Body".into(),
                multi: false,
                options: vec![keel_wire::AskOption {
                    label: "A".into(),
                    description: String::new(),
                    preview: String::new(),
                }],
            }],
        });
        let mut app = App::new();
        app.card = Some(card.clone());
        app.picks = vec![vec!["A".into()]];
        app.others = vec![String::new()];
        app.notes = "kept".into();
        apply_frame(&mut app, keel_wire::Response::Card(card.clone()));
        assert_eq!(app.picks, vec![vec!["A".to_string()]]);
        assert_eq!(app.notes, "kept");

        let mut changed = card;
        changed.ask.as_mut().unwrap().parts[0].header = "Changed".into();
        apply_frame(&mut app, keel_wire::Response::Card(changed));
        assert!(app.picks[0].is_empty());
        assert!(app.notes.is_empty());
    }

    #[test]
    fn entering_jobs_loads_the_selected_review() {
        let mut card = sample_card("k_1", "implementing");
        card.jobs = vec![keel_wire::JobRow {
            id: "j_1".into(),
            title: "job".into(),
            state: "ready_for_review".into(),
            kind: "code".into(),
            parent_id: None,
            container: false,
            outcome: None,
            failure: None,
            can_accept: false,
            can_fix: false,
            can_return: false,
            has_review: true,
        }];
        let mut app = app(vec![item("k_1", "implementing")]);
        app.focus = Focus::Card;
        app.card = Some(card);
        app.section = Section::Facts;
        assert!(app.on_key(Key::Char(']')).is_empty());
        assert_eq!(
            app.on_key(Key::Char(']')),
            vec![Effect::LoadReview { item_id: "k_1".into(), job_id: "j_1".into() }]
        );
    }

    #[test]
    fn scroll_clamps_and_help_scrolls() {
        let mut app = App::new();
        app.view_lines = 10;
        app.view_height = 4;
        app.section = Section::Facts;
        app.scroll_by(100);
        assert_eq!(app.scroll[0], 6);
        app.scroll_by(-100);
        assert_eq!(app.scroll[0], 0);

        app.mode = Mode::Help;
        app.on_key(Key::Char('j'));
        assert_eq!(app.help_scroll, 1);
        app.on_key(Key::PageDown);
        assert_eq!(app.help_scroll, 11);
    }

    #[test]
    fn project_key_scopes_the_list_and_ends_on_every_project() {
        let mut pilot = sample_board_row("k_pilot", "implementing");
        pilot.project = Some("pilot".into());
        let mut other = sample_board_row("k_other", "inbox");
        other.project = Some("release-train".into());
        let bare = sample_board_row("k_bare", "inbox");
        let cache = BoardCache {
            items: vec![pilot.clone(), other, bare],
            permits: Vec::new(),
            plan_review: Vec::new(),
            feedback: Vec::new(),
        };
        let ids = |rows: Vec<Row>| rows.into_iter().map(|row| row.id).collect::<Vec<_>>();
        assert_eq!(ids(scoped_rows(&cache, Filter::All, "", Some("pilot"))), ["k_pilot"]);
        assert_eq!(ids(scoped_rows(&cache, Filter::All, "", Some("quick"))), ["k_bare"]);
        assert_eq!(scoped_rows(&cache, Filter::All, "", None).len(), 3);
        let files = vec!["pilot".to_string()];
        let mut scope = None;
        let mut seen = Vec::new();
        loop {
            scope = next_scope(scope.as_deref(), &files, &cache.items);
            match scope.clone() {
                Some(name) => seen.push(name),
                None => break,
            }
        }
        assert_eq!(seen, ["pilot", "release-train", "quick"]);

        let mut app = App::new();
        app.cache = cache;
        app.refilter();
        app.on_key(Key::Char('P'));
        assert_eq!(app.scope.as_deref(), Some("pilot"));
        assert!(app.show_project);
        assert_eq!(app.rows.len(), 1);
        let lines = project_lines("pilot", None, &app.cache.items);
        assert!(lines.iter().any(|line| line.to_string().contains("open")));
    }

    #[test]
    fn m_modes_menu_switches_views_and_keeps_chat_hotkeys() {
        let mut board = app(vec![item("k_1", "inbox")]);
        board.on_key(Key::Char('F'));
        assert_eq!(board.view, View::Board);
        board.on_key(Key::Char('M'));
        assert_eq!(board.modes, Some(ModesPanel::Main { selected: 0 }));
        board.on_key(Key::Char('5'));
        assert_eq!(board.view, View::Flash);
        assert!(board.modes.is_none());
        board.on_key(Key::Esc);
        assert_eq!(board.view, View::Board);
        board.on_key(Key::Char('M'));
        board.on_key(Key::Char('6'));
        assert_eq!(board.view, View::Serial);
        board.on_key(Key::Esc);
        assert_eq!(board.view, View::Board);

        // The menu opens from card focus and closes without moving focus.
        board.focus = Focus::Card;
        board.on_key(Key::Char('M'));
        assert_eq!(board.modes, Some(ModesPanel::Main { selected: 0 }));
        board.on_key(Key::Char('M'));
        assert!(board.modes.is_none());
        assert_eq!(board.focus, Focus::Card);
        board.focus = Focus::List;

        // Projects submenu scopes the board and shows the project pane.
        board.on_key(Key::Char('M'));
        board.on_key(Key::Char('2'));
        assert_eq!(board.modes, Some(ModesPanel::Projects { selected: 0 }));
        board.on_key(Key::Char('j'));
        assert_eq!(board.modes, Some(ModesPanel::Projects { selected: 1 }));
        let effects = board.on_key(Key::Enter);
        assert!(effects.contains(&Effect::Refresh));
        assert_eq!(board.scope.as_deref(), Some("quick"));
        assert!(board.show_project);
        assert_eq!(board.view, View::Board);
        assert!(board.modes.is_none());

        // Remote chat entry surfaces the local-only guard.
        let mut remote = app(vec![item("k_1", "inbox")]);
        remote.options = TuiOptions {
            wire: Some("tls://ai.tail6629e.ts.net:7432".into()),
            token: Some("t".into()),
            local: false,
        };
        remote.on_key(Key::Char('M'));
        remote.on_key(Key::Char('4'));
        assert_eq!(remote.view, View::Board);
        assert!(remote.message.contains("local-only"), "{}", remote.message);
        remote.on_key(Key::Char('g'));
        assert_eq!(remote.view, View::Board);
        assert!(remote.message.contains("local-only"), "{}", remote.message);

        // Local `g` and `V` still open and leave chat.
        let mut local = app(vec![item("k_1", "inbox")]);
        local.on_key(Key::Char('g'));
        assert_eq!(local.view, View::Chat);
        local.chat = Some(chat::ChatState::test_state());
        assert_eq!(local.on_key(Key::Char('V')), vec![Effect::Refresh]);
        assert_eq!(local.view, View::Board);
    }

    #[test]
    fn modes_menu_respects_editing_chat_and_serial_modes() {
        let mut editing = app(vec![item("k_1", "inbox")]);
        editing.mode = Mode::Edit(Edit::Search);
        editing.on_key(Key::Char('M'));
        assert!(editing.modes.is_none());
        assert!(editing.buffer.contains('M'), "{}", editing.buffer);

        let mut chatting = app(vec![item("k_1", "inbox")]);
        chatting.view = View::Chat;
        chatting.chat = Some(chat::ChatState::test_state());
        chatting.on_key(Key::Char('i'));
        chatting.on_key(Key::Char('M'));
        assert!(chatting.modes.is_none());
        assert!(chatting.chat.as_ref().unwrap().input_text().contains('M'));

        let mut raw = app(vec![item("k_1", "inbox")]);
        raw.view = View::Serial;
        raw.on_key(Key::Char('s'));
        assert!(!raw.serial.can_open_modes());
        raw.on_key(Key::Char('M'));
        assert!(raw.modes.is_none());
        raw.on_key(Key::Esc);
        assert!(raw.serial.can_open_modes());
        raw.on_key(Key::Char('M'));
        assert!(raw.modes.is_some());
    }

    #[test]
    fn modes_popup_renders_all_entries_and_project_picker() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        fn screen(buffer: &ratatui::buffer::Buffer) -> String {
            let mut out = String::new();
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    out.push_str(buffer[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        }
        let mut app = app(vec![item("k_1", "inbox")]);
        app.options = TuiOptions {
            wire: Some("tls://ai.tail6629e.ts.net:7432".into()),
            token: Some("t".into()),
            local: false,
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let panel = ModesPanel::Main { selected: 0 };
        terminal
            .draw(|frame| draw_modes(frame, &app, &panel))
            .unwrap();
        let text = screen(terminal.backend().buffer());
        for expected in [
            "modes",
            "Board",
            "Projects",
            "Calendar",
            "Orchestrator chat",
            "local only",
            "Flash",
            "Serial monitor",
            "Home",
            "1-7 jump",
        ] {
            assert!(text.contains(expected), "missing {expected:?}:\n{text}");
        }
        app.scope = Some("quick".into());
        let panel = ModesPanel::Projects { selected: 1 };
        terminal
            .draw(|frame| draw_modes(frame, &app, &panel))
            .unwrap();
        let text = screen(terminal.backend().buffer());
        for expected in ["projects", "all projects", "quick", "current"] {
            assert!(text.contains(expected), "missing {expected:?}:\n{text}");
        }
    }

    #[test]
    fn plan_action_maps_to_wire_v8() {
        assert_eq!(
            effect_request(&Effect::Plan { id: "k_1".into() }).unwrap(),
            keel_wire::Request::StartPlan { id: "k_1".into() }
        );
    }

    #[test]
    fn set_project_goes_over_wire_v8() {
        let request = effect_request(&Effect::SetProject { id: "k_1".into(), project: "pilot".into() })
            .unwrap();
        assert_eq!(
            request,
            keel_wire::Request::SetProject {
                id: "k_1".into(),
                project: Some("pilot".into()),
            }
        );
        assert!(effect_request(&Effect::SetProject { id: "k_1".into(), project: "bad tag".into() }).is_none());
    }

    #[test]
    fn needs_you_includes_revision_requests_and_queued_manual_jobs() {
        let revision = sample_board_row("k_rev", "revision_requested");
        let manual = sample_board_row("k_manual", "awaiting_implementation");
        let mut manual = manual;
        manual.jobs = vec![keel_wire::JobRow {
            id: "j_manual".into(),
            title: "manual".into(),
            state: "queued".into(),
            kind: "manual".into(),
            parent_id: None,
            container: false,
            outcome: None,
            failure: None,
            can_accept: false,
            can_fix: false,
            can_return: false,
            has_review: false,
        }];
        let internal = sample_board_row("k_work", "implementing");
        let cache = BoardCache {
            items: vec![revision, manual, internal],
            permits: Vec::new(),
            plan_review: Vec::new(),
            feedback: Vec::new(),
        };
        let rows = visible_rows(&cache, Filter::NeedsYou, "");
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert!(ids.contains(&"k_rev"), "{ids:?}");
        assert!(ids.contains(&"k_manual"), "{ids:?}");
        assert_eq!(ids.len(), 2, "{ids:?}");
    }

    #[test]
    fn stale_needs_on_a_dropped_card_hide_in_the_tui() {
        let mut card = sample_card("k_drop", "dropped");
        card.needs = vec![keel_wire::NeedsStep {
            label: "log in".into(),
            command: "cms auth login".into(),
            check: String::new(),
        }];
        assert!(!rest_lines(&card).iter().any(|line| line_text(line).contains("NEEDS YOU")));
        let mut app = app(vec![item("k_drop", "dropped")]);
        app.focus = Focus::Card;
        app.card = Some(card);
        assert!(app.on_key(Key::Char('R')).is_empty());
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn needs_you_retry_key_confirms_and_targets_the_open_card() {
        let mut card = sample_card("k_needs", "awaiting_approval");
        card.needs = vec![keel_wire::NeedsStep {
            label: "log in".into(),
            command: "cms auth login".into(),
            check: "cms auth status".into(),
        }];
        let mut app = app(vec![item("k_other", "awaiting_approval")]);
        app.focus = Focus::Card;
        app.card = Some(card);
        assert!(app.on_key(Key::Char('R')).is_empty());
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        assert_eq!(
            app.on_key(Key::Char('y')),
            vec![Effect::RetryNeeds { id: "k_needs".into() }]
        );
    }

    #[test]
    fn plan_key_confirms_on_an_inbox_card_only() {
        let mut app = app(vec![item("k_in", "inbox")]);
        app.focus = Focus::Card;
        app.card = Some(sample_card("k_in", "inbox"));
        assert!(app.on_key(Key::Char('S')).is_empty());
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        assert_eq!(app.on_key(Key::Char('y')), vec![Effect::Plan { id: "k_in".into() }]);

        app.card = Some(sample_card("k_in", "planning"));
        assert!(app.on_key(Key::Char('S')).is_empty());
        assert!(!matches!(app.mode, Mode::Confirm { .. }));
        assert_eq!(app.message, "planning starts only from inbox");
    }

    #[test]
    fn waive_key_closes_the_first_open_note_after_asking() {
        let mut card = sample_card("k_w", "awaiting_plan_review");
        card.open_points = vec![
            keel_wire::Point { id: "p_done".into(), text: "old".into(), status: "resolved".into() },
            keel_wire::Point { id: "p_1".into(), text: "check the logs\nmore".into(), status: "open".into() },
            keel_wire::Point { id: "p_2".into(), text: "second".into(), status: "open".into() },
        ];
        let mut app = app(vec![item("k_w", "awaiting_plan_review")]);
        app.focus = Focus::Card;
        app.card = Some(card);
        assert!(app.on_key(Key::Char('W')).is_empty());
        let Mode::Confirm { prompt, .. } = &app.mode else { panic!("no confirm") };
        assert!(prompt.contains("1 of 2") && prompt.contains("check the logs"), "{prompt}");
        assert_eq!(
            app.on_key(Key::Char('y')),
            vec![Effect::Waive { id: "k_w".into(), point_id: "p_1".into() }]
        );
        assert_eq!(
            effect_request(&Effect::Waive { id: "k_w".into(), point_id: "p_1".into() }).unwrap(),
            keel_wire::Request::Waive {
                id: "k_w".into(),
                point_id: "p_1".into(),
                reason: None,
            }
        );
        assert!(effect_request(&Effect::Waive { id: "k_w".into(), point_id: "a/b".into() }).is_none());

        app.card.as_mut().unwrap().open_points.clear();
        assert!(app.on_key(Key::Char('W')).is_empty());
        assert_eq!(app.message, "no open note on this card");
    }

    #[test]
    fn resolve_pr_asks_before_it_can_push() {
        let mut card = sample_card("k_1", "merged");
        card.pr_url = Some("https://example.test/pr/1".into());
        let mut app = app(vec![item("k_1", "merged")]);
        app.focus = Focus::Card;
        app.card = Some(card);
        assert!(app.on_key(Key::Char('C')).is_empty());
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        assert_eq!(app.on_key(Key::Char('y')), vec![Effect::ResolvePr { id: "k_1".into() }]);
    }

    #[test]
    fn a_permit_keeps_its_full_text_for_the_detail_pane() {
        let permits = vec![keel_wire::PermitMark {
            kind: keel_wire::TargetKind::Item,
            id: "k_1".into(),
            item_id: None,
            permit_kind: "permission".into(),
            text: "first line\nsecond line".into(),
            options: Vec::new(),
        }];
        let rows = place_permits(vec![item("k_1", "inbox")], &permits);
        assert_eq!(rows[0].detail.as_deref(), Some("first line\nsecond line"));
    }

    fn sample_card(id: &str, state: &str) -> keel_wire::CardSnap {
        keel_wire::CardSnap {
            id: id.into(),
            title: "title".into(),
            state: state.into(),
            project: None,
            source: "board".into(),
            created_at: "t".into(),
            updated_at: "t".into(),
            repo: None,
            target_branch: None,
            kind: "code".into(),
            link: None,
            drop_reason: None,
            drop_word: Some("drop".into()),
            fixer: None,
            pr_url: None,
            failures: Vec::new(),
            results: Vec::new(),
            file_note: None,
            integrate_worktree: None,
            body: String::new(),
            has_plan: false,
            summary: String::new(),
            sections: Vec::new(),
            open_points: Vec::new(),
            plan_rev: 0,
            plan_jobs: Vec::new(),
            jobs: Vec::new(),
            ask: None,
            pane_wait: None,
            turns: Vec::new(),
            messages: Vec::new(),
            teams_on: false,
            can_compose: false,
            diff: None,
            ops_ready: false,
            ops_note: None,
            needs: Vec::new(),
            repo_open: false,
            comment_open: true,
        }
    }

    #[test]
    fn angle_brackets_resize_the_list_and_do_nothing_else() {
        let mut app = App::new();
        assert_eq!(app.list_width, LIST_WIDTH);
        assert!(app.on_key(Key::Char('<')).is_empty());
        assert_eq!(app.list_width, LIST_WIDTH - 4);
        assert!(app.message.starts_with("list width "));
        app.focus = Focus::Card;
        assert!(app.on_key(Key::Char('>')).is_empty());
        assert_eq!(app.list_width, LIST_WIDTH);
        app.focus = Focus::List;
        app.list_width = LIST_MIN;
        app.on_key(Key::ResizeLeft);
        assert_eq!(app.list_width, LIST_MIN);
        app.list_width = LIST_MAX;
        app.on_key(Key::ResizeRight);
        assert_eq!(app.list_width, LIST_MAX);
        assert_eq!(
            map_key(KeyCode::Left, KeyModifiers::SHIFT),
            Some(Key::ResizeLeft)
        );
        assert_eq!(
            map_key(KeyCode::Right, KeyModifiers::SHIFT),
            Some(Key::ResizeRight)
        );
        assert_eq!(map_key(KeyCode::Left, KeyModifiers::NONE), Some(Key::Left));
        app.list_width = LIST_WIDTH;
        app.on_key(Key::Left);
        assert_eq!(app.list_width, LIST_WIDTH, "bare arrows must not resize");
        app.focus = Focus::Card;
        app.on_key(Key::ResizeLeft);
        assert_eq!(app.list_width, LIST_WIDTH - 4);
        assert_eq!(list_pane_width(60, 80), 56);
        assert_eq!(list_pane_width(36, 120), 36);
    }

    #[test]
    fn states_read_as_words_and_a_plan_keeps_markdown() {
        assert_eq!(human_state("awaiting_plan_review"), "plan review");
        assert_eq!(human_state("merge_conflict"), "conflict");
        assert_eq!(short_time("2026-12-09T22:02:18.123Z"), "2026-12-09 22:02");
        let lines = render_plan(
            "Ship **the** board",
            &[keel_wire::Section { heading: "Steps".into(), body: "- one\n- two".into() }],
            &[],
            2,
            2,
        );
        let summary =
            lines.iter().find(|line| line.spans.iter().any(|span| span.content.contains("the")));
        let summary = summary.expect("summary");
        assert!(summary
            .spans
            .iter()
            .any(|span| span.content == "the" && span.style.add_modifier.contains(Modifier::BOLD)));
        assert!(lines.iter().any(|line| {
            line.spans.iter().any(|span| span.content.contains('•'))
                && line.spans.iter().any(|span| span.content.contains("one"))
        }));
    }

    fn sample_board_row(id: &str, state: &str) -> keel_wire::BoardRow {
        keel_wire::BoardRow {
            id: id.into(),
            title: "title".into(),
            state: state.into(),
            updated_at: "1".into(),
            project: None,
            latest: None,
            note: None,
            reason: None,
            pr_url: None,
            link: None,
            fixer_passes: None,
            fixer_cap: None,
            ops_ready: false,
            ops_note: None,
            needs: Vec::new(),
            diff_excerpt: None,
            jobs: Vec::new(),
            has_question: false,
            pane_wait: None,
            drop_word: Some("drop".into()),
            integrate_worktree: None,
        }
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn an_open_card_is_refetched_only_when_its_row_moves() {
        let mut app = app(Vec::new());
        app.cache.items = vec![sample_board_row("k_1", "inbox")];
        let mut card = sample_card("k_1", "inbox");
        card.updated_at = "1".into();
        app.card = Some(card);
        assert!(stale_open_card(&app).is_none());

        app.cache.items[0].state = "awaiting_plan_review".into();
        assert_eq!(stale_open_card(&app).as_deref(), Some("k_1"));

        app.cache.items[0].state = "inbox".into();
        app.cache.items[0].updated_at = "2".into();
        assert_eq!(stale_open_card(&app).as_deref(), Some("k_1"));
    }

    #[test]
    fn a_new_plan_revision_drops_the_older_copy() {
        let mut app = app(Vec::new());
        let mut card = sample_card("k_1", "awaiting_plan_review");
        card.plan_rev = 1;
        app.card = Some(card.clone());
        app.plan = Some(keel_wire::PlanSnap {
            id: "k_1".into(),
            title: "title".into(),
            state: "awaiting_plan_review".into(),
            summary: "first".into(),
            rev: 1,
            updated_at: "t".into(),
            sections: Vec::new(),
            jobs: Vec::new(),
            open_points: Vec::new(),
        });
        card.summary = "same revision".into();
        apply_frame(&mut app, keel_wire::Response::Card(card.clone()));
        assert!(app.plan.is_some());
        assert_eq!(app.card.as_ref().unwrap().summary, "same revision");

        card.plan_rev = 2;
        card.summary = "second".into();
        apply_frame(&mut app, keel_wire::Response::Card(card));
        assert!(app.plan.is_none());
        assert_eq!(app.card.as_ref().unwrap().plan_rev, 2);
    }

    #[test]
    fn planned_jobs_are_listed_until_approve_creates_rows() {
        let mut app = app(Vec::new());
        app.focus = Focus::Card;
        app.section = Section::Jobs;
        let mut card = sample_card("k_1", "awaiting_plan_review");
        card.plan_jobs = vec![
            keel_wire::PlanJob {
                id: None,
                parent_id: None,
                title: "Walk".into(),
                acceptance: "listed".into(),
                kind: "code".into(),
                container: true,
            },
            keel_wire::PlanJob {
                id: None,
                parent_id: Some("box".into()),
                title: "Read the log".into(),
                acceptance: String::new(),
                kind: "findings".into(),
                container: false,
            },
        ];
        app.card = Some(card.clone());
        let (lines, cursor) = jobs_lines(&app, &card);
        let text = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(text.contains("planned"), "{text}");
        assert!(text.contains("Walk"), "{text}");
        assert!(text.contains("listed"), "{text}");
        assert!(text.contains("findings"), "{text}");
        assert!(text.contains("container"), "{text}");
        assert!(!text.contains("a accept"), "{text}");
        assert_eq!(cursor, Some(0));

        app.on_key(Key::Char('j'));
        assert_eq!(app.job_cursor, 1);
        assert!(app.on_key(Key::Char('F')).is_empty());
        assert_eq!(app.message, "this job is only planned");
        assert!(app.on_key(Key::Char('b')).is_empty());
        assert_eq!(app.message, "this job is only planned");

        card.jobs = vec![keel_wire::JobRow {
            id: "j_1".into(),
            title: "Walk".into(),
            state: "queued".into(),
            kind: "code".into(),
            parent_id: None,
            container: false,
            outcome: None,
            failure: None,
            can_accept: false,
            can_fix: false,
            can_return: false,
            has_review: false,
        }];
        let (lines, _) = jobs_lines(&app, &card);
        let text = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(text.contains("queued"), "{text}");
        assert!(!text.contains("planned"), "{text}");
    }

    fn job_row(id: &str, accept: bool) -> keel_wire::JobRow {
        keel_wire::JobRow {
            id: id.into(),
            title: id.into(),
            state: "feedback_pending".into(),
            kind: "code".into(),
            parent_id: None,
            container: false,
            outcome: None,
            failure: None,
            can_accept: accept,
            can_fix: false,
            can_return: false,
            has_review: false,
        }
    }

    #[test]
    fn capital_a_accepts_every_ready_job_unless_a_permit_is_selected() {
        let mut app = app(vec![item("k_1", "implementing")]);
        app.focus = Focus::Card;
        let mut card = sample_card("k_1", "implementing");
        card.jobs = vec![job_row("j_yes", true), job_row("j_no", false), job_row("j_also", true)];
        app.card = Some(card);
        assert_eq!(
            app.on_key(Key::Char('A')),
            vec![
                Effect::Accept { item_id: "k_1".into(), job_id: "j_yes".into() },
                Effect::Accept { item_id: "k_1".into(), job_id: "j_also".into() },
            ]
        );

        app.rows = vec![job("j_perm", Some("permission"))];
        app.selected = 0;
        assert_eq!(
            app.on_key(Key::Char('A')),
            vec![Effect::Permit { kind: Kind::Job, id: "j_perm".into(), choice: "A".into() }]
        );

        app.rows = vec![item("k_1", "implementing")];
        app.selected = 0;
        app.card.as_mut().unwrap().jobs = vec![job_row("j_no", false)];
        assert!(app.on_key(Key::Char('A')).is_empty());
        assert_eq!(app.message, "no job is ready to accept");
    }

    fn rendered_cells(app: &mut App, width: u16, height: u16) -> Vec<(String, Color, Color, Modifier)> {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| (cell.symbol().to_string(), cell.fg, cell.bg, cell.modifier))
            .collect()
    }

    fn rendered_text(app: &mut App, width: u16, height: u16) -> String {
        let cells = rendered_cells(app, width, height);
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(&cells[(y * width + x) as usize].0);
            }
            out.push('\n');
        }
        out
    }

    fn cell_at<'a>(
        cells: &'a [(String, Color, Color, Modifier)],
        width: u16,
        x: u16,
        y: u16,
    ) -> &'a (String, Color, Color, Modifier) {
        &cells[(y * width + x) as usize]
    }

    #[test]
    fn seasonal_empty_board_draws_tree_and_snowman() {
        let mut app = self::app(Vec::new());
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let text = rendered_text(&mut app, 100, 30);
        assert!(text.contains("no cards"), "{text}");
        assert!(text.contains("enter opens the card here"), "{text}");
        assert!(text.contains('✦'), "tree missing: {text}");
        assert!(text.contains("___"), "snowman missing: {text}");
    }

    #[test]
    fn seasonal_populated_board_only_paints_blank_cells() {
        let mut row = item("k_1", "inbox");
        row.title = "KeepMe".into();
        let mut app = self::app(vec![row]);
        app.seasonal = seasonal::test_state(false, true, 42, 0);
        let base = rendered_cells(&mut app, 100, 30);
        let base_text = rendered_text(&mut app, 100, 30);
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let active = rendered_cells(&mut app, 100, 30);
        assert!(base_text.contains("KeepMe"), "{base_text}");
        let mut changed = 0;
        for (index, (old, new)) in base.iter().zip(active.iter()).enumerate() {
            if old != new {
                assert_eq!(old.0, " ", "seasonal paint replaced content at cell {index}");
                changed += 1;
            }
        }
        assert!(changed > 0, "seasonal visuals did not paint anything");
    }

    #[test]
    fn seasonal_popups_stay_clean() {
        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.on_key(Key::Char('M'));
        assert!(app.modes.is_some());
        app.seasonal = seasonal::test_state(false, true, 42, 0);
        let base = rendered_cells(&mut app, 100, 40);
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let active = rendered_cells(&mut app, 100, 40);
        let popup = Rect { x: 14, y: 15, width: 72, height: 10 };
        for y in popup.top()..popup.bottom() {
            for x in popup.left()..popup.right() {
                assert_eq!(
                    cell_at(&base, 100, x, y),
                    cell_at(&active, 100, x, y),
                    "modes popup changed at {x},{y}"
                );
            }
        }

        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.on_key(Key::Char('?'));
        app.seasonal = seasonal::test_state(false, true, 42, 0);
        let base = rendered_cells(&mut app, 100, 40);
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let active = rendered_cells(&mut app, 100, 40);
        let help_area = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(0),
            Constraint::Length(1),
        ])
        .split(Rect::new(0, 0, 100, 40))[0];
        let width = help_area.width.min(64);
        let max_height = help_area.height.saturating_sub(4).max(6);
        let height = (help_lines().len() as u16 + 2).min(max_height);
        let x = help_area.x + help_area.width.saturating_sub(width) / 2;
        let y = help_area.y + help_area.height.saturating_sub(height) / 2;
        for yy in y..y + height {
            for xx in x..x + width {
                assert_eq!(
                    cell_at(&base, 100, xx, yy),
                    cell_at(&active, 100, xx, yy),
                    "help popup changed at {xx},{yy}"
                );
            }
        }

        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.mode = Mode::Edit(Edit::Search);
        app.seasonal = seasonal::test_state(false, true, 42, 0);
        let base = rendered_cells(&mut app, 100, 30);
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let active = rendered_cells(&mut app, 100, 30);
        let chunks = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(editor_height(&app)),
            Constraint::Length(1),
        ])
        .split(Rect::new(0, 0, 100, 30));
        let prompt = chunks[1];
        for yy in prompt.top()..prompt.bottom() {
            for xx in prompt.left()..prompt.right() {
                assert_eq!(
                    cell_at(&base, 100, xx, yy),
                    cell_at(&active, 100, xx, yy),
                    "prompt changed at {xx},{yy}"
                );
            }
        }
    }

    #[test]
    fn seasonal_narrow_terminal_and_clean_views() {
        let mut app = self::app(Vec::new());
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let text = rendered_text(&mut app, 60, 18);
        assert!(!text.contains("___"), "snowman should not fit: {text}");
        assert!(!text.contains("/."), "tree should not fit: {text}");
        let _ = rendered_text(&mut app, 40, 10);

        for view in [View::Flash, View::Serial] {
            let mut app = self::app(vec![item("k_1", "inbox")]);
            app.view = view;
            app.seasonal = seasonal::test_state(false, true, 42, 0);
            let base = rendered_cells(&mut app, 100, 30);
            app.seasonal = seasonal::test_state(true, true, 42, 0);
            let active = rendered_cells(&mut app, 100, 30);
            assert_eq!(base, active, "{view:?} should stay clean");
        }

        let mut calendar = self::app(Vec::new());
        calendar.view = View::Calendar;
        calendar.seasonal = seasonal::test_state(true, true, 42, 0);
        let text = rendered_text(&mut calendar, 120, 30);
        assert!(text.contains("nothing scheduled"), "{text}");
        assert!(text.contains("___"), "calendar snowman missing: {text}");
    }

    #[test]
    fn seasonal_toggle_only_in_normal_board_and_calendar() {
        let mut app = self::app(vec![item("k_1", "inbox")]);
        assert!(!app.seasonal.active);
        app.on_key(Key::Char('*'));
        assert!(app.seasonal.active);
        assert!(app.message.contains("on"), "{}", app.message);
        app.on_key(Key::Char('*'));
        assert!(!app.seasonal.active);
        assert!(app.message.contains("off"), "{}", app.message);

        app.view = View::Calendar;
        app.on_key(Key::Char('*'));
        assert!(app.seasonal.active);
        app.view = View::Board;

        let mut editing = self::app(vec![item("k_1", "inbox")]);
        editing.on_key(Key::Char('/'));
        editing.on_key(Key::Char('*'));
        assert!(!editing.seasonal.active);
        assert!(editing.buffer.contains('*'), "{}", editing.buffer);

        let mut chatting = self::app(vec![item("k_1", "inbox")]);
        chatting.view = View::Chat;
        chatting.chat = Some(chat::ChatState::test_state());
        chatting.on_key(Key::Char('i'));
        chatting.on_key(Key::Char('*'));
        assert!(!chatting.seasonal.active);
        assert!(chatting.chat.as_ref().unwrap().input_text().contains('*'));

        let mut raw = self::app(vec![item("k_1", "inbox")]);
        raw.view = View::Serial;
        raw.on_key(Key::Char('s'));
        raw.on_key(Key::Char('*'));
        assert!(!raw.seasonal.active);
    }

    fn home_sample_app() -> App {
        let mut app = self::app(Vec::new());
        app.view = View::Home;
        app.home.sync = SyncStatus::Connected;
        app.home.ever_loaded = true;
        let mut conflict = sample_board_row("k_1", "merge_conflict");
        conflict.title = "Fix merge on feature".into();
        let mut merged = sample_board_row("k_2", "merged");
        merged.title = "Ship project".into();
        app.cache.items = vec![conflict, merged];
        app.refilter();
        app
    }

    #[test]
    fn home_renders_logo_attention_counts_and_modes() {
        let mut app = home_sample_app();
        let text = rendered_text(&mut app, 120, 34);
        for expected in [
            "keel",
            "╲╱",
            "local queue · pipeline",
            "connected · local (default)",
            "needs you: 1",
            "conflicts: 1",
            "Fix merge on feature",
            "1. Board",
            "2. Projects",
            "3. Calendar",
            "4. Orchestrator chat",
            "5. Flash",
            "6. Serial monitor",
            "HOME",
        ] {
            assert!(text.contains(expected), "missing {expected:?}:\n{text}");
        }
    }

    #[test]
    fn home_layouts_render_without_panic_and_keep_logo_or_modes() {
        for (width, height, expected) in [
            (120, 34, "local queue · pipeline"),
            (80, 24, "Board"),
            (60, 18, "Board"),
            (40, 10, "KEEL"),
        ] {
            let mut app = home_sample_app();
            let text = rendered_text(&mut app, width, height);
            assert!(text.contains(expected), "missing {expected:?} at {width}x{height}:\n{text}");
            assert!(text.contains("HOME") || height < 10, "status missing at {width}x{height}");
        }
    }

    #[test]
    fn home_loading_error_and_remote_states() {
        let mut loading = self::app(Vec::new());
        loading.view = View::Home;
        let text = rendered_text(&mut loading, 120, 34);
        assert!(text.contains("connecting"), "{text}");
        assert!(text.contains("loading board"), "{text}");
        assert!(text.contains("HOME"), "{text}");

        let mut error = self::app(Vec::new());
        error.view = View::Home;
        error.home.sync = SyncStatus::Error("daemon is not connected".into());
        let text = rendered_text(&mut error, 120, 34);
        assert!(text.contains("offline"), "{text}");
        assert!(text.contains("daemon is not connected"), "{text}");
        assert!(text.contains("reconnect"), "{text}");
        assert_eq!(error.on_key(Key::Char('r')), vec![Effect::Refresh]);

        let mut remote = home_sample_app();
        remote.options = TuiOptions {
            wire: Some("tls://ai.tail6629e.ts.net:7432".into()),
            token: Some("t".into()),
            local: false,
        };
        let text = rendered_text(&mut remote, 120, 34);
        assert!(text.contains("connected · remote:ai.tail6629e.ts.net"), "{text}");
        assert!(text.contains("local only"), "{text}");
        assert!(text.contains("remote queue · pipeline"), "{text}");
        assert!(remote.on_key(Key::Char('4')).is_empty());
        assert_eq!(remote.view, View::Home);
        assert!(remote.message.contains("local-only"), "{}", remote.message);
        assert!(remote.on_key(Key::Char('g')).is_empty());
        assert_eq!(remote.view, View::Home);
    }

    #[test]
    fn home_navigation_modes_attention_and_filing() {
        let mut app = home_sample_app();
        assert_eq!(app.home.focus, HomeFocus::Modes);
        assert_eq!(app.home.mode_cursor, 0);
        app.on_key(Key::Char('j'));
        assert_eq!(app.home.mode_cursor, 1);
        app.on_key(Key::Char('k'));
        assert_eq!(app.home.mode_cursor, 0);
        app.on_key(Key::Char('2'));
        assert!(matches!(app.modes, Some(ModesPanel::Projects { .. })));
        app.on_key(Key::Esc);
        assert!(matches!(app.modes, Some(ModesPanel::Main { .. })));
        app.on_key(Key::Char('M'));

        let mut app = home_sample_app();
        app.on_key(Key::Char('5'));
        assert_eq!(app.view, View::Flash);
        assert_eq!(app.on_key(Key::Esc), vec![Effect::Refresh]);
        assert_eq!(app.view, View::Home);

        let mut app = home_sample_app();
        app.on_key(Key::Char('6'));
        assert_eq!(app.view, View::Serial);
        assert_eq!(app.on_key(Key::Esc), vec![Effect::Refresh]);
        assert_eq!(app.view, View::Home);

        let mut app = home_sample_app();
        app.on_key(Key::Char('b'));
        assert_eq!(app.view, View::Board);
        assert_eq!(app.filter, Filter::All);
        let _ = app.on_key(Key::Char('H'));
        app.view = View::Home;
        app.on_key(Key::Char('n'));
        assert_eq!(app.view, View::Board);
        assert_eq!(app.filter, Filter::NeedsYou);

        let mut app = home_sample_app();
        app.on_key(Key::Char('i'));
        assert!(matches!(app.mode, Mode::Edit(Edit::Inbox)));
        for ch in "new card".chars() {
            app.on_key(Key::Char(ch));
        }
        let effects = app.on_key(Key::Submit);
        assert!(matches!(effects.as_slice(), [Effect::Inbox { text }] if text == "new card"));

        let mut app = home_sample_app();
        app.on_key(Key::Tab);
        assert_eq!(app.home.focus, HomeFocus::Attention);
        let effects = app.on_key(Key::Enter);
        assert_eq!(app.view, View::Board);
        assert_eq!(app.focus, Focus::Card);
        assert!(matches!(effects.as_slice(), [Effect::LoadCard { id }] if id == "k_1"));
    }

    #[test]
    fn home_return_key_and_modes_entry() {
        let mut app = self::app(vec![item("k_1", "inbox")]);
        assert_eq!(app.view, View::Board);
        app.on_key(Key::Char('H'));
        assert_eq!(app.view, View::Home);
        assert_eq!(app.home.focus, HomeFocus::Modes);

        // M modes menu still maps 1-6 and adds 7/0 for Home.
        app.on_key(Key::Char('M'));
        app.on_key(Key::Char('1'));
        assert_eq!(app.view, View::Board);
        app.on_key(Key::Char('M'));
        app.on_key(Key::Char('7'));
        assert_eq!(app.view, View::Home);
        app.on_key(Key::Char('M'));
        app.on_key(Key::Char('0'));
        assert_eq!(app.view, View::Home);

        // H works from Calendar/Chat/Flash/Serial normal modes.
        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.view = View::Calendar;
        app.on_key(Key::Char('H'));
        assert_eq!(app.view, View::Home);
        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.view = View::Chat;
        app.on_key(Key::Char('H'));
        assert_eq!(app.view, View::Home);
        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.view = View::Flash;
        app.on_key(Key::Char('H'));
        assert_eq!(app.view, View::Home);
        let mut app = self::app(vec![item("k_1", "inbox")]);
        app.view = View::Serial;
        app.on_key(Key::Char('H'));
        assert_eq!(app.view, View::Home);

        // H stays literal while editing, chat typing, or serial raw mode.
        let mut editing = self::app(vec![item("k_1", "inbox")]);
        editing.mode = Mode::Edit(Edit::Search);
        editing.on_key(Key::Char('H'));
        assert_eq!(editing.view, View::Board);
        assert!(editing.buffer.contains('H'));

        let mut chatting = self::app(vec![item("k_1", "inbox")]);
        chatting.view = View::Chat;
        chatting.chat = Some(chat::ChatState::test_state());
        chatting.on_key(Key::Char('i'));
        chatting.on_key(Key::Char('H'));
        assert_eq!(chatting.view, View::Chat);
        assert!(chatting.chat.as_ref().unwrap().input_text().contains('H'));

        let mut raw = self::app(vec![item("k_1", "inbox")]);
        raw.view = View::Serial;
        raw.on_key(Key::Char('s'));
        raw.on_key(Key::Char('H'));
        assert_eq!(raw.view, View::Serial);
    }

    #[test]
    fn home_seasonal_paints_only_blank_cells_and_stays_in_home() {
        let mut app = home_sample_app();
        app.seasonal = seasonal::test_state(false, true, 42, 0);
        let base = rendered_cells(&mut app, 120, 34);
        app.seasonal = seasonal::test_state(true, true, 42, 0);
        let active = rendered_cells(&mut app, 120, 34);
        let mut changed = 0;
        for (index, (old, new)) in base.iter().zip(active.iter()).enumerate() {
            if old != new {
                assert!(
                    old.0 == " " || old.0 == "─",
                    "seasonal paint replaced content at {index}: {:?}",
                    old.0
                );
                changed += 1;
            }
        }
        assert!(changed > 0, "seasonal visuals did not paint on Home");
        let home_text: String = active.iter().map(|cell| cell.0.as_str()).collect();
        assert!(home_text.contains("═════") || home_text.contains("┴"), "grove missing on Home");
        assert!(home_text.contains("___"), "snowman missing on Home");
        assert!(active.iter().any(|cell| cell.0 == "✦"), "garland/star missing on Home");
        app.on_key(Key::Char('*'));
        assert!(!app.seasonal.active);
        assert!(app.message.contains("off"), "{}", app.message);
    }

    #[test]
    fn home_compact_and_loading_still_fit_seasonal_motifs() {
        let mut compact = home_sample_app();
        compact.seasonal = seasonal::test_state(true, true, 42, 0);
        let text = rendered_text(&mut compact, 60, 18);
        assert!(text.contains("Board"), "{text}");
        assert!(text.contains("HOME"), "{text}");
        assert!(!text.contains("═════"), "grove should not paint over compact modes: {text}");
        assert!(text.contains("✦") || text.contains("*") || text.contains("·"), "{text}");

        let mut loading = self::app(Vec::new());
        loading.view = View::Home;
        loading.seasonal = seasonal::test_state(true, true, 42, 0);
        let text = rendered_text(&mut loading, 120, 34);
        assert!(text.contains("loading board"), "{text}");
        assert!(text.contains("___"), "snowman should still paint below loading text: {text}");
    }

    #[test]
    fn keel_tui_start_config_selects_home_or_board() {
        let home = App::with_start(crate::config::TuiStart::Home);
        assert_eq!(home.view, View::Home);
        let board = App::with_start(crate::config::TuiStart::Board);
        assert_eq!(board.view, View::Board);
    }
}

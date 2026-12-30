//! Starting page: Keel identity, live attention summary, and mode launcher.

use std::collections::BTreeSet;

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

use super::seasonal;
use super::{
    chrome, clip, list_status, list_status_style, mark_style, needs_you, pad_line, visible_rows,
    App, Filter, Kind, ModeChoice, Row, MODE_ENTRIES,
};

const LOGO_WIDE_WIDTH: u16 = 40;
const LOGO_WIDE_TOP: [&str; 5] = [
    r"       /\        █  █  ████  ████  █",
    r"      /  \       █ █   █     █     █",
    r"    _/____\_     ██    ███   ███   █",
    r"   \________/    █ █   █     █     █",
    r"   ~~~╲──╱~~~    █  █  ████  ████  ████",
];
const LOGO_WIDE_PREFIX: &str = r"       ╲╱        ";
const LOGO_COMPACT: [&str; 2] = [
    r"  \____/  █▄▀ █▀▀ █▀▀ █  ",
    r"  ~~╲╱~~  █ █ ██▄ ██▄ █▄▄",
];
const LOGO_COMPACT_WIDTH: u16 = 25;
const LOGO_MICRO: &str = "╲╱ KEEL";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HomeFocus {
    Modes,
    Attention,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SyncStatus {
    Loading,
    Connected,
    Error(String),
}

#[derive(Clone, Debug)]
pub(crate) struct HomeState {
    pub focus: HomeFocus,
    pub mode_cursor: usize,
    pub attention_cursor: usize,
    pub sync: SyncStatus,
    pub ever_loaded: bool,
}

impl HomeState {
    pub(crate) fn new() -> Self {
        Self {
            focus: HomeFocus::Modes,
            mode_cursor: 0,
            attention_cursor: 0,
            sync: SyncStatus::Loading,
            ever_loaded: false,
        }
    }

    pub(crate) fn clamp_attention(&mut self, rows: usize) {
        let max = rows.saturating_sub(1);
        if self.attention_cursor > max {
            self.attention_cursor = max;
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct HomeSummary {
    pub needs_you: usize,
    pub permits: usize,
    pub plan_review: usize,
    pub feedback: usize,
    pub active: usize,
    pub conflicts: usize,
    pub total: usize,
    pub attention_rows: Vec<Row>,
    pub fallback_rows: Vec<Row>,
}

impl HomeSummary {
    pub(crate) fn from_app(app: &App) -> Self {
        let items = &app.cache.items;
        let item_permits: BTreeSet<&str> = app
            .cache
            .permits
            .iter()
            .filter(|permit| permit.kind == keel_wire::TargetKind::Item)
            .map(|permit| permit.id.as_str())
            .collect();
        let needs_you_count = items
            .iter()
            .filter(|item| needs_you(item) || item_permits.contains(item.id.as_str()))
            .count();
        let conflicts = items
            .iter()
            .filter(|item| item.state == "merge_conflict")
            .count();
        let active = items
            .iter()
            .filter(|item| {
                matches!(
                    item.state.as_str(),
                    "planning"
                        | "revising"
                        | "implementing"
                        | "in_review"
                        | "awaiting_implementation"
                        | "awaiting_merge"
                        | "merge_conflict"
                        | "preparing"
                        | "applying"
                )
            })
            .count();
        let attention_rows = visible_rows(&app.cache, Filter::NeedsYou, "");
        let fallback_rows = visible_rows(&app.cache, Filter::All, "")
            .into_iter()
            .filter(|row| {
                row.kind == Kind::Item
                    && !matches!(
                        row.state.as_str(),
                        "merged" | "remote_merged" | "pr_open" | "pr_closed" | "done" | "dropped" | "discarded"
                    )
            })
            .take(3)
            .collect();
        Self {
            needs_you: needs_you_count,
            permits: app.cache.permits.len(),
            plan_review: app.cache.plan_review.len(),
            feedback: app.cache.feedback.len(),
            active,
            conflicts,
            total: items.len(),
            attention_rows,
            fallback_rows,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HomeLayout {
    Wide,
    Medium,
    Compact,
    Micro,
}

pub(crate) fn classify_layout(area: Rect) -> HomeLayout {
    if area.width >= 96 && area.height >= 22 {
        HomeLayout::Wide
    } else if area.width >= 80 && area.height >= 16 {
        HomeLayout::Medium
    } else if area.width >= 42 && area.height >= 16 {
        HomeLayout::Compact
    } else {
        HomeLayout::Micro
    }
}

pub(crate) fn wide_logo(remote: bool) -> Vec<String> {
    let mut lines: Vec<String> = LOGO_WIDE_TOP
        .iter()
        .map(|line| format!("{line:<width$}", width = LOGO_WIDE_WIDTH as usize))
        .collect();
    let tagline = if remote { "remote queue · pipeline" } else { "local queue · pipeline" };
    let last: String = format!("{LOGO_WIDE_PREFIX}{tagline}")
        .chars()
        .take(LOGO_WIDE_WIDTH as usize)
        .collect();
    lines.push(format!("{last:<width$}", width = LOGO_WIDE_WIDTH as usize));
    lines
}

fn logo_char_style(ch: char) -> Style {
    match ch {
        '█' | '▄' | '▀' | '╲' | '╱' | '─' => Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        '~' => Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
        '/' | '\\' | '_' => Style::default().fg(Color::Gray),
        '·' => Style::default().fg(Color::DarkGray),
        c if c.is_alphabetic() => Style::default().fg(Color::DarkGray),
        _ => Style::default(),
    }
}

fn logo_line(text: &str) -> Line<'static> {
    let spans: Vec<Span<'static>> = text
        .chars()
        .map(|ch| Span::styled(ch.to_string(), logo_char_style(ch)))
        .collect();
    Line::from(spans)
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let summary = HomeSummary::from_app(app);
    match classify_layout(area) {
        HomeLayout::Wide => draw_wide(frame, area, app, &summary),
        HomeLayout::Medium => draw_medium(frame, area, app, &summary),
        HomeLayout::Compact => draw_compact(frame, area, app, &summary),
        HomeLayout::Micro => draw_micro(frame, area, app, &summary),
    }
}

fn draw_wide(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let chunks = Layout::vertical([Constraint::Length(8), Constraint::Min(8)])
        .split(area);
    draw_header_wide(frame, chunks[0], app, summary);
    let body = Layout::horizontal([Constraint::Percentage(46), Constraint::Min(36)])
        .split(chunks[1]);
    draw_modes_pane(frame, body[0], app, summary);
    draw_attention_pane(frame, body[1], app, summary);
}

fn draw_medium(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let chunks = Layout::vertical([Constraint::Length(5), Constraint::Min(6)])
        .split(area);
    draw_header_compact(frame, chunks[0], app, summary);
    let body = Layout::horizontal([Constraint::Length(38), Constraint::Min(36)])
        .split(chunks[1]);
    draw_modes_pane(frame, body[0], app, summary);
    draw_attention_pane(frame, body[1], app, summary);
}

fn draw_compact(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let chunks = Layout::vertical([Constraint::Length(5), Constraint::Min(4)])
        .split(area);
    draw_header_compact(frame, chunks[0], app, summary);
    let body_h = chunks[1].height;
    let modes_h = if body_h >= 10 { 8 } else { body_h / 2 };
    let body = Layout::vertical([
        Constraint::Length(modes_h),
        Constraint::Min(body_h.saturating_sub(modes_h)),
    ])
    .split(chunks[1]);
    draw_modes_pane(frame, body[0], app, summary);
    if body[1].height > 0 {
        draw_attention_pane(frame, body[1], app, summary);
    }
}

fn draw_micro(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(3)])
        .split(area);
    draw_micro_header(frame, chunks[0], app, summary);
    let body_h = chunks[1].height;
    if body_h >= 10 {
        let attention_h = body_h.saturating_sub(8).min(8);
        let modes_h = body_h.saturating_sub(attention_h);
        let body = Layout::vertical([
            Constraint::Length(modes_h),
            Constraint::Min(attention_h),
        ])
        .split(chunks[1]);
        draw_modes_pane(frame, body[0], app, summary);
        if body[1].height > 0 {
            draw_attention_pane(frame, body[1], app, summary);
        }
    } else {
        draw_modes_pane(frame, chunks[1], app, summary);
    }
}

fn connection_text(app: &App) -> (String, Style) {
    match &app.home.sync {
        SyncStatus::Loading => ("connecting…".into(), Style::default().fg(Color::Yellow)),
        SyncStatus::Connected => {
            if let Some(host) = app.options.host_label() {
                (format!("connected · remote:{host}"), Style::default().fg(Color::Yellow))
            } else {
                let profile = app
                    .config
                    .as_ref()
                    .map(|config| config.profile.as_str())
                    .unwrap_or("default");
                (
                    format!("connected · local ({profile})"),
                    Style::default().fg(Color::Green),
                )
            }
        }
        SyncStatus::Error(_) if app.home.ever_loaded => {
            ("offline · cached".into(), Style::default().fg(Color::Red))
        }
        SyncStatus::Error(_) => ("offline".into(), Style::default().fg(Color::Red)),
    }
}

fn version_text() -> String {
    format!(
        "v{} · wire v{} · schema v{}",
        env!("CARGO_PKG_VERSION"),
        keel_wire::VERSION,
        crate::db::USER_VERSION
    )
}

fn counts_lines(summary: &HomeSummary) -> (String, String) {
    let first = format!(
        "needs you: {}   permits: {}   plan: {}   feedback: {}",
        summary.needs_you, summary.permits, summary.plan_review, summary.feedback
    );
    let mut second = format!("active: {}", summary.active);
    if summary.conflicts > 0 {
        second.push_str(&format!("   conflicts: {}", summary.conflicts));
    }
    second.push_str(&format!("   total: {}", summary.total));
    (first, second)
}

fn counts_style(summary: &HomeSummary) -> Style {
    if summary.needs_you > 0 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Green)
    }
}

fn context_text(app: &App) -> String {
    let mut parts = Vec::new();
    if let Some(scope) = app.scope.as_deref() {
        parts.push(format!("scope: #{scope}"));
    } else if let Some(project) = app.config.as_ref().and_then(|config| config.project.as_deref()) {
        parts.push(format!("project: #{project}"));
    }
    if let Some(config) = app.config.as_ref() {
        parts.push(format!("chat: {}", config.chat_adapter));
    }
    if app.options.remote() {
        parts.push("local-only: chat".into());
    }
    parts.join("   ")
}

fn draw_header_wide(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let block = Block::default()
        .title(Span::styled(
            " keel ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if seasonal::screen_density(frame.area()) > 0 {
        seasonal::paint_border_garland(frame.buffer_mut(), area, &app.seasonal);
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let logo = wide_logo(app.options.remote());
    let logo_w = LOGO_WIDE_WIDTH.min(inner.width);
    let logo_rect = Rect { x: inner.x, y: inner.y, width: logo_w, height: inner.height.min(6) };
    let logo_lines: Vec<Line<'static>> = logo
        .iter()
        .take(logo_rect.height as usize)
        .map(|line| logo_line(clip(line, logo_rect.width as usize).as_str()))
        .collect();
    frame.render_widget(Paragraph::new(logo_lines), logo_rect);
    let info_x = inner.x.saturating_add(logo_w).saturating_add(2);
    let info_w = inner.right().saturating_sub(info_x);
    if info_w < 30 {
        return;
    }
    let info_rect = Rect { x: info_x, y: inner.y, width: info_w, height: inner.height };
    let (conn, conn_style) = connection_text(app);
    let version = version_text();
    let version_used = version.chars().count();
    let conn_clipped = clip(&conn, info_w as usize);
    let mut first = vec![Span::styled(conn_clipped, conn_style)];
    let used = first.iter().map(|s| s.content.chars().count()).sum::<usize>();
    if used + version_used + 2 <= info_w as usize {
        first.push(Span::raw(" ".repeat(info_w as usize - used - version_used)));
        first.push(Span::styled(version, Style::default().fg(Color::DarkGray)));
    }
    let (first_counts, second_counts) = counts_lines(summary);
    let counts_style = counts_style(summary);
    let context = clip(&context_text(app), info_w as usize);
    let lines = vec![
        Line::from(first),
        Line::from(""),
        Line::from(Span::styled(clip(&first_counts, info_w as usize), counts_style)),
        Line::from(Span::styled(clip(&second_counts, info_w as usize), counts_style)),
        Line::from(Span::styled(context, Style::default().fg(Color::DarkGray))),
        Line::from(""),
    ];
    frame.render_widget(Paragraph::new(lines), info_rect);
}

fn draw_header_compact(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    summary: &HomeSummary,
) {
    let block = Block::default()
        .title(Span::styled(
            " keel ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if seasonal::screen_density(frame.area()) > 0 {
        seasonal::paint_border_garland(frame.buffer_mut(), area, &app.seasonal);
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let logo_w = LOGO_COMPACT_WIDTH.min(inner.width);
    let logo_rect = Rect { x: inner.x, y: inner.y, width: logo_w, height: inner.height.min(2) };
    let logo_lines: Vec<Line<'static>> = LOGO_COMPACT
        .iter()
        .take(logo_rect.height as usize)
        .map(|line| logo_line(clip(line, logo_rect.width as usize).as_str()))
        .collect();
    frame.render_widget(Paragraph::new(logo_lines), logo_rect);
    let info_x = inner.x.saturating_add(logo_w).saturating_add(2);
    let info_w = inner.right().saturating_sub(info_x);
    if info_w < 12 {
        return;
    }
    let (conn, conn_style) = connection_text(app);
    let mut info = vec![Line::from(Span::styled(
        clip(&conn, info_w as usize),
        conn_style,
    ))];
    let (first_counts, second_counts) = counts_lines(summary);
    let counts_style = counts_style(summary);
    let narrow_counts = info_w < 48;
    let first_show = if narrow_counts {
        format!(
            "needs: {}  permits: {}  plan: {}",
            summary.needs_you, summary.permits, summary.plan_review
        )
    } else {
        first_counts
    };
    info.push(Line::from(Span::styled(
        clip(&first_show, info_w as usize),
        counts_style,
    )));
    if inner.height >= 3 {
        info.push(Line::from(Span::styled(
            clip(&second_counts, info_w as usize),
            counts_style,
        )));
    }
    let info_rect = Rect { x: info_x, y: inner.y, width: info_w, height: inner.height.min(info.len() as u16) };
    frame.render_widget(Paragraph::new(info), info_rect);
}

fn draw_micro_header(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let (conn, conn_style) = connection_text(app);
    let counts = if summary.needs_you > 0 {
        format!(" · {} needs you", summary.needs_you)
    } else {
        String::new()
    };
    let line = Line::from(vec![
        Span::styled(LOGO_MICRO, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(
            clip(&format!("  {conn}{counts}"), area.width.saturating_sub(LOGO_MICRO.len() as u16) as usize),
            conn_style,
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_modes_pane(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let focused = app.home.focus == HomeFocus::Modes;
    let block = chrome(
        Line::from(Span::styled(
            " modes ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let entries = MODE_ENTRIES.len().min(6);
    let selected = app.home.mode_cursor.min(entries.saturating_sub(1));
    let footer = if inner.height >= 9 { 3 } else { 0 };
    let max_rows = (inner.height as usize).saturating_sub(footer).max(1);
    let show = entries.min(max_rows);
    let start = if selected >= show { selected + 1 - show } else { 0 };
    let mut lines = Vec::new();
    for (index, (choice, label, _desc)) in MODE_ENTRIES.iter().take(entries).enumerate().skip(start) {
        let desc = match choice {
            ModeChoice::Board => "tasks and card view",
            ModeChoice::Projects => "pick a project view",
            ModeChoice::Calendar => "month and agenda",
            ModeChoice::Chat => "orchestrator chat",
            ModeChoice::Flash => "firmware flashing",
            ModeChoice::Serial => "UART monitor",
            ModeChoice::Home => "start page",
        };
        let active = focused && index == selected;
        let marker = if active { "▌" } else { " " };
        let mut suffix = String::new();
        if *choice == ModeChoice::Chat && app.options.remote() {
            suffix.push_str("  local only");
        } else if *choice == ModeChoice::Board && summary.total > 0 {
            suffix.push_str(&format!("  {}", summary.total));
        }
        let number = format!("{marker} {}. ", index + 1);
        let text = if inner.width >= 46 {
            let prefix = format!("{number}{label:<18} ");
            let used = prefix.chars().count() + suffix.chars().count();
            let avail = (inner.width as usize).saturating_sub(used);
            if avail > 0 {
                format!("{prefix}{:<avail$}{suffix}", clip(desc, avail))
            } else {
                clip(&format!("{prefix}{suffix}"), inner.width as usize)
            }
        } else {
            clip(&format!("{number}{label}{suffix}"), inner.width as usize)
        };
        let style = if active {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
    if footer > 0 {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            clip("  ?  Keys & help       q  Quit", inner.width as usize),
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            clip("  i  File a card       r  Refresh", inner.width as usize),
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    let density = seasonal::screen_density(frame.area());
    if density > 0 {
        if let Some(trailing) = seasonal::trailing_blank_rect(frame.buffer_mut(), inner) {
            let avoid = seasonal::paint_grove(frame.buffer_mut(), trailing, &app.seasonal);
            seasonal::paint_snow(frame.buffer_mut(), trailing, &app.seasonal, avoid, density);
        }
    }
}

fn draw_attention_pane(frame: &mut Frame, area: Rect, app: &App, summary: &HomeSummary) {
    let focused = app.home.focus == HomeFocus::Attention;
    let total = summary.attention_rows.len();
    let title = if total > 0 {
        format!(" needs you ({total}) ")
    } else {
        " needs you ".to_string()
    };
    let block = chrome(
        Line::from(Span::styled(
            title,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let error = matches!(app.home.sync, SyncStatus::Error(_));
    let loading_initial = matches!(app.home.sync, SyncStatus::Loading) && !app.home.ever_loaded;
    if error {
        let message = match &app.home.sync {
            SyncStatus::Error(message) => message.clone(),
            _ => String::new(),
        };
        let text = clip(&format!("✗ {message}"), width);
        lines.push(Line::from(Span::styled(text, Style::default().fg(Color::Red))));
        if app.home.ever_loaded && !summary.attention_rows.is_empty() {
            lines.push(Line::from(Span::styled(
                clip("! disconnected — r reconnect", width),
                Style::default().fg(Color::Red),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                clip("press r to reconnect", width),
                Style::default().fg(Color::DarkGray),
            )));
        }
    } else if loading_initial {
        lines.push(Line::from(Span::styled(
            clip("· loading board from daemon…", width),
            Style::default().fg(Color::DarkGray),
        )));
    }
    let show_empty = !loading_initial && !error && summary.attention_rows.is_empty();
    if show_empty {
        if summary.total == 0 {
            lines.push(Line::from(Span::styled(
                clip("· no cards yet — press i to file one", width),
                Style::default().fg(Color::DarkGray),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                clip("✓ all clear — no cards need you", width),
                Style::default().fg(Color::Green),
            )));
            for row in summary.fallback_rows.iter() {
                if lines.len() >= inner.height as usize {
                    break;
                }
                let text = clip(&format!("  · {}", row.title), width);
                lines.push(Line::from(Span::styled(
                    text,
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }
    let show_rows = !loading_initial
        && !summary.attention_rows.is_empty()
        && (!error || app.home.ever_loaded);
    if show_rows && lines.len() < inner.height as usize {
        let available = (inner.height as usize).saturating_sub(lines.len());
        let selected = app.home.attention_cursor.min(summary.attention_rows.len() - 1);
        let show = summary.attention_rows.len().min(available);
        let start = if selected >= show { selected + 1 - show } else { 0 };
        for (index, row) in summary.attention_rows.iter().enumerate().skip(start).take(show) {
            let active = focused && index == selected;
            lines.push(attention_row_line(row, width, active));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
    let density = seasonal::screen_density(frame.area());
    if density > 0 {
        if let Some(trailing) = seasonal::trailing_blank_rect(frame.buffer_mut(), inner) {
            let avoid = seasonal::paint_snowman_corner(frame.buffer_mut(), trailing, &app.seasonal);
            seasonal::paint_snow(frame.buffer_mut(), trailing, &app.seasonal, avoid, density);
        }
    }
}
fn attention_row_line(row: &Row, width: usize, active: bool) -> Line<'static> {
    let glyph = if row.mark == ' ' { '·' } else { row.mark };
    let marker = if active { "▌" } else { " " };
    let status = list_status(row);
    let title_width = width.saturating_sub(4 + status.chars().count()).max(1);
    let title = clip(&row.title, title_width);
    let gap = title_width.saturating_sub(title.chars().count());
    let mark_style = mark_style(glyph);
    let status_style = list_status_style(row);
    let row_style = Style::default();
    let mut spans = vec![
        Span::styled(
            format!("{marker}{glyph} "),
            if active {
                mark_style.add_modifier(Modifier::REVERSED)
            } else {
                mark_style
            },
        ),
        Span::styled(title, if active { row_style.add_modifier(Modifier::REVERSED) } else { row_style }),
        Span::raw(" ".repeat(gap)),
        Span::styled(
            format!(" {status}"),
            if active {
                status_style.add_modifier(Modifier::REVERSED)
            } else {
                status_style
            },
        ),
    ];
    if active {
        // pad_line uses plain spaces; ensure the reversed row spans the pane.
        pad_line(&mut spans, width, Style::default().add_modifier(Modifier::REVERSED));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_variants_are_uniform_and_single_width_ascii_or_unicode() {
        let wide = wide_logo(false);
        assert_eq!(wide.len(), 6);
        for line in &wide {
            assert_eq!(line.chars().count(), LOGO_WIDE_WIDTH as usize, "{line:?}");
            assert!(line.chars().all(|ch| !ch.is_control() && ch != '\n'));
        }
        let remote = wide_logo(true);
        assert!(remote[5].contains("remote queue"));
        assert_eq!(remote[5].chars().count(), LOGO_WIDE_WIDTH as usize);
        for line in LOGO_COMPACT {
            assert_eq!(line.chars().count(), LOGO_COMPACT_WIDTH as usize, "{line:?}");
            assert!(line.chars().all(|ch| !ch.is_control()));
        }
        assert_eq!(LOGO_MICRO.chars().count(), 7);
    }

    #[test]
    fn layout_classification_covers_wide_medium_compact_micro() {
        assert_eq!(classify_layout(Rect::new(0, 0, 120, 34)), HomeLayout::Wide);
        assert_eq!(classify_layout(Rect::new(0, 0, 80, 24)), HomeLayout::Medium);
        assert_eq!(classify_layout(Rect::new(0, 0, 60, 18)), HomeLayout::Compact);
        assert_eq!(classify_layout(Rect::new(0, 0, 40, 10)), HomeLayout::Micro);
    }
}

use keel_wire::{BoardRow, CalendarEntry};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use crate::calendar::{self, Date, KINDS, MONTHS, WEEKDAYS};

use super::seasonal::{self, SeasonalState};
use super::{Effect, Key};

const FORM_FIELDS: usize = 6;
const FORM_LABELS: [&str; FORM_FIELDS] = ["title", "kind", "date", "time", "end", "notes"];
const MONTH_WIDTH_WIDE: u16 = 37;
const MONTH_WIDTH_COMPACT: u16 = 31;
const CALENDAR_MIN_SPLIT: u16 = 80;
const CELL_WIDE: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Grid,
    Agenda,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Normal,
    Help,
    Form,
    Link,
    Confirm { prompt: String, effect: Effect },
}

#[derive(Clone, Debug)]
struct Form {
    editing: Option<String>,
    title: String,
    kind: usize,
    date: String,
    time: String,
    end: String,
    notes: String,
    field: usize,
    done: bool,
    meta: String,
}

#[derive(Clone, Debug)]
enum AgendaItem {
    Entry { id: String },
    Link { entry_id: String, item_id: String },
}

pub(crate) struct CalendarState {
    month: Date,
    selected: Date,
    entries: Vec<CalendarEntry>,
    mode: Mode,
    focus: Focus,
    agenda_cursor: usize,
    agenda_scroll: u16,
    help_scroll: u16,
    form: Option<Form>,
    link_query: String,
    link_cursor: usize,
    link_scroll: u16,
    link_cards: Vec<(String, String, String)>,
    message: String,
}

impl CalendarState {
    pub(crate) fn new() -> Self {
        let today = calendar::today();
        Self {
            month: Date::first_of_month(today.year, today.month),
            selected: today,
            entries: Vec::new(),
            mode: Mode::Normal,
            focus: Focus::Grid,
            agenda_cursor: 0,
            agenda_scroll: 0,
            help_scroll: 0,
            form: None,
            link_query: String::new(),
            link_cursor: 0,
            link_scroll: 0,
            link_cards: Vec::new(),
            message: String::new(),
        }
    }

    pub(crate) fn open_effect(&self) -> Vec<Effect> {
        let (from, to) = self.range();
        vec![Effect::LoadCalendar { from, to }]
    }

    pub(crate) fn reload_effect(&self) -> Vec<Effect> {
        self.open_effect()
    }

    pub(crate) fn set_entries(&mut self, entries: Vec<CalendarEntry>) {
        self.entries = entries;
        let count = self.agenda_items().len();
        if count == 0 {
            self.agenda_cursor = 0;
        } else {
            self.agenda_cursor = self.agenda_cursor.min(count - 1);
        }
    }

    pub(crate) fn accepts_view_switch(&self) -> bool {
        matches!(self.mode, Mode::Normal | Mode::Help)
    }

    pub(crate) fn can_open_modes(&self) -> bool {
        matches!(self.mode, Mode::Normal)
    }

    pub(crate) fn set_message(&mut self, message: impl Into<String>) {
        self.message = message.into();
    }

    fn range(&self) -> (String, String) {
        let last = calendar::days_in_month(self.month.year, self.month.month);
        (
            self.month.to_string(),
            format!("{:04}-{:02}-{:02}", self.month.year, self.month.month, last),
        )
    }

    fn entries_on(&self, date: Date) -> Vec<&CalendarEntry> {
        let key = date.to_string();
        self.entries
            .iter()
            .filter(|entry| entry.date == key)
            .collect()
    }

    fn agenda_items(&self) -> Vec<AgendaItem> {
        let entries = self.entries_on(self.selected);
        let mut items = Vec::new();
        for entry in entries.iter().filter(|entry| entry.kind != "release") {
            items.push(AgendaItem::Entry {
                id: entry.id.clone(),
            });
        }
        for entry in entries.iter().filter(|entry| entry.kind == "release") {
            items.push(AgendaItem::Entry {
                id: entry.id.clone(),
            });
        }
        for entry in &entries {
            for link in &entry.links {
                items.push(AgendaItem::Link {
                    entry_id: entry.id.clone(),
                    item_id: link.item_id.clone(),
                });
            }
        }
        items
    }

    fn target_entry(&self) -> Option<String> {
        match self.agenda_items().get(self.agenda_cursor) {
            Some(AgendaItem::Entry { id }) => Some(id.clone()),
            Some(AgendaItem::Link { entry_id, .. }) => Some(entry_id.clone()),
            None => self
                .entries_on(self.selected)
                .first()
                .map(|entry| entry.id.clone()),
        }
    }

    fn selected_entry(&self) -> Option<String> {
        match self.agenda_items().get(self.agenda_cursor) {
            Some(AgendaItem::Entry { id }) => Some(id.clone()),
            _ => None,
        }
    }

    fn selected_link(&self) -> Option<(String, String)> {
        match self.agenda_items().get(self.agenda_cursor) {
            Some(AgendaItem::Link { entry_id, item_id }) => {
                Some((entry_id.clone(), item_id.clone()))
            }
            _ => None,
        }
    }

    fn entry(&self, id: &str) -> Option<&CalendarEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    fn open_form(&mut self, entry: Option<CalendarEntry>) {
        let form = match entry {
            Some(entry) => Form {
                editing: Some(entry.id.clone()),
                title: entry.title.clone(),
                kind: KINDS
                    .iter()
                    .position(|kind| *kind == entry.kind)
                    .unwrap_or(0),
                date: entry.date.clone(),
                time: entry
                    .start_min
                    .map(|minutes| format!("{:02}:{:02}", minutes / 60, minutes % 60))
                    .unwrap_or_default(),
                end: entry
                    .end_min
                    .map(|minutes| format!("{:02}:{:02}", minutes / 60, minutes % 60))
                    .unwrap_or_default(),
                notes: entry.body.clone(),
                field: 0,
                done: entry.done,
                meta: entry.meta.clone(),
            },
            None => Form {
                editing: None,
                title: String::new(),
                kind: 0,
                date: self.selected.to_string(),
                time: String::new(),
                end: String::new(),
                notes: String::new(),
                field: 0,
                done: false,
                meta: "{}".into(),
            },
        };
        self.form = Some(form);
        self.mode = Mode::Form;
        self.message.clear();
    }

    fn open_link_picker(&mut self, cards: &[BoardRow]) -> Vec<Effect> {
        let Some(_entry) = self.target_entry() else {
            self.message = "add an entry first".into();
            return vec![];
        };
        self.link_cards = cards
            .iter()
            .map(|card| (card.id.clone(), card.title.clone(), card.state.clone()))
            .collect();
        self.link_query.clear();
        self.link_cursor = 0;
        self.link_scroll = 0;
        self.mode = Mode::Link;
        self.message.clear();
        vec![]
    }

    fn filtered_cards(&self) -> Vec<&(String, String, String)> {
        let query = self.link_query.to_lowercase();
        self.link_cards
            .iter()
            .filter(|(id, title, _)| {
                query.is_empty()
                    || title.to_lowercase().contains(&query)
                    || id.to_lowercase().contains(&query)
            })
            .collect()
    }

    fn linked_to(&self, item_id: &str) -> bool {
        let Some(entry_id) = self.target_entry() else {
            return false;
        };
        self.entry(&entry_id)
            .is_some_and(|entry| entry.links.iter().any(|link| link.item_id == item_id))
    }

    fn save_form(&mut self, form: Form) -> Vec<Effect> {
        let start_min = match time_value(&form.time) {
            Ok(value) => value,
            Err(err) => {
                self.message = err;
                self.form = Some(form);
                self.mode = Mode::Form;
                return vec![];
            }
        };
        let end_min = match time_value(&form.end) {
            Ok(value) => value,
            Err(err) => {
                self.message = err;
                self.form = Some(form);
                self.mode = Mode::Form;
                return vec![];
            }
        };
        let kind = KINDS.get(form.kind).copied().unwrap_or("task");
        let draft = calendar::CalendarDraft {
            id: form.editing.clone(),
            kind: kind.to_string(),
            title: form.title.clone(),
            body: form.notes.clone(),
            date: form.date.clone(),
            start_min,
            end_min,
            done: form.done,
            meta: form.meta.clone(),
        };
        if let Err(err) = calendar::validate(&draft) {
            self.message = err.to_string();
            self.form = Some(form);
            self.mode = Mode::Form;
            return vec![];
        }
        let wire = keel_wire::CalendarDraft {
            id: form.editing.clone(),
            kind: draft.kind,
            title: draft.title,
            body: draft.body,
            date: draft.date,
            start_min: draft.start_min,
            end_min: draft.end_min,
            done: draft.done,
            meta: draft.meta,
        };
        self.form = None;
        self.mode = Mode::Normal;
        self.message = "saved".into();
        match form.editing {
            Some(id) => vec![Effect::CalendarUpdate { id, draft: wire }],
            None => vec![Effect::CalendarAdd { draft: wire }],
        }
    }

    fn move_day(&mut self, delta: i32) -> Vec<Effect> {
        let previous = self.month;
        self.selected = self.selected.add_days(delta);
        self.month = Date::first_of_month(self.selected.year, self.selected.month);
        self.agenda_cursor = 0;
        self.agenda_scroll = 0;
        if self.month != previous {
            self.reload_effect()
        } else {
            vec![]
        }
    }

    fn change_month(&mut self, delta: i32) -> Vec<Effect> {
        let mut year = self.month.year;
        let mut month = self.month.month as i32 + delta;
        while month < 1 {
            month += 12;
            year -= 1;
        }
        while month > 12 {
            month -= 12;
            year += 1;
        }
        let month = month as u32;
        let day = self.selected.day.min(calendar::days_in_month(year, month));
        self.month = Date::first_of_month(year, month);
        self.selected = Date { year, month, day };
        self.agenda_cursor = 0;
        self.agenda_scroll = 0;
        self.reload_effect()
    }

    fn go_today(&mut self) -> Vec<Effect> {
        let today = calendar::today();
        self.selected = today;
        self.month = Date::first_of_month(today.year, today.month);
        self.agenda_cursor = 0;
        self.agenda_scroll = 0;
        self.reload_effect()
    }

    pub(crate) fn on_key(&mut self, key: Key, cards: &[BoardRow]) -> Vec<Effect> {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Help => {
                match key {
                    Key::Esc | Key::Char('q' | '?') => return vec![],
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
                self.mode = Mode::Help;
                vec![]
            }
            Mode::Confirm { prompt, effect } => {
                if matches!(key, Key::Char('y') | Key::Enter) {
                    vec![effect]
                } else {
                    self.message = "cancelled".into();
                    let _ = prompt;
                    vec![]
                }
            }
            Mode::Form => {
                let Some(mut form) = self.form.take() else {
                    return vec![];
                };
                match key {
                    Key::Esc => {
                        self.message = "cancelled".into();
                        vec![]
                    }
                    Key::Tab => {
                        form.field = (form.field + 1) % FORM_FIELDS;
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                    Key::BackTab => {
                        form.field = (form.field + FORM_FIELDS - 1) % FORM_FIELDS;
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                    Key::Submit => self.save_form(form),
                    Key::Enter if form.field == 1 => {
                        form.kind = (form.kind + 1) % KINDS.len();
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                    Key::Char(' ') if form.field == 1 => {
                        form.kind = (form.kind + 1) % KINDS.len();
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                    Key::Backspace if form.field != 1 => {
                        let field = form.field;
                        let text = form_field_mut(&mut form, field);
                        text.pop();
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                    Key::Char(ch) if form.field != 1 => {
                        let field = form.field;
                        let text = form_field_mut(&mut form, field);
                        text.push(ch);
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                    _ => {
                        self.form = Some(form);
                        self.mode = Mode::Form;
                        vec![]
                    }
                }
            }
            Mode::Link => match key {
                Key::Esc => {
                    self.message = "cancelled".into();
                    vec![]
                }
                Key::Up => {
                    self.link_cursor = self.link_cursor.saturating_sub(1);
                    self.mode = Mode::Link;
                    vec![]
                }
                Key::Down => {
                    let len = self.filtered_cards().len();
                    if len > 0 {
                        self.link_cursor = (self.link_cursor + 1).min(len - 1);
                    }
                    self.mode = Mode::Link;
                    vec![]
                }
                Key::Backspace => {
                    self.link_query.pop();
                    self.link_cursor = 0;
                    self.link_scroll = 0;
                    self.mode = Mode::Link;
                    vec![]
                }
                Key::Enter => {
                    let Some(entry_id) = self.target_entry() else {
                        self.message = "no entry to link".into();
                        return vec![];
                    };
                    let cards = self.filtered_cards();
                    let Some((item_id, _, _)) = cards.get(self.link_cursor).copied() else {
                        self.message = "no card selected".into();
                        self.mode = Mode::Link;
                        return vec![];
                    };
                    let item_id = item_id.clone();
                    self.message = "linked".into();
                    vec![Effect::CalendarLink { entry_id, item_id }]
                }
                Key::Char(ch) => {
                    self.link_query.push(ch);
                    self.link_cursor = 0;
                    self.link_scroll = 0;
                    self.mode = Mode::Link;
                    vec![]
                }
                _ => {
                    self.mode = Mode::Link;
                    vec![]
                }
            },
            Mode::Normal => self.normal_key(key, cards),
        }
    }

    fn normal_key(&mut self, key: Key, cards: &[BoardRow]) -> Vec<Effect> {
        if key == Key::Quit || key == Key::Char('q') {
            return vec![Effect::Quit];
        }
        match key {
            Key::Char('?') => {
                self.help_scroll = 0;
                self.mode = Mode::Help;
                vec![]
            }
            Key::Char('r') => self.reload_effect(),
            Key::Char('t') => self.go_today(),
            Key::Char('[') => self.change_month(-1),
            Key::Char(']') => self.change_month(1),
            Key::Tab => {
                self.focus = if self.focus == Focus::Grid {
                    Focus::Agenda
                } else {
                    Focus::Grid
                };
                vec![]
            }
            Key::Esc => {
                self.focus = Focus::Grid;
                vec![]
            }
            _ if self.focus == Focus::Grid => match key {
                Key::Char('h') | Key::Left => self.move_day(-1),
                Key::Char('l') | Key::Right => self.move_day(1),
                Key::Char('k') | Key::Up => self.move_day(-7),
                Key::Char('j') | Key::Down => self.move_day(7),
                Key::Char('n') => {
                    self.open_form(None);
                    vec![]
                }
                Key::Char('L') => self.open_link_picker(cards),
                _ => vec![],
            },
            _ => match key {
                Key::Char('k') | Key::Up => {
                    self.agenda_cursor = self.agenda_cursor.saturating_sub(1);
                    vec![]
                }
                Key::Char('j') | Key::Down => {
                    let len = self.agenda_items().len();
                    if len > 0 {
                        self.agenda_cursor = (self.agenda_cursor + 1).min(len - 1);
                    }
                    vec![]
                }
                Key::PageDown | Key::HalfDown => {
                    self.agenda_scroll = self.agenda_scroll.saturating_add(5);
                    vec![]
                }
                Key::PageUp | Key::HalfUp => {
                    self.agenda_scroll = self.agenda_scroll.saturating_sub(5);
                    vec![]
                }
                Key::Char('n') => {
                    self.open_form(None);
                    vec![]
                }
                Key::Char('e') => {
                    if let Some(entry) = self
                        .selected_entry()
                        .and_then(|id| self.entry(&id).cloned())
                    {
                        self.open_form(Some(entry));
                    } else {
                        self.message = "select a personal entry".into();
                    }
                    vec![]
                }
                Key::Enter => {
                    if let Some((_, item_id)) = self.selected_link() {
                        vec![Effect::ShowCard { id: item_id }]
                    } else if let Some(entry) = self
                        .selected_entry()
                        .and_then(|id| self.entry(&id).cloned())
                    {
                        self.open_form(Some(entry));
                        vec![]
                    } else {
                        vec![]
                    }
                }
                Key::Char(' ') | Key::Char('x') => {
                    if let Some(entry) = self
                        .selected_entry()
                        .and_then(|id| self.entry(&id).cloned())
                    {
                        let id = entry.id.clone();
                        let done = !entry.done;
                        vec![Effect::CalendarDone { id, done }]
                    } else {
                        vec![]
                    }
                }
                Key::Char('d') => {
                    if let Some(id) = self.selected_entry() {
                        self.begin_confirm(
                            "delete this entry",
                            Effect::CalendarDelete { id },
                        );
                    } else {
                        self.message = "select a personal entry".into();
                    }
                    vec![]
                }
                Key::Char('u') => {
                    if let Some((entry_id, item_id)) = self.selected_link() {
                        vec![Effect::CalendarUnlink { entry_id, item_id }]
                    } else {
                        self.message = "select a linked card".into();
                        vec![]
                    }
                }
                Key::Char('L') => self.open_link_picker(cards),
                _ => vec![],
            },
        }
    }

    fn begin_confirm(&mut self, prompt: &str, effect: Effect) {
        self.mode = Mode::Confirm {
            prompt: prompt.into(),
            effect,
        };
        self.message.clear();
    }

    #[cfg(test)]
    pub(crate) fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let state = SeasonalState::disabled();
        self.draw_with_seasonal(frame, area, &state);
    }

    pub(crate) fn draw_with_seasonal(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        seasonal: &SeasonalState,
    ) {
        let content = area;
        if content.width >= CALENDAR_MIN_SPLIT {
            let month_w = if content.width >= 96 {
                MONTH_WIDTH_WIDE
            } else {
                MONTH_WIDTH_COMPACT
            };
            let split =
                Layout::horizontal([Constraint::Length(month_w), Constraint::Min(30)]).split(content);
            self.draw_month(frame, split[0], seasonal);
            self.draw_agenda(frame, split[1], seasonal);
        } else {
            let weeks = calendar::month_grid(self.month.year, self.month.month).len() as u16;
            let month_h = (weeks + 3)
                .min(content.height.saturating_sub(6))
                .max(3.min(content.height));
            let split = Layout::vertical([Constraint::Length(month_h), Constraint::Min(0)])
                .split(content);
            self.draw_month(frame, split[0], seasonal);
            self.draw_agenda(frame, split[1], seasonal);
        }
        match self.mode {
            Mode::Help => self.draw_help(frame, area),
            Mode::Form => self.draw_form(frame, area),
            Mode::Link => self.draw_link(frame, area),
            Mode::Confirm { .. } | Mode::Normal => {}
        }
    }

    fn draw_month(&self, frame: &mut Frame, area: Rect, seasonal: &SeasonalState) {
        let focused = self.focus == Focus::Grid && matches!(self.mode, Mode::Normal);
        let block = pane_chrome(
            Line::from(Span::styled(
                format!(
                    " calendar · {} {} ",
                    MONTHS[(self.month.month - 1) as usize],
                    self.month.year
                ),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            focused,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let cell_w = (inner.width as usize / 7).clamp(3, CELL_WIDE);
        let grid_w = cell_w * 7;
        let pad_left = (inner.width as usize).saturating_sub(grid_w) / 2;
        let leading = " ".repeat(pad_left);
        let mut lines = Vec::new();
        let mut header = Vec::new();
        if !leading.is_empty() {
            header.push(Span::raw(leading.clone()));
        }
        for day in WEEKDAYS {
            header.push(Span::styled(
                format!("{:^width$}", day, width = cell_w),
                Style::default().fg(Color::DarkGray),
            ));
        }
        lines.push(Line::from(header));
        let today = calendar::today();
        for week in calendar::month_grid(self.month.year, self.month.month) {
            let mut spans = Vec::new();
            if !leading.is_empty() {
                spans.push(Span::raw(leading.clone()));
            }
            for day in week {
                let Some(date) = day else {
                    spans.push(Span::raw(" ".repeat(cell_w)));
                    continue;
                };
                let entries = self.entries_on(date);
                let marker = if entries.iter().any(|entry| entry.kind == "release") {
                    '◆'
                } else if entries.iter().any(|entry| !entry.links.is_empty()) {
                    '▪'
                } else if !entries.is_empty() {
                    '•'
                } else {
                    ' '
                };
                let selected = date == self.selected;
                let mut base = Style::default();
                if date.weekday() >= 5 {
                    base = base.fg(Color::Gray);
                }
                if date == today {
                    base = base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                }
                let day_style = if selected {
                    base.add_modifier(Modifier::REVERSED)
                } else {
                    base
                };
                let marker_style = if selected {
                    base.add_modifier(Modifier::REVERSED)
                } else {
                    match marker {
                        '◆' => base.fg(Color::Yellow),
                        '▪' => base.fg(Color::Cyan),
                        '•' => base.fg(Color::White),
                        _ => base,
                    }
                };
                let left = (cell_w.saturating_sub(3)) / 2;
                let right = cell_w.saturating_sub(left + 3);
                if left > 0 {
                    spans.push(Span::raw(" ".repeat(left)));
                }
                spans.push(Span::styled(
                    format!("{:>2}", date.day),
                    day_style,
                ));
                spans.push(Span::styled(marker.to_string(), marker_style));
                if right > 0 {
                    spans.push(Span::raw(" ".repeat(right)));
                }
            }
            lines.push(Line::from(spans));
        }
        if inner.height > lines.len() as u16 {
            lines.push(Line::from(Span::styled(
                clip("• task  ◆ release  ▪ linked", inner.width as usize),
                Style::default().fg(Color::DarkGray),
            )));
        }
        let used = (lines.len() as u16).min(inner.height);
        frame.render_widget(Paragraph::new(lines), inner);
        let density = seasonal::screen_density(frame.area());
        if density > 0 && used < inner.height {
            let trailing = Rect {
                x: inner.x,
                y: inner.y + used,
                width: inner.width,
                height: inner.height - used,
            };
            seasonal::paint_snow(frame.buffer_mut(), trailing, seasonal, None, density);
        }
    }

    fn draw_agenda(&mut self, frame: &mut Frame, area: Rect, seasonal: &SeasonalState) {
        let focused = self.focus == Focus::Agenda && matches!(self.mode, Mode::Normal);
        let block = pane_chrome(
            Line::from(Span::styled(
                format!(
                    " {} {} {} ",
                    weekday_name(self.selected),
                    MONTHS[(self.selected.month - 1) as usize],
                    self.selected.day
                ),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            focused,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let empty = self.agenda_items().is_empty();
        let (lines, cursor_line) = self.agenda_lines(inner.width as usize);
        let line_count = lines.len();
        let max = line_count.saturating_sub(inner.height as usize) as u16;
        let top = cursor_line
            .map(|line| reveal(self.agenda_scroll, line, inner.height))
            .unwrap_or(self.agenda_scroll)
            .min(max);
        self.agenda_scroll = top;
        frame.render_widget(Paragraph::new(lines).scroll((top, 0)), inner);
        let density = seasonal::screen_density(frame.area());
        if density > 0 {
            if empty {
                let below = Rect {
                    x: inner.x,
                    y: inner.y.saturating_add(1),
                    width: inner.width,
                    height: inner.height.saturating_sub(1),
                };
                if below.height > 0 {
                    let mut avoid = seasonal::paint_snowman(frame.buffer_mut(), below, seasonal);
                    if let Some(tree) = seasonal::paint_tree(frame.buffer_mut(), inner, seasonal) {
                        avoid = Some(match avoid {
                            Some(snowman) => seasonal::union_rect(snowman, tree),
                            None => tree,
                        });
                    }
                    seasonal::paint_snow(frame.buffer_mut(), below, seasonal, avoid, density);
                }
            } else {
                let avoid = seasonal::paint_tree(frame.buffer_mut(), inner, seasonal);
                let used = line_count
                    .saturating_sub(top as usize)
                    .min(inner.height as usize) as u16;
                if used < inner.height {
                    let trailing = Rect {
                        x: inner.x,
                        y: inner.y + used,
                        width: inner.width,
                        height: inner.height - used,
                    };
                    seasonal::paint_snow(frame.buffer_mut(), trailing, seasonal, avoid, density);
                }
            }
        }
    }

    fn agenda_lines(&self, width: usize) -> (Vec<Line<'static>>, Option<u16>) {
        let entries = self.entries_on(self.selected);
        let personal: Vec<&CalendarEntry> = entries
            .iter()
            .copied()
            .filter(|entry| entry.kind != "release")
            .collect();
        let releases: Vec<&CalendarEntry> = entries
            .iter()
            .copied()
            .filter(|entry| entry.kind == "release")
            .collect();
        let links: Vec<(&CalendarEntry, &keel_wire::CalendarLink)> = entries
            .iter()
            .flat_map(|entry| entry.links.iter().map(move |link| (*entry, link)))
            .collect();
        if personal.is_empty() && releases.is_empty() && links.is_empty() {
            return (
                vec![Line::from(Span::styled(
                    "nothing scheduled",
                    Style::default().fg(Color::DarkGray),
                ))],
                None,
            );
        }
        let mut lines = Vec::new();
        let mut item = 0usize;
        let mut cursor_line = None;
        if !personal.is_empty() {
            lines.push(heading("personal"));
            for entry in personal {
                let selected = item == self.agenda_cursor;
                if selected {
                    cursor_line = Some(lines.len() as u16);
                }
                lines.push(entry_line(entry, selected, width));
                if selected {
                    push_notes(&mut lines, entry, width);
                }
                item += 1;
            }
        }
        if !releases.is_empty() {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(heading("releases"));
            for entry in releases {
                let selected = item == self.agenda_cursor;
                if selected {
                    cursor_line = Some(lines.len() as u16);
                }
                lines.push(entry_line(entry, selected, width));
                if selected {
                    push_notes(&mut lines, entry, width);
                }
                item += 1;
            }
        }
        if !links.is_empty() {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(heading("linked keel cards"));
            for (entry, link) in links {
                let selected = item == self.agenda_cursor;
                if selected {
                    cursor_line = Some(lines.len() as u16);
                }
                let state_text = clip(&human_state(&link.state), 12);
                let base_w = 2 + 2 + state_text.chars().count();
                let label = if width >= 44 && width.saturating_sub(base_w) > 16 {
                    format!(" ← {}", clip(&entry.title, 24))
                } else {
                    String::new()
                };
                let title_cap = width
                    .saturating_sub(base_w + label.chars().count())
                    .max(6);
                let mut spans = vec![
                    Span::styled("▪ ", Style::default().fg(Color::Cyan)),
                    Span::styled(clip(&link.title, title_cap), Style::default()),
                    Span::styled(
                        format!("  {state_text}"),
                        state_style(&link.state),
                    ),
                ];
                if !label.is_empty() {
                    spans.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
                }
                let style = if selected {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                };
                let line = if selected {
                    let mut line = Line::from(
                        spans
                            .into_iter()
                            .map(|span| Span::styled(span.content, span.style.patch(style)))
                            .collect::<Vec<_>>(),
                    );
                    let mut padded = line.spans.clone();
                    pad_line(&mut padded, width, style);
                    line = Line::from(padded);
                    line
                } else {
                    Line::from(spans)
                };
                lines.push(line);
                item += 1;
            }
        }
        (lines, cursor_line)
    }

    fn draw_form(&self, frame: &mut Frame, area: Rect) {
        let Some(form) = self.form.as_ref() else {
            return;
        };
        let width = area.width.saturating_sub(4).min(64).max(1);
        let height = 10.min(area.height).max(1);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect {
            x,
            y,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                " calendar entry ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let value_width = inner.width.saturating_sub(7) as usize;
        let mut lines = Vec::new();
        let mut selected_tail = 0usize;
        for (index, label) in FORM_LABELS.iter().enumerate() {
            let selected = index == form.field;
            let style = if selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let value = match index {
                0 => form.title.clone(),
                1 => format!("< {} >", KINDS[form.kind]),
                2 => form.date.clone(),
                3 => {
                    if form.time.is_empty() {
                        "(all day)".into()
                    } else {
                        form.time.clone()
                    }
                }
                4 => form.end.clone(),
                _ => form.notes.clone(),
            };
            let shown = tail_fit(&value, value_width);
            if selected {
                selected_tail = shown.chars().count();
            }
            lines.push(Line::from(vec![
                Span::styled(format!("{:<7}", label), style),
                Span::raw(shown),
            ]));
        }
        frame.render_widget(Paragraph::new(lines), inner);
        if form.field != 1 && (form.field as u16) < inner.height {
            let cx = inner.x.saturating_add(7).saturating_add(selected_tail as u16);
            let max_x = inner.x + inner.width.saturating_sub(1);
            let cy = inner.y + form.field as u16;
            frame.set_cursor_position((cx.min(max_x), cy));
        }
    }

    fn draw_link(&mut self, frame: &mut Frame, area: Rect) {
        let width = area.width.saturating_sub(4).min(72).max(1);
        let height = area.height.saturating_sub(4).min(20).max(1);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect {
            x,
            y,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                " link a keel card ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let chunks = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).split(inner);
        let header = vec![
            Line::from(vec![
                Span::styled("filter  ", Style::default().fg(Color::DarkGray)),
                Span::raw(tail_fit(&self.link_query, inner.width.saturating_sub(8) as usize)),
            ]),
            Line::from(""),
        ];
        frame.render_widget(Paragraph::new(header), chunks[0]);
        let list_h = chunks[1].height as usize;
        let cards: Vec<(String, String, String)> =
            self.filtered_cards().into_iter().cloned().collect();
        let mut lines = Vec::new();
        if cards.is_empty() {
            lines.push(Line::from(Span::styled(
                "no matching cards",
                Style::default().fg(Color::DarkGray),
            )));
        } else {
            if self.link_cursor >= cards.len() {
                self.link_cursor = cards.len() - 1;
            }
            let cursor = self.link_cursor.min(cards.len().saturating_sub(1)) as u16;
            let top = if list_h > 0 {
                reveal(self.link_scroll, cursor, list_h as u16)
            } else {
                0
            };
            self.link_scroll = top;
            let row_width = chunks[1].width as usize;
            for (index, (id, title, state)) in cards.iter().enumerate() {
                let selected = index == self.link_cursor;
                let mark = if self.linked_to(id.as_str()) { "*" } else { " " };
                let state_text = clip(&human_state(state), 12);
                let cap = row_width
                    .saturating_sub(2 + 2 + state_text.chars().count())
                    .max(1);
                let spans = vec![
                    Span::styled(format!("{mark} "), Style::default().fg(Color::Cyan)),
                    Span::styled(clip(title, cap), Style::default()),
                    Span::styled(format!("  {state_text}"), state_style(state)),
                ];
                let mut line = Line::from(spans);
                if selected {
                    let style = Style::default().add_modifier(Modifier::REVERSED);
                    let mut padded: Vec<Span<'static>> = line
                        .spans
                        .iter()
                        .map(|span| Span::styled(span.content.clone().into_owned(), span.style.patch(style)))
                        .collect();
                    pad_line(&mut padded, row_width, style);
                    line = Line::from(padded);
                }
                lines.push(line);
            }
        }
        frame.render_widget(Paragraph::new(lines).scroll((self.link_scroll, 0)), chunks[1]);
    }

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let lines = help_lines();
        let width = area.width.min(68).max(1);
        let max_height = area.height.saturating_sub(4).max(6).min(area.height);
        let height = (lines.len() as u16 + 2).min(max_height).max(1);
        let inner = height.saturating_sub(2) as usize;
        let max_scroll = lines.len().saturating_sub(inner) as u16;
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect {
            x,
            y,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                " calendar keys  j/k scroll ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Cyan));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false })
                .scroll((self.help_scroll.min(max_scroll), 0)),
            popup,
        );
    }

    pub(crate) fn status_line(&self, width: usize) -> Line<'static> {
        let mode = match &self.mode {
            Mode::Normal => "CAL",
            Mode::Help => "HELP",
            Mode::Form => "FORM",
            Mode::Link => "LINK",
            Mode::Confirm { .. } => "CONFIRM",
        };
        let compact = width < 84;
        let hints = match &self.mode {
            Mode::Help => "j/k scroll  esc closes".to_string(),
            Mode::Form => "tab field  space kind  ctrl-s save  esc cancel".to_string(),
            Mode::Link => "type filter  up/down  enter link  esc cancel".to_string(),
            Mode::Confirm { prompt, .. } => {
                format!("{prompt}  y confirms  esc cancels")
            }
            Mode::Normal if self.focus == Focus::Grid => {
                if compact {
                    "h/j/k/l  tab  n  L  v  ?".into()
                } else {
                    "h/j/k/l day  [ ] month  tab agenda  n new  L link  v board  M modes  ? help"
                        .to_string()
                }
            }
            Mode::Normal => {
                if compact {
                    "j/k  enter  e  space  d  u  tab".into()
                } else {
                    "j/k select  enter open  e edit  space done  d delete  u unlink  tab grid  M modes"
                        .to_string()
                }
            }
        };
        let bar = Style::default().bg(Color::DarkGray).fg(Color::White);
        let hint_style = Style::default().bg(Color::DarkGray).fg(Color::Gray);
        let mode_style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::REVERSED);
        let mut spans = vec![Span::styled(format!(" {mode} "), mode_style)];
        let mut remaining = width.saturating_sub(mode.chars().count() + 2);
        if !self.message.is_empty() && remaining > 0 {
            let cap = remaining.saturating_sub(2).min(60).min(remaining);
            let message = clip(&self.message, cap);
            remaining = remaining.saturating_sub(message.chars().count());
            spans.push(Span::styled(format!(" {message}"), bar));
        }
        if remaining > 0 {
            let prefix = if self.message.is_empty() { " " } else { "  " };
            let hints = clip(&hints, remaining.saturating_sub(prefix.chars().count()));
            let mut text = format!("{prefix}{hints}");
            let used: usize = text.chars().count();
            if used < remaining {
                text.push_str(&" ".repeat(remaining - used));
            }
            spans.push(Span::styled(text, hint_style));
        }
        pad_line(&mut spans, width, bar);
        Line::from(spans)
    }

}

fn time_value(text: &str) -> std::result::Result<Option<u16>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let (hour, minute) = text
        .split_once(':')
        .ok_or_else(|| "time must be HH:MM".to_string())?;
    let hour = hour
        .parse::<u16>()
        .map_err(|_| "time must be HH:MM".to_string())?;
    let minute = minute
        .parse::<u16>()
        .map_err(|_| "time must be HH:MM".to_string())?;
    if hour > 23 || minute > 59 {
        return Err("time must be HH:MM".to_string());
    }
    Ok(Some(hour * 60 + minute))
}

fn form_field_mut(form: &mut Form, field: usize) -> &mut String {
    match field {
        0 => &mut form.title,
        2 => &mut form.date,
        3 => &mut form.time,
        4 => &mut form.end,
        _ => &mut form.notes,
    }
}

fn heading(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!("▸ {text}"),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))
}

fn pane_chrome(title: Line<'static>, focused: bool) -> Block<'static> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(if focused {
            BorderType::Thick
        } else {
            BorderType::Rounded
        })
        .border_style(if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        })
}

fn entry_line(entry: &CalendarEntry, selected: bool, width: usize) -> Line<'static> {
    let time = entry
        .start_min
        .map(|minutes| format!("{:02}:{:02} ", minutes / 60, minutes % 60))
        .unwrap_or_else(|| "      ".into());
    let mark = match entry.kind.as_str() {
        "release" => "◆",
        "event" => "○",
        "milestone" => "◇",
        "other" => "·",
        _ => {
            if entry.done {
                "[x]"
            } else {
                "[ ]"
            }
        }
    };
    let mut title = entry.title.clone();
    if entry.kind == "release" {
        let meta = release_meta(entry);
        if !meta.is_empty() {
            title = format!("{title}  {meta}");
        }
    }
    let used = time.chars().count() + mark.chars().count() + 1;
    let title = clip(&title, width.saturating_sub(used).max(1));
    let mut style = if entry.done {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default()
    };
    if selected {
        style = style.add_modifier(Modifier::REVERSED);
    }
    let mut spans = vec![
        Span::styled(time, Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{mark} "), Style::default().fg(Color::Cyan)),
        Span::styled(title, style),
    ];
    if selected {
        pad_line(&mut spans, width, style);
    }
    Line::from(spans)
}

fn push_notes(lines: &mut Vec<Line<'static>>, entry: &CalendarEntry, width: usize) {
    let note = entry
        .body
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if note.is_empty() {
        return;
    }
    lines.push(Line::from(Span::styled(
        format!("  {}", clip(&note, width.saturating_sub(2).max(1))),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::REVERSED),
    )));
}

fn tail_fit(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= width {
        return text.to_string();
    }
    let keep = width.saturating_sub(1);
    let skip = count.saturating_sub(keep);
    let tail: String = text.chars().skip(skip).collect();
    format!("…{tail}")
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

fn release_meta(entry: &CalendarEntry) -> String {
    let value: serde_json::Value =
        serde_json::from_str(&entry.meta).unwrap_or(serde_json::Value::Null);
    let mut parts = Vec::new();
    for key in ["version", "repo", "status"] {
        if let Some(text) = value.get(key).and_then(|value| value.as_str()) {
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    parts.join(" ")
}

fn state_style(state: &str) -> Style {
    match state {
        "merge_conflict" => Style::default().fg(Color::Red),
        "awaiting_plan_review" | "awaiting_approval" | "feedback_pending" => {
            Style::default().fg(Color::Yellow)
        }
        "merged" | "remote_merged" | "done" => Style::default().fg(Color::Green),
        "implementing" | "planning" | "revising" | "preparing" | "applying" => {
            Style::default().fg(Color::Cyan)
        }
        _ => Style::default().fg(Color::DarkGray),
    }
}

fn weekday_name(date: Date) -> &'static str {
    match date.weekday() {
        0 => "Mon",
        1 => "Tue",
        2 => "Wed",
        3 => "Thu",
        4 => "Fri",
        5 => "Sat",
        _ => "Sun",
    }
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

fn clip(text: &str, cap: usize) -> String {
    if cap == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= cap {
        return text.to_string();
    }
    let mut out: String = chars.into_iter().take(cap - 1).collect();
    out.push('…');
    out
}

fn pad_line(spans: &mut Vec<Span<'static>>, width: usize, style: Style) {
    let used: usize = spans.iter().map(|span| span.content.chars().count()).sum();
    if width > used {
        spans.push(Span::styled(" ".repeat(width - used), style));
    }
}

fn help_lines() -> Vec<Line<'static>> {
    let rows = [
        ("h j k l", "move day / week"),
        ("[ ]", "previous / next month"),
        ("t", "today"),
        ("tab", "grid / agenda"),
        ("n", "new entry"),
        ("e", "edit selected entry"),
        ("space", "toggle done"),
        ("d", "delete selected entry"),
        ("L", "link a keel card"),
        ("u", "unlink selected card"),
        ("enter", "open linked card or edit entry"),
        ("r", "refresh"),
        ("v", "back to the board"),
        ("M", "modes menu"),
        ("*", "toggle seasonal visuals"),
        ("?", "this help"),
        ("q", "quit"),
    ];
    let mut lines = vec![Line::from(Span::styled(
        "calendar",
        Style::default().add_modifier(Modifier::BOLD),
    ))];
    for (key, desc) in rows {
        lines.push(Line::from(vec![
            Span::styled(format!("  {:<9}", key), Style::default().fg(Color::Cyan)),
            Span::raw(desc),
        ]));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn calendar_entry(id: &str, kind: &str, date: &str) -> CalendarEntry {
        CalendarEntry {
            id: id.into(),
            kind: kind.into(),
            title: if kind == "release" {
                "0.2.0"
            } else {
                "Dentist"
            }
            .into(),
            body: String::new(),
            date: date.into(),
            start_min: if kind == "release" { Some(1080) } else { None },
            end_min: None,
            done: false,
            meta: if kind == "release" {
                "{\"version\":\"0.2.0\",\"repo\":\"keel\",\"status\":\"planned\"}".into()
            } else {
                "{}".into()
            },
            links: Vec::new(),
        }
    }

    fn card(id: &str, title: &str) -> BoardRow {
        BoardRow {
            id: id.into(),
            title: title.into(),
            state: "inbox".into(),
            updated_at: "t".into(),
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
            drop_word: None,
            integrate_worktree: None,
        }
    }

    #[test]
    fn a_day_move_across_a_month_asks_for_the_new_month() {
        let mut state = CalendarState::new();
        state.month = Date::parse("2026-12-01").unwrap();
        state.selected = Date::parse("2026-12-31").unwrap();
        let effects = state.on_key(Key::Char('l'), &[]);
        assert_eq!(
            effects,
            vec![Effect::LoadCalendar {
                from: "2027-01-01".into(),
                to: "2027-01-31".into(),
            }]
        );
        assert_eq!(state.selected, Date::parse("2027-01-01").unwrap());
    }

    #[test]
    fn a_day_move_within_a_month_keeps_the_cached_month() {
        let mut state = CalendarState::new();
        state.month = Date::parse("2026-12-01").unwrap();
        state.selected = Date::parse("2026-12-18").unwrap();
        assert!(state.on_key(Key::Char('h'), &[]).is_empty());
        assert_eq!(state.selected, Date::parse("2026-12-17").unwrap());
    }

    #[test]
    fn the_form_builds_an_add_effect_from_the_selected_day() {
        let mut state = CalendarState::new();
        state.month = Date::parse("2026-12-01").unwrap();
        state.selected = Date::parse("2026-12-18").unwrap();
        state.on_key(Key::Char('n'), &[]);
        for ch in "Dentist".chars() {
            state.on_key(Key::Char(ch), &[]);
        }
        let effects = state.on_key(Key::Submit, &[]);
        assert_eq!(effects.len(), 1);
        match &effects[0] {
            Effect::CalendarAdd { draft } => {
                assert_eq!(draft.title, "Dentist");
                assert_eq!(draft.date, "2026-12-18");
                assert_eq!(draft.kind, "task");
            }
            other => panic!("expected add, got {other:?}"),
        }
        assert!(matches!(state.mode, Mode::Normal));
    }

    #[test]
    fn agenda_keeps_personal_releases_and_links_separate() {
        let mut state = CalendarState::new();
        let mut release = calendar_entry("c_release", "release", "2026-12-18");
        let mut task = calendar_entry("c_task", "task", "2026-12-18");
        task.links.push(keel_wire::CalendarLink {
            item_id: "k_1".into(),
            title: "Pin the walk".into(),
            state: "merged".into(),
            pr_url: None,
        });
        release.title = "keel 0.2.0".into();
        state.selected = Date::parse("2026-12-18").unwrap();
        state.set_entries(vec![task, release]);
        let items = state.agenda_items();
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], AgendaItem::Entry { id } if id == "c_task"));
        assert!(matches!(&items[1], AgendaItem::Entry { id } if id == "c_release"));
        assert!(matches!(&items[2], AgendaItem::Link { .. }));
    }

    #[test]
    fn the_link_picker_returns_the_selected_card() {
        let mut state = CalendarState::new();
        state.month = Date::parse("2026-12-01").unwrap();
        state.selected = Date::parse("2026-12-18").unwrap();
        state.set_entries(vec![calendar_entry("c_task", "task", "2026-12-18")]);
        let cards = vec![card("k_1", "Pin the walk"), card("k_2", "Other card")];
        state.on_key(Key::Char('L'), &cards);
        assert!(matches!(state.mode, Mode::Link));
        let effects = state.on_key(Key::Enter, &[]);
        assert_eq!(
            effects,
            vec![Effect::CalendarLink {
                entry_id: "c_task".into(),
                item_id: "k_1".into(),
            }]
        );
    }

    #[test]
    fn help_closes_with_esc_or_q() {
        let mut state = CalendarState::new();
        state.on_key(Key::Char('?'), &[]);
        assert!(matches!(state.mode, Mode::Help));
        state.on_key(Key::Esc, &[]);
        assert!(matches!(state.mode, Mode::Normal));
        state.on_key(Key::Char('?'), &[]);
        state.on_key(Key::Char('q'), &[]);
        assert!(matches!(state.mode, Mode::Normal));
    }

    #[test]
    fn link_picker_typing_j_and_k_filters_instead_of_navigating() {
        let mut state = CalendarState::new();
        state.selected = Date::parse("2026-12-18").unwrap();
        state.set_entries(vec![calendar_entry("c_task", "task", "2026-12-18")]);
        let cards = vec![card("k_1", "Pin the walk"), card("k_2", "Other card")];
        state.on_key(Key::Char('L'), &cards);
        state.on_key(Key::Char('j'), &[]);
        assert_eq!(state.link_query, "j");
        assert_eq!(state.link_cursor, 0);
        state.on_key(Key::Char('k'), &[]);
        assert_eq!(state.link_query, "jk");
        assert_eq!(state.filtered_cards().len(), 0);
    }

    #[test]
    fn agenda_shows_selected_notes_and_clips_link_rows() {
        let mut state = CalendarState::new();
        let mut task = calendar_entry("c_task", "task", "2026-12-18");
        task.title = "A very long personal task title that must be clipped safely".into();
        task.body = "bring insurance card".into();
        task.links.push(keel_wire::CalendarLink {
            item_id: "k_1".into(),
            title: "A very long linked Keel card title that must be clipped safely".into(),
            state: "awaiting_plan_review".into(),
            pr_url: None,
        });
        state.selected = Date::parse("2026-12-18").unwrap();
        state.set_entries(vec![task]);
        let (lines, _) = state.agenda_lines(36);
        let text: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        assert!(text.iter().any(|line| line.contains("bring insurance card")), "{text:?}");
        assert!(text.iter().any(|line| line.contains("plan review")), "{text:?}");
        assert!(text.iter().all(|line| line.chars().count() <= 50), "{text:?}");
    }

    #[test]
    fn the_calendar_status_line_fits_narrow_widths() {
        let state = CalendarState::new();
        for width in [20usize, 40, 60, 80, 100] {
            let line = state.status_line(width);
            let used: usize = line.spans.iter().map(|span| span.content.chars().count()).sum();
            assert!(used <= width.max(1), "width {width}: {used}");
        }
    }

    #[test]
    fn wide_calendar_anchors_the_month_left_and_gives_the_rest_to_the_agenda() {
        let mut state = CalendarState::new();
        state.month = Date::parse("2026-12-01").unwrap();
        state.selected = Date::parse("2026-12-18").unwrap();
        let mut terminal = Terminal::new(TestBackend::new(180, 30)).unwrap();
        terminal
            .draw(|frame| state.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut titles = Vec::new();
        for y in 0..buffer.area.height {
            let mut row = String::new();
            for x in 0..buffer.area.width {
                row.push_str(buffer[(x, y)].symbol());
            }
            if row.contains("calendar") || row.contains("Fri December 18") {
                titles.push((y, row));
            }
        }
        assert!(!titles.is_empty(), "calendar titles not rendered");
        let calendar_title = titles
            .iter()
            .find(|(_, row)| row.contains("calendar"))
            .expect("calendar title");
        let month_start = calendar_title
            .1
            .chars()
            .take_while(|ch| *ch == ' ')
            .count();
        assert_eq!(
            month_start, 0, "calendar should be anchored left at 180 cols: {:?}",
            calendar_title.1
        );
        let agenda_start = calendar_title
            .1
            .find("Fri December 18")
            .map(|byte| calendar_title.1[..byte].chars().count().saturating_sub(2))
            .expect("agenda title");
        assert_eq!(
            agenda_start, MONTH_WIDTH_WIDE as usize,
            "agenda should take the rest of the row: {}",
            calendar_title.1
        );
        assert_eq!(
            calendar_title.1.chars().count(),
            180,
            "calendar should span the available width"
        );
        let agenda_title = titles
            .iter()
            .find(|(_, row)| row.contains("Fri December 18"))
            .expect("agenda title");
        let expected = MONTHS[(state.selected.month - 1) as usize];
        assert!(
            agenda_title
                .1
                .contains(&format!("Fri {expected} 18")),
            "agenda title: {}",
            agenda_title.1
        );
    }

    #[test]
    fn the_calendar_handles_many_terminal_sizes() {
        let mut state = CalendarState::new();
        state.selected = Date::parse("2026-12-18").unwrap();
        state.set_entries(vec![
            calendar_entry("c_task", "task", "2026-12-18"),
            calendar_entry("c_release", "release", "2026-12-18"),
        ]);
        for (width, height) in [
            (180, 45),
            (120, 40),
            (96, 30),
            (80, 24),
            (60, 24),
            (40, 12),
            (30, 8),
            (22, 6),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| state.draw(frame, frame.area()))
                .unwrap();
        }
    }

    #[test]
    fn the_calendar_draws_at_wide_and_narrow_sizes() {
        let mut state = CalendarState::new();
        state.month = Date::parse("2026-12-01").unwrap();
        state.selected = Date::parse("2026-12-18").unwrap();
        state.set_entries(vec![
            calendar_entry("c_task", "task", "2026-12-18"),
            calendar_entry("c_release", "release", "2026-12-18"),
        ]);
        for (width, height) in [(120, 40), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| state.draw(frame, frame.area()))
                .unwrap();
        }
        state.on_key(Key::Char('n'), &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| state.draw(frame, frame.area()))
            .unwrap();
    }
}

//! Seasonal holiday visuals: sparse snow in blank space and small empty-pane vignettes.

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::calendar::Date;
use crate::config::{SeasonalMode, TuiConfig};

pub(crate) const SNOW_TICK: Duration = Duration::from_millis(600);

const TREE_ART: [&str; 7] = [
    r"      ✦      ",
    r"     /.\     ",
    r"    /..*\    ",
    r"   /.'..'\   ",
    r"  /.*..'.*\  ",
    r"     |||     ",
    r"    ═════    ",
];

const SNOWMAN_ART: [&str; 6] = [
    r"    ___    ",
    r"  _|___|_  ",
    r"   (· ·)   ",
    r"  /( : )\  ",
    r"  (  :  )  ",
    r" ───────── ",
];

const GROVE_ART: [&str; 7] = [
    "           ✦           ",
    "          /.\\          ",
    "  ✦      /..*\\      ✦  ",
    " /.\\    /.'..'\\    /.\\ ",
    "/.*.\\  /.*..'.*\\  /.*.\\",
    "  |       |||       |  ",
    " ─┴─     ═════     ─┴─ ",
];

const SMALL_TREE_ART: [&str; 5] = [
    "  ✦  ",
    " /.\\ ",
    "/.*.\\",
    "  |  ",
    " ─┴─ ",
];

#[derive(Clone, Debug)]
pub(crate) struct SeasonalState {
    pub active: bool,
    pub motion: bool,
    pub no_color: bool,
    pub tick: u64,
    pub seed: u64,
    dumb_term: bool,
    last_tick: Option<Instant>,
}

impl SeasonalState {
    pub(crate) fn disabled() -> Self {
        Self {
            active: false,
            motion: true,
            no_color: false,
            tick: 0,
            seed: 0,
            dumb_term: false,
            last_tick: None,
        }
    }

    pub(crate) fn from_config(
        config: &TuiConfig,
        today: Date,
        no_color: bool,
        dumb_term: bool,
        seed: u64,
    ) -> Self {
        let active = !dumb_term
            && match config.seasonal {
                SeasonalMode::Auto => is_holiday_date(today),
                SeasonalMode::On => true,
                SeasonalMode::Off => false,
            };
        Self {
            active,
            motion: config.seasonal_motion,
            no_color,
            tick: 0,
            seed,
            dumb_term,
            last_tick: None,
        }
    }

    pub(crate) fn advance(&mut self, now: Instant) -> bool {
        if !self.active || !self.motion {
            self.last_tick = Some(now);
            return false;
        }
        let changed = match self.last_tick {
            None => {
                self.last_tick = Some(now);
                false
            }
            Some(previous) => {
                let elapsed = now.saturating_duration_since(previous);
                if elapsed >= SNOW_TICK {
                    let steps = (elapsed.as_millis() / SNOW_TICK.as_millis()).max(1) as u64;
                    self.tick = self.tick.wrapping_add(steps);
                    self.last_tick = Some(now);
                    true
                } else {
                    false
                }
            }
        };
        changed
    }

    pub(crate) fn toggle(&mut self) -> bool {
        if self.dumb_term {
            self.active = false;
            return false;
        }
        self.active = !self.active;
        self.last_tick = None;
        self.active
    }
}

pub(crate) fn session_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (u64::from(std::process::id()) << 32)
}

#[cfg(test)]
pub(crate) fn test_state(active: bool, no_color: bool, seed: u64, tick: u64) -> SeasonalState {
    SeasonalState {
        active,
        motion: false,
        no_color,
        tick,
        seed,
        dumb_term: false,
        last_tick: None,
    }
}

pub(crate) fn is_holiday_date(date: Date) -> bool {
    date.month == 12 || (date.month == 1 && date.day <= 7)
}

/// 0 disables snow on very small screens, 1 halves density, 2 is normal.
pub(crate) fn screen_density(screen: Rect) -> u8 {
    if screen.width < 60 || screen.height < 16 {
        0
    } else if screen.width < 80 {
        1
    } else {
        2
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn cell_blank(buf: &Buffer, x: u16, y: u16) -> bool {
    let cell = &buf[(x, y)];
    cell.symbol() == " " && cell.bg == Color::Reset && !cell.modifier.contains(Modifier::REVERSED)
}

pub(crate) fn paint_snow(
    buf: &mut Buffer,
    area: Rect,
    state: &SeasonalState,
    avoid: Option<Rect>,
    density: u8,
) {
    if !state.active || density == 0 || area.width == 0 || area.height == 0 {
        return;
    }
    let stride = if density >= 2 { 4 } else { 8 };
    let period = u64::from(area.height) + 6;
    for x in area.left()..area.right() {
        let h = splitmix64(state.seed ^ (u64::from(x)).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        if h % stride != 0 {
            continue;
        }
        let row = ((h >> 16).wrapping_add(state.tick)) % period;
        if row >= u64::from(area.height) {
            continue;
        }
        let sway = match (state.tick / 2 + (h >> 8)) % 3 {
            0 => -1i32,
            1 => 0,
            _ => 1,
        };
        let sx = (i32::from(x) + sway).clamp(i32::from(area.left()), i32::from(area.right()) - 1) as u16;
        let y = area.y + row as u16;
        if let Some(avoid) = avoid {
            if sx >= avoid.left() && sx < avoid.right() && y >= avoid.top() && y < avoid.bottom() {
                continue;
            }
        }
        if !cell_blank(buf, sx, y) {
            continue;
        }
        if sx > area.left() && !cell_blank(buf, sx - 1, y) {
            continue;
        }
        if sx + 1 < area.right() && !cell_blank(buf, sx + 1, y) {
            continue;
        }
        let (glyph, accent) = match (h >> 32) % 100 {
            0..=44 => ("·", false),
            45..=74 => ("˚", false),
            75..=89 => ("✧", true),
            _ => ("✦", true),
        };
        let mut style = Style::default().add_modifier(Modifier::DIM);
        if !state.no_color {
            style = style.fg(if accent { Color::Cyan } else { Color::DarkGray });
        }
        if let Some(cell) = buf.cell_mut((sx, y)) {
            cell.set_symbol(glyph);
            cell.set_style(style);
        }
    }
}

#[derive(Clone, Copy)]
enum ArtPlacement {
    Center,
    BottomRight(u16),
    BottomCenter(u16),
}

pub(crate) fn paint_tree(buf: &mut Buffer, area: Rect, state: &SeasonalState) -> Option<Rect> {
    paint_art(
        buf,
        area,
        &TREE_ART,
        (30, 12),
        state,
        tree_style,
        ArtPlacement::BottomRight(1),
        true,
    )
}

pub(crate) fn paint_snowman(buf: &mut Buffer, area: Rect, state: &SeasonalState) -> Option<Rect> {
    paint_art(
        buf,
        area,
        &SNOWMAN_ART,
        (24, 11),
        state,
        snowman_style,
        ArtPlacement::Center,
        false,
    )
}

pub(crate) fn paint_snowman_corner(
    buf: &mut Buffer,
    area: Rect,
    state: &SeasonalState,
) -> Option<Rect> {
    paint_art(
        buf,
        area,
        &SNOWMAN_ART,
        (18, 6),
        state,
        snowman_style,
        ArtPlacement::BottomRight(1),
        false,
    )
}

pub(crate) fn paint_grove(buf: &mut Buffer, area: Rect, state: &SeasonalState) -> Option<Rect> {
    if area.width >= 28 && area.height >= 7 {
        paint_art(
            buf,
            area,
            &GROVE_ART,
            (28, 7),
            state,
            tree_style,
            ArtPlacement::BottomCenter(0),
            false,
        )
    } else {
        paint_art(
            buf,
            area,
            &SMALL_TREE_ART,
            (12, 5),
            state,
            tree_style,
            ArtPlacement::BottomCenter(0),
            false,
        )
    }
}

fn paint_art(
    buf: &mut Buffer,
    area: Rect,
    art: &[&str],
    min: (u16, u16),
    state: &SeasonalState,
    style_for: fn(char, usize, &SeasonalState) -> Option<Style>,
    placement: ArtPlacement,
    clip_to_blank: bool,
) -> Option<Rect> {
    if !state.active || area.width < min.0 || area.height < min.1 {
        return None;
    }
    let mut min_col = u16::MAX;
    let mut max_col = 0u16;
    let mut min_row = u16::MAX;
    let mut max_row = 0u16;
    for (row, line) in art.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            if ch != ' ' {
                min_col = min_col.min(col as u16);
                max_col = max_col.max(col as u16);
                min_row = min_row.min(row as u16);
                max_row = max_row.max(row as u16);
            }
        }
    }
    if min_col == u16::MAX || min_row == u16::MAX {
        return None;
    }
    let visible_width = max_col - min_col + 1;
    let visible_height = max_row - min_row + 1;
    if visible_width > area.width || visible_height > area.height {
        return None;
    }
    let (x, y) = match placement {
        ArtPlacement::Center => {
            let visible_left = area.x + (area.width - visible_width) / 2;
            let visible_top = area.y + (area.height - visible_height) / 2;
            (
                visible_left.checked_sub(min_col)?,
                visible_top.checked_sub(min_row)?,
            )
        }
        ArtPlacement::BottomRight(margin) => {
            let visible_right = area.right().checked_sub(1 + margin)?;
            let visible_bottom = area.bottom().checked_sub(1 + margin)?;
            let visible_left = visible_right.checked_sub(visible_width - 1)?;
            let visible_top = visible_bottom.checked_sub(visible_height - 1)?;
            (
                visible_left.checked_sub(min_col)?,
                visible_top.checked_sub(min_row)?,
            )
        }
        ArtPlacement::BottomCenter(margin) => {
            let visible_left = area.x + (area.width - visible_width) / 2;
            let visible_bottom = area.bottom().checked_sub(1 + margin)?;
            let visible_top = visible_bottom.checked_sub(visible_height - 1)?;
            (
                visible_left.checked_sub(min_col)?,
                visible_top.checked_sub(min_row)?,
            )
        }
    };
    let visible_left = x.checked_add(min_col)?;
    let visible_top = y.checked_add(min_row)?;
    if visible_left < area.x
        || visible_top < area.y
        || visible_left + visible_width > area.right()
        || visible_top + visible_height > area.bottom()
    {
        return None;
    }
    if !clip_to_blank {
        for (row, line) in art.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                if ch == ' ' {
                    continue;
                }
                let cx = x + col as u16;
                let cy = y + row as u16;
                if !cell_blank(buf, cx, cy) {
                    return None;
                }
            }
        }
    }
    let mut painted = 0usize;
    for (row, line) in art.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            if ch == ' ' {
                continue;
            }
            let cx = x + col as u16;
            let cy = y + row as u16;
            if clip_to_blank && !cell_blank(buf, cx, cy) {
                continue;
            }
            let style = style_for(ch, col, state).unwrap_or_default();
            if let Some(cell) = buf.cell_mut((cx, cy)) {
                let mut encoded = [0u8; 4];
                let symbol = ch.encode_utf8(&mut encoded);
                cell.set_symbol(symbol);
                cell.set_style(style);
                painted += 1;
            }
        }
    }
    if painted == 0 {
        return None;
    }
    Some(Rect {
        x: visible_left,
        y: visible_top,
        width: visible_width,
        height: visible_height,
    })
}

/// Smallest rectangle containing both rectangles (ratatui's Rect union without optional fields).
pub(crate) fn union_rect(a: Rect, b: Rect) -> Rect {
    let left = a.x.min(b.x);
    let top = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    }
}

fn tree_style(ch: char, col: usize, state: &SeasonalState) -> Option<Style> {
    let mut style = Style::default();
    if state.no_color {
        if ch == '✦' {
            style = style.add_modifier(Modifier::BOLD);
        }
        return Some(style);
    }
    match ch {
        '✦' => Some(style.fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        '/' | '\\' | '.' | '\'' => Some(style.fg(Color::Green)),
        '*' => {
            let phase = (state.tick / 3) as usize + col;
            let color = match phase % 3 {
                0 => Color::Red,
                1 => Color::Cyan,
                _ => Color::Yellow,
            };
            Some(style.fg(color))
        }
        '|' | '═' | '┴' | '─' => Some(style.fg(Color::DarkGray)),
        _ => None,
    }
}

fn snowman_style(ch: char, _col: usize, state: &SeasonalState) -> Option<Style> {
    let style = Style::default();
    if state.no_color {
        return Some(style);
    }
    match ch {
        '(' | ')' | '/' | '\\' => Some(style.fg(Color::Gray)),
        '·' | ':' => Some(style.fg(Color::Cyan)),
        '_' | '|' | '─' => Some(style.fg(Color::DarkGray)),
        _ => None,
    }
}

pub(crate) fn paint_border_garland(buf: &mut Buffer, area: Rect, state: &SeasonalState) {
    if !state.active || area.width < 8 || area.height == 0 {
        return;
    }
    let y = area.top();
    let left = area.left();
    let right = area.right();
    let phase = (state.tick / 3) as usize;
    let mut x = left.saturating_add(3);
    let mut index = 0usize;
    while x < right.saturating_sub(1) {
        if buf[(x, y)].symbol() == "─" {
            let (glyph, color, bold) = match (index + phase) % 3 {
                0 => ("✦", Color::Yellow, true),
                1 => ("*", Color::Red, false),
                _ => ("*", Color::Cyan, false),
            };
            let mut style = Style::default();
            if state.no_color {
                style = style.add_modifier(if bold { Modifier::BOLD } else { Modifier::DIM });
            } else {
                style = style.fg(color).add_modifier(if bold { Modifier::BOLD } else { Modifier::DIM });
            }
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(glyph);
                cell.set_style(style);
            }
            for nx in [x.saturating_sub(1), x.saturating_add(1)] {
                if nx <= left || nx >= right {
                    continue;
                }
                if buf[(nx, y)].symbol() == "─" {
                    let mut dot = Style::default().add_modifier(Modifier::DIM);
                    if !state.no_color {
                        dot = dot.fg(Color::Green);
                    }
                    if let Some(cell) = buf.cell_mut((nx, y)) {
                        cell.set_symbol("·");
                        cell.set_style(dot);
                    }
                }
            }
            index += 1;
            x = x.saturating_add(6);
        } else {
            x = x.saturating_add(1);
        }
    }
}

/// Bottom rows of `area` that contain no content after a widget was rendered.
pub(crate) fn trailing_blank_rect(buf: &Buffer, area: Rect) -> Option<Rect> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let mut last_content = None;
    for y in area.top()..area.bottom() {
        let has_content = (area.left()..area.right()).any(|x| {
            let cell = &buf[(x, y)];
            cell.symbol() != " " || cell.bg != Color::Reset
        });
        if has_content {
            last_content = Some(y);
        }
    }
    let start = last_content
        .map(|y| y.saturating_add(1))
        .unwrap_or(area.top())
        .max(area.top());
    if start >= area.bottom() {
        None
    } else {
        Some(Rect {
            x: area.x,
            y: start,
            width: area.width,
            height: area.bottom() - start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiStart;
    use ratatui::style::Modifier;

    fn snapshot(buf: &Buffer) -> Vec<(String, Color, Color, Modifier)> {
        buf.content
            .iter()
            .map(|cell| {
                (
                    cell.symbol().to_string(),
                    cell.fg,
                    cell.bg,
                    cell.modifier,
                )
            })
            .collect()
    }

    #[test]
    fn date_window_and_config_resolution() {
        let cfg_auto = TuiConfig { start: TuiStart::Home, seasonal: SeasonalMode::Auto, seasonal_motion: true };
        let date = |month, day| Date { year: 2026, month, day };
        assert!(!is_holiday_date(date(11, 30)));
        assert!(is_holiday_date(date(12, 1)));
        assert!(is_holiday_date(date(12, 25)));
        assert!(is_holiday_date(date(1, 7)));
        assert!(!is_holiday_date(date(1, 8)));
        assert!(!SeasonalState::from_config(&cfg_auto, date(11, 30), false, false, 1).active);
        assert!(SeasonalState::from_config(&cfg_auto, date(12, 1), false, false, 1).active);
        assert!(!SeasonalState::from_config(&cfg_auto, date(12, 25), false, true, 1).active);

        let cfg_on = TuiConfig { start: TuiStart::Home, seasonal: SeasonalMode::On, seasonal_motion: false };
        let on = SeasonalState::from_config(&cfg_on, date(6, 1), true, false, 9);
        assert!(on.active);
        assert!(!on.motion);
        assert!(on.no_color);
        let cfg_off = TuiConfig { start: TuiStart::Home, seasonal: SeasonalMode::Off, seasonal_motion: true };
        assert!(!SeasonalState::from_config(&cfg_off, date(12, 25), false, false, 9).active);
    }

    #[test]
    fn advance_toggle_and_screen_density() {
        let cfg = TuiConfig { start: TuiStart::Home, seasonal: SeasonalMode::On, seasonal_motion: true };
        let mut state = SeasonalState::from_config(&cfg, Date { year: 2026, month: 12, day: 25 }, false, false, 7);
        let start = Instant::now();
        assert!(!state.advance(start));
        assert!(!state.advance(start + Duration::from_millis(599)));
        assert!(state.advance(start + Duration::from_millis(600)));
        assert_eq!(state.tick, 1);
        assert!(!state.toggle());
        assert!(!state.active);
        assert!(state.toggle());
        assert!(state.active);

        let mut static_state = SeasonalState::from_config(&cfg, Date { year: 2026, month: 12, day: 25 }, false, false, 7);
        static_state.motion = false;
        assert!(!static_state.advance(start + Duration::from_millis(5000)));
        assert_eq!(static_state.tick, 0);

        let mut dumb = SeasonalState::from_config(&cfg, Date { year: 2026, month: 12, day: 25 }, false, true, 7);
        assert!(!dumb.active);
        assert!(!dumb.toggle());

        assert_eq!(screen_density(Rect::new(0, 0, 59, 20)), 0);
        assert_eq!(screen_density(Rect::new(0, 0, 60, 15)), 0);
        assert_eq!(screen_density(Rect::new(0, 0, 60, 16)), 1);
        assert_eq!(screen_density(Rect::new(0, 0, 80, 24)), 2);
    }

    #[test]
    fn snow_never_overwrites_content_styles_or_avoid_rect() {
        let area = Rect::new(0, 0, 80, 24);
        let state = test_state(true, true, 42, 0);

        let mut content = Buffer::empty(area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if (x + y) % 2 == 0 {
                    content.cell_mut((x, y)).unwrap().set_symbol("x");
                }
            }
        }
        let before = snapshot(&content);
        paint_snow(&mut content, area, &state, None, 2);
        assert_eq!(snapshot(&content), before);

        let mut reversed = Buffer::empty(area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                reversed.cell_mut((x, y)).unwrap().modifier = Modifier::REVERSED;
            }
        }
        let before = snapshot(&reversed);
        paint_snow(&mut reversed, area, &state, None, 2);
        assert_eq!(snapshot(&reversed), before);

        let mut colored = Buffer::empty(area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                colored.cell_mut((x, y)).unwrap().bg = Color::DarkGray;
            }
        }
        let before = snapshot(&colored);
        paint_snow(&mut colored, area, &state, None, 2);
        assert_eq!(snapshot(&colored), before);

        let mut avoided = Buffer::empty(area);
        paint_snow(&mut avoided, area, &state, Some(area), 2);
        assert_eq!(snapshot(&avoided), snapshot(&Buffer::empty(area)));
    }

    #[test]
    fn snow_is_deterministic_and_moves_with_tick() {
        let area = Rect::new(0, 0, 80, 24);
        let state0 = test_state(true, false, 42, 0);
        let mut a = Buffer::empty(area);
        let mut b = Buffer::empty(area);
        paint_snow(&mut a, area, &state0, None, 2);
        paint_snow(&mut b, area, &state0, None, 2);
        assert_eq!(snapshot(&a), snapshot(&b));
        let painted = a
            .content
            .iter()
            .filter(|cell| ["·", "˚", "✧", "✦"].contains(&cell.symbol()))
            .count();
        assert!(painted > 0, "expected sparse snow in blank buffer");

        let state1 = test_state(true, false, 42, 1);
        let mut c = Buffer::empty(area);
        paint_snow(&mut c, area, &state1, None, 2);
        assert_ne!(snapshot(&a), snapshot(&c));
    }

    #[test]
    fn vignettes_paint_only_in_clear_large_areas() {
        let area = Rect::new(0, 0, 80, 24);
        let state = test_state(true, false, 7, 0);
        for line in TREE_ART {
            assert_eq!(line.chars().count(), 13, "{line:?}");
        }
        for line in SNOWMAN_ART {
            assert_eq!(line.chars().count(), 11, "{line:?}");
        }
        let mut buf = Buffer::empty(area);
        let tree = paint_tree(&mut buf, area, &state).unwrap();
        assert_eq!((tree.width, tree.height), (9, 7));
        assert_eq!(tree.right(), area.right() - 1);
        assert_eq!(tree.bottom(), area.bottom() - 1);
        assert!(buf.content.iter().any(|cell| cell.symbol() == "✦"));
        let mut buf = Buffer::empty(area);
        let snowman = paint_snowman(&mut buf, area, &state).unwrap();
        assert_eq!((snowman.width, snowman.height), (9, 6));
        assert!(buf.content.iter().any(|cell| cell.symbol() == "─"));

        let small = Rect::new(0, 0, 20, 10);
        let mut buf = Buffer::empty(small);
        assert!(paint_tree(&mut buf, small, &state).is_none());
        assert!(paint_snowman(&mut buf, small, &state).is_none());

        let mut occupied = Buffer::empty(area);
        occupied.cell_mut((74, 19)).unwrap().set_symbol("#");
        // The tree is bottom-right and clips to blank cells instead of aborting.
        let clipped = paint_tree(&mut occupied, area, &state).unwrap();
        assert_eq!((clipped.width, clipped.height), (9, 7));
        assert_eq!(occupied[(74, 19)].symbol(), "#");
        assert!(occupied.content.iter().any(|cell| cell.symbol() == "✦"));
    }

    #[test]
    fn grove_and_small_tree_render_at_expected_scale() {
        let state = test_state(true, false, 7, 0);
        for line in GROVE_ART {
            assert_eq!(line.chars().count(), 23, "{line:?}");
        }
        for line in SMALL_TREE_ART {
            assert_eq!(line.chars().count(), 5, "{line:?}");
        }
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        let grove = paint_grove(&mut buf, area, &state).unwrap();
        assert_eq!((grove.width, grove.height), (23, 7));
        assert!(buf.content.iter().any(|cell| cell.symbol() == "┴"));
        assert!(buf.content.iter().any(|cell| cell.symbol() == "✧") || buf.content.iter().any(|cell| cell.symbol() == "✦"));

        let small_area = Rect::new(0, 0, 13, 6);
        let mut buf = Buffer::empty(small_area);
        let small = paint_grove(&mut buf, small_area, &state).unwrap();
        assert_eq!((small.width, small.height), (5, 5));

        let tiny = Rect::new(0, 0, 8, 4);
        let mut buf = Buffer::empty(tiny);
        assert!(paint_grove(&mut buf, tiny, &state).is_none());

        let mut buf = Buffer::empty(area);
        let snowman = paint_snowman_corner(&mut buf, area, &state).unwrap();
        assert_eq!((snowman.width, snowman.height), (9, 6));
        assert!(buf.content.iter().any(|cell| cell.symbol() == "─"));
    }

    #[test]
    fn border_garland_only_touches_border_cells_and_respects_toggle() {
        let area = Rect::new(0, 0, 40, 3);
        let build = || {
            let mut buf = Buffer::empty(area);
            for x in area.left()..area.right() {
                buf.cell_mut((x, 0)).unwrap().set_symbol("─");
            }
            for (offset, ch) in " keel ".chars().enumerate() {
                buf.cell_mut((1 + offset as u16, 0)).unwrap().set_symbol(&ch.to_string());
            }
            buf.cell_mut((0, 0)).unwrap().set_symbol("╭");
            buf.cell_mut((39, 0)).unwrap().set_symbol("╮");
            buf.cell_mut((5, 1)).unwrap().set_symbol("x");
            buf
        };
        let state = test_state(true, false, 7, 0);
        let mut buf = build();
        let before = snapshot(&buf);
        paint_border_garland(&mut buf, area, &state);
        assert_eq!(buf[(0, 0)].symbol(), "╭");
        assert_eq!(buf[(39, 0)].symbol(), "╮");
        for (offset, ch) in " keel ".chars().enumerate() {
            assert_eq!(buf[(1 + offset as u16, 0)].symbol(), ch.to_string());
        }
        assert_eq!(buf[(5, 1)].symbol(), "x");
        assert!(buf.content.iter().any(|cell| cell.symbol() == "✦" || cell.symbol() == "*"));
        assert!(buf.content.iter().any(|cell| cell.symbol() == "·"));
        // Only top-row border cells may change.
        for (index, (old, new)) in before.iter().zip(snapshot(&buf).iter()).enumerate() {
            if old != new {
                assert!(index < 40, "changed non-border cell {index}");
            }
        }

        let mut inactive = build();
        let before = snapshot(&inactive);
        paint_border_garland(&mut inactive, area, &test_state(false, false, 7, 0));
        assert_eq!(snapshot(&inactive), before);

        let mut twinkled = build();
        paint_border_garland(&mut twinkled, area, &test_state(true, false, 7, 3));
        assert_ne!(snapshot(&buf), snapshot(&twinkled));
    }

    #[test]
    fn trailing_blank_rect_finds_rows_after_content() {
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        assert_eq!(trailing_blank_rect(&buf, area), Some(area));
        buf.cell_mut((2, 3)).unwrap().set_symbol("x");
        assert_eq!(
            trailing_blank_rect(&buf, area),
            Some(Rect::new(0, 4, 40, 6))
        );
        buf.cell_mut((2, 9)).unwrap().set_symbol("x");
        assert_eq!(trailing_blank_rect(&buf, area), None);
    }
}

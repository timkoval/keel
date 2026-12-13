//! Personal calendar entries and their links to Keel items.
//! The daemon owns the tables. Entries never enter the item state machine.

use std::collections::HashMap;
use std::fmt;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::{Error, Result};

pub const KINDS: [&str; 5] = ["task", "release", "event", "milestone", "other"];
const TITLE_MAX: usize = 200;
const BODY_MAX: usize = 16 * 1024;
const META_MAX: usize = 8 * 1024;
const RANGE_MAX_DAYS: i32 = 366;

pub const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
pub const WEEKDAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl Date {
    pub fn new(year: i32, month: u32, day: u32) -> Result<Self> {
        if !(1..=9999).contains(&year) {
            return Err(Error::Invalid("year must be 1..9999".into()));
        }
        if !(1..=12).contains(&month) {
            return Err(Error::Invalid("month must be 1..12".into()));
        }
        let limit = days_in_month(year, month);
        if !(1..=limit).contains(&day) {
            return Err(Error::Invalid(format!(
                "{year:04}-{month:02} has {limit} days"
            )));
        }
        Ok(Self { year, month, day })
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut parts = text.split('-');
        let year = parts
            .next()
            .ok_or_else(|| Error::Invalid("date must be YYYY-MM-DD".into()))?
            .parse::<i32>()
            .map_err(|_| Error::Invalid("date must be YYYY-MM-DD".into()))?;
        let month = parts
            .next()
            .ok_or_else(|| Error::Invalid("date must be YYYY-MM-DD".into()))?
            .parse::<u32>()
            .map_err(|_| Error::Invalid("date must be YYYY-MM-DD".into()))?;
        let day = parts
            .next()
            .ok_or_else(|| Error::Invalid("date must be YYYY-MM-DD".into()))?
            .parse::<u32>()
            .map_err(|_| Error::Invalid("date must be YYYY-MM-DD".into()))?;
        if parts.next().is_some() {
            return Err(Error::Invalid("date must be YYYY-MM-DD".into()));
        }
        Self::new(year, month, day)
    }

    pub fn first_of_month(year: i32, month: u32) -> Self {
        Self {
            year,
            month,
            day: 1,
        }
    }

    /// Monday is 0, Sunday is 6.
    pub fn weekday(self) -> u32 {
        const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
        let mut year = self.year;
        if self.month < 3 {
            year -= 1;
        }
        let sunday = (year + year / 4 - year / 100
            + year / 400
            + T[(self.month - 1) as usize]
            + self.day as i32)
            .rem_euclid(7);
        ((sunday + 6) % 7) as u32
    }

    pub fn add_days(self, delta: i32) -> Self {
        let mut year = self.year;
        let mut month = self.month;
        let mut day = self.day as i32;
        let mut left = delta;
        while left > 0 {
            day += 1;
            if day > days_in_month(year, month) as i32 {
                day = 1;
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
            }
            left -= 1;
        }
        while left < 0 {
            day -= 1;
            if day < 1 {
                month -= 1;
                if month < 1 {
                    month = 12;
                    year -= 1;
                }
                day = days_in_month(year, month) as i32;
            }
            left += 1;
        }
        Self {
            year,
            month,
            day: day as u32,
        }
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

pub fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn month_grid(year: i32, month: u32) -> Vec<Vec<Option<Date>>> {
    let first = Date::first_of_month(year, month);
    let start = first.weekday() as i32;
    let total = days_in_month(year, month) as i32;
    let mut rows = Vec::with_capacity(6);
    for row in 0..6 {
        let mut cells = Vec::with_capacity(7);
        for col in 0..7 {
            let index = row * 7 + col - start;
            if (0..total).contains(&index) {
                cells.push(Some(first.add_days(index)));
            } else {
                cells.push(None);
            }
        }
        rows.push(cells);
    }
    rows
}

#[cfg(unix)]
pub fn today() -> Date {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    Date {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
    }
}

#[cfg(not(unix))]
pub fn today() -> Date {
    Date {
        year: 1970,
        month: 1,
        day: 1,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarLink {
    pub item_id: String,
    pub title: String,
    pub state: String,
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub date: String,
    pub start_min: Option<u16>,
    pub end_min: Option<u16>,
    pub done: bool,
    pub meta: String,
    pub links: Vec<CalendarLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDraft {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub date: String,
    #[serde(default)]
    pub start_min: Option<u16>,
    #[serde(default)]
    pub end_min: Option<u16>,
    #[serde(default)]
    pub done: bool,
    #[serde(default = "empty_meta")]
    pub meta: String,
}

fn empty_meta() -> String {
    "{}".into()
}

pub fn validate(draft: &CalendarDraft) -> Result<()> {
    if !KINDS.contains(&draft.kind.as_str()) {
        return Err(Error::Invalid(format!(
            "unknown calendar kind {}",
            draft.kind
        )));
    }
    let title = draft.title.trim();
    if title.is_empty() {
        return Err(Error::Invalid("title is empty".into()));
    }
    if title.chars().count() > TITLE_MAX {
        return Err(Error::Invalid(format!("title exceeds {TITLE_MAX} chars")));
    }
    if draft.body.len() > BODY_MAX {
        return Err(Error::Invalid(format!("body exceeds {BODY_MAX} bytes")));
    }
    Date::parse(&draft.date)?;
    if let Some(start) = draft.start_min {
        if start > 1439 {
            return Err(Error::Invalid("start_min must be 0..1439".into()));
        }
    }
    if let Some(end) = draft.end_min {
        if end > 1440 {
            return Err(Error::Invalid("end_min must be 0..1440".into()));
        }
        match draft.start_min {
            Some(start) if end > start => {}
            Some(_) => return Err(Error::Invalid("end_min must be after start_min".into())),
            None => return Err(Error::Invalid("end_min needs start_min".into())),
        }
    }
    if draft.meta.len() > META_MAX {
        return Err(Error::Invalid(format!("meta exceeds {META_MAX} bytes")));
    }
    let meta: serde_json::Value = serde_json::from_str(&draft.meta)
        .map_err(|err| Error::Invalid(format!("meta is not JSON: {err}")))?;
    if !meta.is_object() {
        return Err(Error::Invalid("meta must be a JSON object".into()));
    }
    Ok(())
}

pub fn add(conn: &mut Connection, draft: &CalendarDraft) -> Result<String> {
    validate(draft)?;
    let id = crate::state::new_id("c")?;
    conn.execute(
        "INSERT INTO calendar_entries
         (id, kind, title, body, date, start_min, end_min, done, meta, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                 strftime('%Y-%m-%dT%H:%M:%SZ','now'),
                 strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
        params![
            id,
            draft.kind,
            draft.title.trim(),
            draft.body,
            draft.date,
            draft.start_min.map(i64::from),
            draft.end_min.map(i64::from),
            i64::from(draft.done),
            draft.meta,
        ],
    )?;
    Ok(id)
}

pub fn update(conn: &mut Connection, id: &str, draft: &CalendarDraft) -> Result<()> {
    validate(draft)?;
    let changed = conn.execute(
        "UPDATE calendar_entries SET
            kind = ?1, title = ?2, body = ?3, date = ?4,
            start_min = ?5, end_min = ?6, done = ?7, meta = ?8,
            updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id = ?9",
        params![
            draft.kind,
            draft.title.trim(),
            draft.body,
            draft.date,
            draft.start_min.map(i64::from),
            draft.end_min.map(i64::from),
            i64::from(draft.done),
            draft.meta,
            id,
        ],
    )?;
    if changed == 0 {
        return Err(Error::NotFound(id.to_string()));
    }
    Ok(())
}

pub fn delete(conn: &mut Connection, id: &str) -> Result<()> {
    let changed = conn.execute("DELETE FROM calendar_entries WHERE id = ?1", params![id])?;
    if changed == 0 {
        return Err(Error::NotFound(id.to_string()));
    }
    Ok(())
}

pub fn set_done(conn: &mut Connection, id: &str, done: bool) -> Result<()> {
    let changed = conn.execute(
        "UPDATE calendar_entries SET done = ?1,
            updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id = ?2",
        params![i64::from(done), id],
    )?;
    if changed == 0 {
        return Err(Error::NotFound(id.to_string()));
    }
    Ok(())
}

pub fn link(conn: &mut Connection, entry_id: &str, item_id: &str) -> Result<()> {
    let entry: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM calendar_entries WHERE id = ?1)",
        params![entry_id],
        |row| row.get(0),
    )?;
    if !entry {
        return Err(Error::NotFound(entry_id.to_string()));
    }
    let item: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
        params![item_id],
        |row| row.get(0),
    )?;
    if !item {
        return Err(Error::NotFound(item_id.to_string()));
    }
    conn.execute(
        "INSERT OR IGNORE INTO calendar_links (entry_id, item_id, created_at)
         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
        params![entry_id, item_id],
    )?;
    Ok(())
}

pub fn unlink(conn: &mut Connection, entry_id: &str, item_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM calendar_links WHERE entry_id = ?1 AND item_id = ?2",
        params![entry_id, item_id],
    )?;
    Ok(())
}

pub fn month(conn: &Connection, from: &str, to: &str) -> Result<Vec<CalendarEntry>> {
    let from_date = Date::parse(from)?;
    let to_date = Date::parse(to)?;
    if from_date > to_date {
        return Err(Error::Invalid("calendar range is reversed".into()));
    }
    if to_date > from_date.add_days(RANGE_MAX_DAYS) {
        return Err(Error::Invalid(format!(
            "calendar range exceeds {RANGE_MAX_DAYS} days"
        )));
    }
    let mut stmt = conn.prepare(
        "SELECT id, kind, title, body, date, start_min, end_min, done, meta
         FROM calendar_entries
         WHERE date >= ?1 AND date <= ?2
         ORDER BY date, (start_min IS NOT NULL), start_min, title COLLATE NOCASE",
    )?;
    let mut entries = stmt
        .query_map(params![from, to], entry_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut links = links_for_range(conn, from, to)?;
    for entry in &mut entries {
        entry.links = links.remove(&entry.id).unwrap_or_default();
    }
    Ok(entries)
}

pub fn get(conn: &Connection, id: &str) -> Result<CalendarEntry> {
    let mut entry = conn
        .query_row(
            "SELECT id, kind, title, body, date, start_min, end_min, done, meta
             FROM calendar_entries WHERE id = ?1",
            params![id],
            entry_from_row,
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(id.to_string()))?;
    entry.links = links_for_entry(conn, id)?;
    Ok(entry)
}

fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CalendarEntry> {
    Ok(CalendarEntry {
        id: row.get(0)?,
        kind: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
        date: row.get(4)?,
        start_min: row.get::<_, Option<i64>>(5)?.map(|value| value as u16),
        end_min: row.get::<_, Option<i64>>(6)?.map(|value| value as u16),
        done: row.get::<_, i64>(7)? != 0,
        meta: row.get(8)?,
        links: Vec::new(),
    })
}

fn links_for_range(
    conn: &Connection,
    from: &str,
    to: &str,
) -> Result<HashMap<String, Vec<CalendarLink>>> {
    let mut stmt = conn.prepare(
        "SELECT l.entry_id, i.id, i.title, i.state, i.pr_url
         FROM calendar_links l
         JOIN calendar_entries e ON e.id = l.entry_id
         JOIN items i ON i.id = l.item_id
         WHERE e.date >= ?1 AND e.date <= ?2
         ORDER BY i.title COLLATE NOCASE",
    )?;
    let rows = stmt.query_map(params![from, to], |row| {
        Ok((
            row.get::<_, String>(0)?,
            CalendarLink {
                item_id: row.get(1)?,
                title: row.get(2)?,
                state: row.get(3)?,
                pr_url: row.get(4)?,
            },
        ))
    })?;
    let mut out: HashMap<String, Vec<CalendarLink>> = HashMap::new();
    for row in rows {
        let (entry_id, link) = row?;
        out.entry(entry_id).or_default().push(link);
    }
    Ok(out)
}

fn links_for_entry(conn: &Connection, entry_id: &str) -> Result<Vec<CalendarLink>> {
    let mut stmt = conn.prepare(
        "SELECT i.id, i.title, i.state, i.pr_url
         FROM calendar_links l JOIN items i ON i.id = l.item_id
         WHERE l.entry_id = ?1
         ORDER BY i.title COLLATE NOCASE",
    )?;
    let rows = stmt.query_map(params![entry_id], |row| {
        Ok(CalendarLink {
            item_id: row.get(0)?,
            title: row.get(1)?,
            state: row.get(2)?,
            pr_url: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use crate::state::{self, RawIntake};

    fn draft(date: &str) -> CalendarDraft {
        CalendarDraft {
            id: None,
            kind: "task".into(),
            title: "Dentist".into(),
            body: String::new(),
            date: date.into(),
            start_min: None,
            end_min: None,
            done: false,
            meta: "{}".into(),
        }
    }

    fn card(conn: &mut Connection, title: &str) -> String {
        state::create_item(
            conn,
            RawIntake {
                source: "cli".into(),
                external_id: None,
                title: title.into(),
                body: "body".into(),
                repo: None,
                target_branch: None,
                kind: "code".into(),
                drop_reason: None,
                link: None,
                adapter: None,
                reply_target: None,
                project: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn dates_parse_and_walk_month_boundaries() {
        assert_eq!(Date::parse("2026-12-14").unwrap().weekday(), 0);
        assert_eq!(Date::parse("2026-12-01").unwrap().weekday(), 1);
        assert_eq!(Date::parse("2024-02-29").unwrap().day, 29);
        assert!(Date::parse("2026-02-29").is_err());
        assert!(Date::parse("2026-13-01").is_err());
        assert_eq!(
            Date::parse("2026-12-31").unwrap().add_days(1),
            Date::parse("2027-01-01").unwrap()
        );
        assert_eq!(
            Date::parse("2026-01-01").unwrap().add_days(-1),
            Date::parse("2025-12-31").unwrap()
        );
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
    }

    #[test]
    fn month_grid_starts_on_monday_and_holds_every_day() {
        let grid = month_grid(2026, 12);
        assert_eq!(grid.len(), 6);
        assert!(grid[0][0].is_none());
        assert_eq!(grid[0][1], Some(Date::parse("2026-12-01").unwrap()));
        assert_eq!(grid[4][2], Some(Date::parse("2026-12-30").unwrap()));
        let count = grid.iter().flatten().filter(|day| day.is_some()).count();
        assert_eq!(count, 31);
    }

    #[test]
    fn add_list_update_done_and_delete() {
        let mut conn = open_in_memory().unwrap();
        let mut late = draft("2026-12-18");
        late.title = "Late".into();
        late.start_min = Some(18 * 60);
        let late_id = add(&mut conn, &late).unwrap();
        let early = add(&mut conn, &draft("2026-12-18")).unwrap();
        add(&mut conn, &draft("2026-12-19")).unwrap();

        let entries = month(&conn, "2026-12-01", "2026-12-31").unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, early);
        assert_eq!(entries[1].id, late_id);

        let mut edit = draft("2026-12-20");
        edit.title = "Dentist moved".into();
        update(&mut conn, &early, &edit).unwrap();
        set_done(&mut conn, &early, true).unwrap();
        let entry = get(&conn, &early).unwrap();
        assert_eq!(entry.title, "Dentist moved");
        assert!(entry.done);

        delete(&mut conn, &early).unwrap();
        assert!(matches!(get(&conn, &early), Err(Error::NotFound(_))));
    }

    #[test]
    fn links_carry_the_card_and_cascade_with_the_entry() {
        let mut conn = open_in_memory().unwrap();
        let id = add(&mut conn, &draft("2026-12-18")).unwrap();
        let card_id = card(&mut conn, "Pin the walk");
        link(&mut conn, &id, &card_id).unwrap();
        link(&mut conn, &id, &card_id).unwrap();
        let entry = get(&conn, &id).unwrap();
        assert_eq!(entry.links.len(), 1);
        assert_eq!(entry.links[0].item_id, card_id);
        assert_eq!(entry.links[0].title, "Pin the walk");
        assert_eq!(entry.links[0].state, "inbox");

        unlink(&mut conn, &id, &card_id).unwrap();
        assert!(get(&conn, &id).unwrap().links.is_empty());

        link(&mut conn, &id, &card_id).unwrap();
        delete(&mut conn, &id).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM calendar_links", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn validation_rejects_bad_dates_times_titles_and_meta() {
        let mut conn = open_in_memory().unwrap();
        let mut bad = draft("2026-02-30");
        assert!(add(&mut conn, &bad).is_err());
        bad = draft("2026-12-18");
        bad.title = "  ".into();
        assert!(add(&mut conn, &bad).is_err());
        bad = draft("2026-12-18");
        bad.start_min = Some(600);
        bad.end_min = Some(600);
        assert!(add(&mut conn, &bad).is_err());
        bad = draft("2026-12-18");
        bad.end_min = Some(600);
        assert!(add(&mut conn, &bad).is_err());
        bad = draft("2026-12-18");
        bad.meta = "[]".into();
        assert!(add(&mut conn, &bad).is_err());
        bad = draft("2026-12-18");
        bad.kind = "unknown".into();
        assert!(add(&mut conn, &bad).is_err());
    }

    #[test]
    fn month_range_is_bounded() {
        let conn = open_in_memory().unwrap();
        assert!(month(&conn, "2026-12-31", "2026-12-01").is_err());
        assert!(month(&conn, "2026-01-01", "2027-01-03").is_err());
        assert!(month(&conn, "2026-01-01", "2026-12-31").is_ok());
    }

    #[test]
    fn today_is_a_real_date() {
        let today = today();
        assert!(today.year >= 2000);
        assert!(Date::new(today.year, today.month, today.day).is_ok());
    }
}

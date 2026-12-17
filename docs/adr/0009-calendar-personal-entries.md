# ADR 0009: Calendar entries are separate from Keel items

- Status: Accepted
- Date: 2026-12-15
- Scope: personal calendar, release/milestone metadata, card links

## Context

The operator wanted a calendar inside Keel for personal tasks, releases, and
other dates, with the ability to link Keel cards but keep personal work and
Keel work separate. The original spec has no calendar. The design is recorded
in `~/agent-artifacts/shared/plans/keel-calendar.md` and is now implemented as
calendar v1.

## Decision

- Migration 015 adds `calendar_entries` (`c_...` ids) and `calendar_links`.
  Calendar entries never enter the Keel item state machine; Keel cards remain
  `k_...` items. Links are the only bridge.
- Dates are local calendar dates (`YYYY-MM-DD`) plus optional wall-clock
  `start_min`/`end_min`; all-day is the default. `meta` is a JSON object on
  every kind; known keys are rendered by the TUI, unknown keys are preserved.
- Kinds: `task`, `release`, `event`, `milestone`, `other`. A release is a date,
  not a Keel item; link it to the card that ships it.
- Schema `user_version` is 15; wire `VERSION` is 6 (calendar entered at wire 3). Calendar reads and
  mutations use the Unix socket; the HTML board, Teams, and MCP have no
  calendar surface.
- The TUI has a `View::Calendar` (`v` toggle) with a month grid, day agenda
  separated into Personal / Releases / Linked Keel cards, an add/edit form,
  done/delete/confirm, and a card link picker. The CLI is
  `keel cal add/list/show/done/rm/link/unlink`.
- Recurrence is a later stage. Reminders are recorded as a later idea in the
  calendar design doc. Privacy/exposure is an open decision; default posture
  is local TUI/CLI only unless `[orchestrator] calendar_read = true` enables the read-only MCP tools.

## Consequences

- Personal data lives in the same SQLite file as the work queue; backups copy
  it, and the `note`/`message`/`answer`/`submit` socket surface exceptions in
  ADR 0007 should be considered if calendar/MCP exposure is added later.
- Any calendar query is bounded by a 366-day range and month-sized snapshots;
  the TUI does not use the board's one-second poll in calendar view.
- The original spec's schema and API sections do not cover calendar; this ADR
  and the calendar design doc are authoritative.

## References

- Commits: `31e3da7` (PR #49, calendar v1).
- Code: `migrations/015_calendar.sql`, `src/calendar.rs`,
  `src/tui/calendar.rs`, `src/tui.rs`, `src/daemon.rs`, `src/cli.rs`,
  `keel-wire/src/lib.rs` (Calendar requests/responses).
- Design doc: `~/agent-artifacts/shared/plans/keel-calendar.md`.

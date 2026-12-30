# ADR 0008: TUI is the action client, not a read-only list

- Status: Accepted
- Date: 2026-12-15
- Scope: `keel tui`, wire effects, confirmations, views

## Context

The spec's PR 13 described a ratatui list over the socket with basic open,
note, approve, merge confirm, and permit actions. The current TUI is the main
action surface for the operator: it has a board list and card panes, a calendar
view, confirmations for destructive actions, question and permit handling,
search, list-width controls, and session recovery.

## Decision

- The TUI talks to the daemon over one long-lived wire session and never opens
  SQLite. It does not spawn workers itself.
- `View` has `Board`, `Calendar`, `Chat`, `Flash`, and `Serial` (`src/tui.rs`).
  The board is the primary list/card view; the calendar, chat, flasher, and
  serial monitor are separate views (later ADRs 0014, 0019, and 0020). The `M`
  modes menu is the shared switcher. The original ADR covered `Board` and
  `Calendar` when the view set was first introduced.
- Every mutation is an `Effect` mapped to a `keel_wire::Request`. Actions use
  explicit target IDs; card actions use the open card, list actions use the
  selected row.
- Generic `Mode::Confirm` gates merge, resolve-PR, and discard; destructive or
  external actions ask before acting.
- Card questions are rendered in full in Talk (header, body, multi-select,
  options, descriptions, previews) and answered with `Space`/digit/`i`/`Ctrl-S`.
  Grok permits/questions use the permit-row path (`y`/`n`/`A`/digit).
- The TUI refreshes the board on a poll while in the board view, loads reviews
  when Jobs opens, and reconnects on `r` after a transport failure. Domain
  errors keep the session alive.
- The calendar view is local-only: personal entries and Keel card links are
  served by the same daemon and wire, not the HTML board or MCP.

## Consequences

- The TUI is a substantial client and must be tested as a state machine
  (`src/tui.rs` tests plus `src/tui/calendar.rs` tests), not just a renderer.
- Wire version changes and TUI releases move together (ADR 0001).
- The spec's "TUI list only" description and the HTML board's primacy are
  historical; the TUI now drives most human actions. The HTML board remains for
  browser/phone use and shares the same daemon verbs.

## References

- Commits: `6ff3b1c` (PR #41, terminal board), `52a801f` (PR #43, list width),
  `2667201` (PR #45, open-card refresh and planned jobs), `6d1c4dd` (PR #48,
  action safety and card context), `31e3da7` (PR #49, calendar), `abfe06e`
  (PR #46, accept-all), `cf06b85` (PR #51, TUI search and feedback rows).
- Code: `src/tui.rs`, `src/tui/calendar.rs`, `src/calendar.rs`,
  `keel-wire/src/lib.rs`, `src/daemon.rs` (`handle_frame`, action routes).
- Spec: "PR 13" and "Documents, URLs, and the design system" (TUI scope
  expanded).

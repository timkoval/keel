# ADR 0033: TUI Home screen and launch page

- Status: Accepted
- Date: 2026-12-30
- Scope: `keel tui` launch view, home layout, navigation, live overview

## Context

`keel tui` opened directly on the board list/card view. The TUI had no single place to show Keel identity (logo, connection/profile, versions), the live queue summary, or all modes at a glance. The `M` modes menu already switched Board, Projects, Calendar, Orchestrator chat, Flash, and Serial, but the startup experience was the board without a home hub.

## Decision

- Add `View::Home` as the default startup view for `keel tui`. `[tui] start = "home" | "board"` (default `"home"`) and `KEEL_TUI_START` allow opting into the previous direct-to-board launch. `App::new()` stays on `View::Board` so existing state-machine tests remain stable; `run()` uses `App::with_start(config.tui.start)`.
- Home renders a single-width Unicode/ASCII Keel logo (wide, compact, and micro variants), connection/profile badge, build/wire/schema version, live queue counts, a six-entry modes pane, and a `needs you` attention pane using the existing `BoardCache` rows and shared `list_status`/`mark_style` presentation. Counts: needs you, permits, plan review, feedback, active, conflicts, total.
- Home reuses the existing `RpcCmd::Reload`/`Request::Board` session and `BoardCache`; it adds no wire request, schema change, or daemon dependency. `SyncStatus` reflects Loading/Connected/Error for the home header and attention empty state.
- Navigation: `j`/`k` or arrows move; `Enter` opens the selected mode or attention card; `1`–`6` jump to Board, Projects, Calendar, Orchestrator chat, Flash, Serial; `Tab`/`h`/`l` switch panes; `b`/`n` open Board All/Needs You; `i` files a card; `r` refreshes; `*` toggles seasonal visuals; `?` opens help; `q` quits. `H` returns Home from Board, Calendar, Chat, Flash, or Serial normal/line mode; typing/confirming/raw Serial keeps `H` as data. `M` appends `7. Home` (and `0`), preserving `1`–`6`.
- Flash/Serial remember `return_view` when entered from Home or Board; `Esc` returns there. Seasonal visuals extend to Home (tree/snow in the attention pane and trailing blank rows), while header, popups, and prompts stay clean.
- Responsive layouts: Wide (`>=96x22`), Medium (`>=80x16`), Compact (`>=42x16`), and Micro fallbacks with the compact/micro logo and stacked panes. Header content clips safely and trees are suppressed when the pane is too small.

## Consequences

- A launch shows Keel identity, connection health, live needs-you counts/cards, and every mode in one keyboard-first screen.
- `KEEL_TUI_START=board` and `[tui] start = "board"` preserve the previous workflow; existing tests using `App::new()` keep Board behavior.
- The `M` modes menu grows to seven entries while `1`–`6` remain stable; `H` and `M`→`7`/`0` provide explicit Home return paths.
- No daemon, SQLite, wire v8, Android, or new crate dependency changes.

## References

- Code: `src/tui/home.rs` (logo, `HomeState`, `HomeSummary`, layouts, rendering), `src/tui.rs` (`View::Home`, `App::with_start`, `on_home_key`, `H`, `return_view`, status line/help), `src/config.rs` (`TuiStart`, `[tui] start`, `KEEL_TUI_START`), `src/tui/seasonal.rs`.
- Docs: `docs/usage.md` (Home, keys, `[tui] start`), `docs/adr/README.md`.
- Related: ADR 0008 (TUI action client), 0014 (orchestrator chat), 0019/0020 (remote/flash/serial views), 0025 (attention ordering), seasonal plan.

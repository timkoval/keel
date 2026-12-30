# ADR 0014: Embedded orchestrator chat in the TUI

- Status: Accepted (chat, transcripts, session resume, usage stats, calendar reads, skills, and Claude/Grok backends implemented; voice remains a follow-up)
- Date: 2026-12-16
- Scope: TUI chat view, MCP bridge, confirmed writes, skills, voice

## Context

The operator wants an orchestrator session (Claude or Grok) inside `keel tui`
to reference cards, ask questions, and drive cards. The initial design is
`~/agent-artifacts/shared/plans/keel-orchestrator-chat.md`. The implementation
shipped as PR #54 (read-only chat and `keel mcp --mode orchestrator`) and stack
#57 (proposal bridge and confirmed writes), on top of the Board and Calendar
views.

## Decision

- Add `View::Chat` in `src/tui/chat.rs`, keeping the board and calendar
  unchanged. `g` opens chat; `V` returns to the board.
- Use a **worker thread + `mpsc` channel**, not async: the worker owns one
  blocking Claude `stream-json` session and sends deltas/events/proposals to
  the TUI, which drains them on its 200 ms poll tick. Keep a backend boundary
  so a Grok or async implementation can replace it (ADR 0002).
- `keel mcp --mode orchestrator` exposes read-only `keel_board`, `keel_card`,
  `keel_find`, and `keel_review`, plus `propose_*` tools. It does not expose
  worker claim/submit tools or human-only verbs.
- Writes are proposals: the MCP process asks the TUI over a private Unix
  socket; the TUI validates the target, shows a preview, and waits for a
  decision. Standard proposals confirm with `y`; strong proposals (`apply`,
  `drop`, `resolve PR`, `merge`, `send`, `discard`, calendar delete) require
  typing `CONFIRM` then `Enter` or `Ctrl-S`. A `drop` proposal already
  carries the exact drop word; the operator's typed TUI confirmation is still
  `CONFIRM`. Accepted proposals emit existing
  `keel_wire::Request` effects over the TUI session, so the daemon guards,
  events, and audit log remain authoritative. Declined or closed proposals
  send nothing.
- Queued proposals are shown one at a time. `@` opens a multi-word fuzzy card
  picker; `a` toggles the selected board card as active context and `p` pins
  it. Explicit `@k_<id>` references, pinned cards, and the active card attach
  compact card projections in untrusted `<keel_card_data>` blocks (16 KiB turn
  budget, unchanged markers by `updated_at`, missing notices). A compact
  `<keel_board_index>` (up to 25 cards) is sent when the board changes so
  natural-language references resolve; `keel_find` is tokenized/fuzzy and
  compact by default with `full: true` for complete rows.
- The orchestrator stays separate from worker sessions; if work is needed, it
  files an inbox card or proposes an existing card action.
- The board is the memory, not the transcript. Chat transcripts are appended to
  `<data_dir>/chat/transcript.jsonl` (bounded loading to the last 512 KiB), the
  session id is stored per adapter at `<data_dir>/chat/session-<adapter>` for
  resume, and the status line shows the last turn's cost/token usage when
  available. Voice remains a follow-up.
- `[orchestrator] adapter = "claude" | "grok"` selects the chat backend and
  optional `model` passes `--model` (Grok also gets the matching model/provider
  definitions copied into its isolated `GROK_HOME`);
  `[orchestrator] calendar_read = true` adds read-only `keel_calendar_list` and
  `keel_calendar_show` tools (off by default); `[orchestrator] skills` appends
  configured skill files to the chat prompt.
- Grok uses per-turn `grok --single --resume` runs with an isolated `GROK_HOME`
  under the data directory, a Keel MCP server definition, and only the
  `search_tool`/`use_tool` MCP meta-tools available, sharing the proposal
  bridge/transcript path.

## Consequences

- No new runtime dependency; the TUI event loop stays synchronous and a slow
  model turn cannot freeze rendering.
- The confirmed-write queue is required before the orchestrator can drive
  cards; the existing wire verbs and daemon guards remain the authority.
- Grok headless turns auto-deny calls that permission rules refuse; the
  orchestrator exposes no shell/file tools in the first place. Live Claude
  turns on the build host remain unverified until the CLI is logged in.
- The proposal mechanism does not change worker claims, leases, or merge
  rules.

## References

- Design doc: `~/agent-artifacts/shared/plans/keel-orchestrator-chat.md`.
- Commits/PRs: `ad1cbbe` (PR #54, read-only chat), `1815814` (proposal bridge),
  `0beb15b`, `ff1e9b3`, `d94773f` (PR #56, proposal queue/preview/context),
  `35eee15` (PR #60, calendar reads, transcript resume, usage stats),
  `f833278` (PR #65, skills and card autocomplete), `e6c34cc` (PR #75, blocking
  bridge read), `c5d1a97` (PR #78, card references).
- Code: `src/tui.rs` (`View`, `event_loop`), `src/tui/chat.rs`,
  `src/tui/chat/worker.rs`, `src/orchestrator_bridge.rs`, `src/mcp.rs`.
- ADR 0001 (wire/surface boundary), ADR 0002 (thread model), ADR 0007
  (TCP/surface exceptions).

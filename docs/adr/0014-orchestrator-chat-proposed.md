# ADR 0014: Embedded orchestrator chat in the TUI

- Status: Accepted (v1 implemented; Grok, transcripts, skills, voice, and calendar reads remain follow-ups)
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
  typing `CONFIRM` then `Ctrl-S`. Accepted proposals emit existing
  `keel_wire::Request` effects over the TUI session, so the daemon guards,
  events, and audit log remain authoritative. Declined or closed proposals
  send nothing.
- Queued proposals are shown one at a time. `@k_<id>` references expand a
  clipped card snapshot into the prompt once per distinct card.
- The orchestrator stays separate from worker sessions; if work is needed, it
  files an inbox card or proposes an existing card action.
- The board is the memory, not the transcript. Chat transcripts are currently
  in-memory only; persistent transcripts, session resume, Grok, skills, voice,
  and calendar reads are follow-ups.

## Consequences

- No new runtime dependency; the TUI event loop stays synchronous and a slow
  model turn cannot freeze rendering.
- The confirmed-write queue is required before the orchestrator can drive
  cards; the existing wire verbs and daemon guards remain the authority.
- Grok needs MCP server wiring in its ACP `session/new`/`session/load`, and
  its answer/question path differs from Claude's. Live Claude turns on the
  build host remain unverified until the CLI is logged in.
- The proposal mechanism does not change worker claims, leases, or merge
  rules.

## References

- Design doc: `~/agent-artifacts/shared/plans/keel-orchestrator-chat.md`.
- Commits: `ad1cbbe` (PR #54, read-only chat), `1815814` (proposal bridge),
  `0beb15b`, `ff1e9b3`, `d94773f` (proposal queue, preview, context).
- Code: `src/tui.rs` (`View`, `event_loop`), `src/tui/chat.rs`,
  `src/tui/chat/worker.rs`, `src/orchestrator_bridge.rs`, `src/mcp.rs`.
- ADR 0001 (wire/surface boundary), ADR 0002 (thread model), ADR 0007
  (TCP/surface exceptions).

# ADR 0014: Embedded orchestrator chat in the TUI (proposed)

- Status: Proposed (not implemented)
- Date: 2026-12-15
- Scope: TUI chat view, MCP bridge, confirmed writes, skills, voice

## Context

The operator wants an orchestrator session (Claude or Grok) inside `keel tui`
to reference cards, ask questions, and drive cards. Today the TUI has
`View::Board` and `View::Calendar`; the MCP proxy exposes only eight
worker/intake tools and cannot reach approve/merge/drop/accept/reject. The
prepared design is `~/agent-artifacts/shared/plans/keel-orchestrator-chat.md`.

## Decision (proposed)

- Add `View::Chat` in a new `src/tui/chat.rs`, keeping the board and calendar
  unchanged.
- Use a **worker thread + `mpsc` channel**, not async: the worker owns one
  blocking Claude/Grok session and sends deltas/events/proposals to the TUI,
  which drains them on its 200 ms poll tick. Keep a `ChatBackend` trait so a
  future async or daemon-hosted backend can replace it (ADR 0002).
- v1 is read-only: resolve `@card` references, expose board/card/search/queue
  reads, and let the session explain and triage. It does not edit code.
- Writes are proposals: the session emits a pending action, the TUI confirms
  with a key, and the TUI calls the existing wire verbs. Do not add human verbs
  to `keel mcp`; that would break the worker-only tool boundary. PROD apply,
  outbound messages, merges, and destructive actions require explicit
  confirmation; voice requires read-back plus keypress/typed confirmation.
- The board is the memory, not the transcript: decisions go to card notes and
  events so a fresh session can rebuild context. Keep a per-workspace chat
  transcript under the data directory if needed.
- The orchestrator stays separate from worker sessions; if work is needed, it
  files a card or job.
- Skills: reuse the existing intake `config_dir/skills/<name>/SKILL.md`
  convention or agent-side skill discovery; PR #51's `pr_skill`/`pr_skills`
  names are not a bundled skill file. Do not block v1 on PR #51.
- Calendar reads can be added later; the HTML board, Teams, and MCP calendar
  tools remain out of scope pending the privacy decision.

## Consequences

- No new runtime dependency in v1; the TUI event loop stays synchronous and a
  slow model turn cannot freeze rendering.
- A confirmed-write queue is required before the orchestrator can drive cards;
  the existing wire verbs and daemon guards remain the authority and audit log.
- Grok is a second backend and needs MCP server wiring (`mcpServers` is empty
  in the current ACP `session/new`/`session/load`).
- The proposal does not change Keel's worker claims, leases, or merge rules.

## References

- Design doc: `~/agent-artifacts/shared/plans/keel-orchestrator-chat.md`.
- Code: `src/tui.rs` (`View`, `event_loop`), `src/mcp.rs` (tool list and
  surface split), `src/adapters/claude.rs`, `src/adapters/grok.rs`.
- ADR 0001 (wire/surface boundary), ADR 0002 (thread model), ADR 0007
  (TCP/surface exceptions).

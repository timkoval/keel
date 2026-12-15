# ADR 0003: Claude runs through Herdr; Grok runs over private ACP

- Status: Accepted (supersedes the spec's direct-exec Claude adapter)
- Date: 2026-12-15
- Scope: worker adapters, session lifecycle, questions

## Context

The original design specified direct `claude` execution with `plan` mode for
planning and review, and an ACP client for Grok. During implementation, Claude
sessions were moved into Herdr so the daemon can start, resume, and prompt a
named session without managing a long-lived child stdout. In particular, the
question hook needs a session that can wait for a human answer and be prompted
again in place.

## Decision

- The Claude adapter calls `herdr` to start or prompt a named Claude session
  (`src/adapters/claude.rs`). The daemon does not exec `claude -p` directly.
- Session names derive from the card and role suffix: plan/revise share
  `draft`; review and resolution review have their own names; implement,
  resolve, prepare, and apply use the permission-mode suffix.
- Claude runs in `auto` for plan, revise, review, resolve-review, prepare, and
  apply because plan mode cannot write the result file. Implement and resolve
  may use a plan override of `plan`, `auto`, or `acceptEdits`; other modes are
  refused.
- Claude sessions receive a `PreToolUse` hook for `AskUserQuestion` through
  `--settings`. The hook denies the tool, stores the question on the live
  item or job claim, and the TUI/board answers it; the same session is prompted
  with the answer.
- Grok continues to run `grok agent --no-leader serve` with a per-job secret
  and a private ACP client. One Grok session id is stored per card in
  `items.grok_session_id` and resumed across roles until merge. Grok questions
  and permissions arrive as ACP server requests and appear as permit rows.
- `x.ai/exit_plan_mode` is cancelled; Keel plans are JSON files, not Grok plan
  mode.

## Consequences

- Herdr is now a required runtime dependency for Claude-backed cards, contrary
  to the spec's "no Herdr" v1 rule. It must be installed and reachable on PATH.
- A Claude session survives across turns and can be re-prompted after an
  answer; the daemon tracks liveness and results through Herdr.
- The spec's Claude bundle fields and direct-exec command line are historical.
  The current contract is the prompt + result file + Herdr session + hook.
- Question delivery differs by worker: Claude questions are in the card Talk
  section; Grok questions are permit rows answered from the list or `keel
  permit`.

## References

- Commits: `4aad38f` (PR #11, Herdr session), `e7d5c39` (PR #18, scratch
  plans), `40093a0` (PR #19, plan result without plan mode), `2ebd4d9` (PR #21,
  idle before prompt), `8c6c541` (PR #44, session recovery).
- Code: `src/adapters/claude.rs`, `src/adapters/grok.rs`, `src/herdr.rs`,
  `src/ask.rs`, `src/daemon.rs` (`deliver_answer`, `ask_response`).
- Spec: "Worker adapters" (Claude section now stale).

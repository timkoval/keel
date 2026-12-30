# ADR 0013: Prepare/apply ask for human-only steps

- Status: Accepted
- Date: 2026-12-15
- Scope: ops prepare/apply prompts, blocked dry-run ergonomics

## Context

A blocked dry run returns `ready: false` / `applied: false` and waits in
`awaiting_approval`; approve is refused and the only retry was reject with a
typed note. Jobs already handle a manual block better: the session asks a
question through its question tool, waits in place, and retries after the
answer. Prepare and Apply sessions have the same question hooks (Claude's
`AskUserQuestion` on the item claim; Grok's ACP question), so the prompt can
use the same pattern.

## Decision

Add prompt guidance to both `Role::Prepare` and `Role::Apply`:

- When a human-only step blocks the run (login, VPN, missing secret, an answer
  from someone), ask through the question tool instead of returning
  `ready: false` / `applied: false`.
- Put the exact command (e.g. a CLI login command) in the question and offer
  two options: `Done, retry` and `Stop, write it as blocked`.
- Do not write the result JSON until the answer arrives; wait in the same
  session, then retry and finish.
- Use `ready: false` / `applied: false` only for a real dry-run/apply failure
  that needs a new decision.
- If the question tool is unavailable, fall back to the failure result with
  the command in `summary`.

No daemon, state, wire, or TUI change is part of this decision.

## Follow-up: durable needs steps

A prepare/apply result may also carry `needs: [{label, command, check}]`. The card
renders a `NEEDS YOU` block with the command and check, `approve` stays hidden
while needs remain, and `R` or `keel retry-needs ID` returns the card to
`preparing`/`applying` with no note. This is for longer waits that should not
hold a worker session. `needs` is cleared on retry; the next result decides
whether the step is done. `retry_needs` clears the stored prepare/apply result document and wire version 5 adds `RetryNeeds`.

## Consequences

- The operator answers the question in the card Talk section (Claude) or the
  permit row (Grok); the same session resumes with no re-plan and no typed
  note.
- A long wait still holds the session/lease until answered; a durable
  "needs you" step lets it do the wait without holding a worker session.
- The prompt text is part of the prepare/apply contract and is covered by
  prompt tests.

## References

- Commits: `39781b1` (PR #52, merged as `7819a3d`), `4c871ea` (PR #64, durable needs steps and `RetryNeeds`).
- Code: `src/claim.rs` (`push_manual_step_guidance`, Prepare/Apply prompts).
- Tests: claim prompt tests for both roles.

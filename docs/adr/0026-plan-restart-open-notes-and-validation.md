# ADR 0026: Plan restart, open-note waiver, and plan validation

- Status: Accepted
- Date: 2026-12-30
- Scope: starting a plan from an inbox card, open notes, plan result validation

## Context

Auto-plan never restarts a card after a plan claim has run, so a stopped plan left an inbox card with only `keel run` as escape. Notes left on an inbox card did not reach the planner because only revise listed open points; the plan could not resolve them, approve refused the card, and only `keel waive` could clear a point. A plan could also be rejected for naming a repo/branch the card already owns, and a failed plan run was stored as a human release with no reason.

## Decision

- Add a person-surface route `POST /v1/items/<id>/plan` (CLI `keel plan ID`; TUI `S` with confirmation on an inbox card; chat `propose_plan` confirmed in the TUI). It accepts only an inbox, unclaimed, filed card and starts the card's plan worker, returning why when ineligible. Wire v8 later adds `Request::StartPlan` (ADR 0019).
- Plan prompts list open points and ask for `resolved_point_ids`; approve waits while any point remains open. The existing `keel waive` route gains a TUI `W` action (close the first open note after confirmation) and chat `propose_waive`. Wire v8 later adds `Request::Waive`.
- Plan validation checks repo/branch only when the card needs them; a finished plan is not discarded for unusable values in fields the card already owns. A failed plan/revise/prepare/apply records a daemon `failed: <reason>` release event and shows that reason on the card until the next claim, rather than a bare human release.

## Consequences

- A stopped plan is recoverable without deleting or recreating the card, and the card worker remains the authority for planning.
- Notes on an inbox card reach the planner and can be resolved or explicitly waived before approval.
- Card validation and failure display are truthful: irrelevant plan fields do not discard work, and a failed run has a visible reason.
- TUI and chat plan/waive actions go through the same daemon guards as CLI actions.

## References

- Commits/PRs: `6b28f7e` (PR #79, start planning from TUI/chat/CLI), `d7ea91b` (PR #79, open notes and waive), `d751243` (PR #80, keep finished plans and record failed runs), `718f00b` (wire v8 StartPlan/Waive).
- Code: `src/daemon/mod.rs` (`act_plan`, `plan_ready`, `item_failure`), `src/claim.rs` (plan prompt open notes), `src/state.rs` (`validate_plan_json`, `checkout_from_plan`, `Release::failed`), `src/tui.rs` (`start_plan`, `waive_note`), `src/tui/chat.rs` (`propose_plan`, `propose_waive`), `docs/usage.md`.
- Related: ADR 0003, ADR 0013, ADR 0019.

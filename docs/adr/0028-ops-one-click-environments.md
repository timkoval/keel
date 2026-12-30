# ADR 0028: Ops one-click environments

- Status: Accepted (extends ADR 0005)
- Date: 2026-12-30
- Scope: ops plan auto-approval, verified apply, approved-draft sending

## Context

Ops dry runs normally wait for a person to approve the plan and then approve the dry run, even when a card targets a low-risk named environment. Repeating the plan approval added friction while still needing one human review of the exact changes and a safe apply when live state may drift.

## Decision

- `[ops] one_click_envs` lists environment names (`uat`, `sim`, `prod`, or another lowercase ASCII alphanumeric/hyphen name up to 16 characters). An ops plan that names `env` in the list, names tools, and has no open notes is approved by the daemon and moves to `preparing`; migration 017 marks the item `one_click` and stores `messages.approved_at`.
- The person approves the dry run once. That approval stamps the drafts present at that moment as approved; drafts written later stay drafts. Apply receives the approved dry run, rechecks the before state, refuses with `drift: ...` if live state moved, and must report `verify: {ok, detail}` read back from the live state. Only `applied: true` with `verify.ok == true` reaches `done`; missing or failed verify returns to `awaiting_approval`.
- After a verified one-click apply, the daemon sends only the stamped approved drafts through the Teams outbox on the next tick, logging send errors on the item and leaving failed drafts in place. Unlisted environments and plans with no `env` keep the ordinary manual flow.
- Removing an env from `one_click_envs` and restarting stops new automatic approvals; an already marked card keeps its flag. Ineligible plans (no tools, open notes, non-ops) are skipped rather than retried forever.

## Consequences

- Ops work in listed environments has one human approval point while still providing a diff, drift refusal, and read-back verification.
- Automatic sending is bounded by the drafts stamped at approval; new drafts cannot ride along later.
- The flag and approved timestamp are stored; clearing the config does not rewrite existing cards.
- Unlisted or unlabeled ops plans retain the explicit two-step approval flow.

## References

- Commits/PRs: `74788e2` (PR #72, one-click approval for listed environments), `e5011e2` (PR #72, republish cards and skip ineligible plans).
- Code: `src/state.rs` (`one_click_candidates`, `approve_one_click`, `approved_unsent`, apply verify handling), `src/daemon/mod.rs` (`sweep_one_click_plans`, `sweep_one_click_send`), `src/config.rs` (`one_click_envs`), `migrations/017_one_click.sql`, `src/claim.rs` (one-click prompts), `docs/usage.md`.
- Related: ADR 0005, ADR 0007.

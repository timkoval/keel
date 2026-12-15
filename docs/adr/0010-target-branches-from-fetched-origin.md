# ADR 0010: New target branches start from fetched origin

- Status: Accepted
- Date: 2026-12-15
- Scope: feature branch creation, approval base, stale-branch prevention

## Context

`ensure_local_branch` originally created a missing target branch from local
`main`/`master`. Local main is often weeks behind, so new target branches
started stale and later jobs had to bring main in. The branch-creation path
also needed to refuse the base branches themselves and never move a branch that
already exists.

## Decision

- `ensure_local_branch` fetches `origin` before creating a missing branch.
- After a successful fetch, the tip is `origin/main`, then `origin/master`,
  then local `main`/`master`, then `HEAD`. If the fetch fails, local
  `main`/`master` is preferred, with remote refs and `HEAD` as fallbacks.
- `main` and `master` are refused as target branches (`base_branch`).
- An existing branch is never moved.
- `act_approve` calls `ensure_local_branch` for code cards before pinning
  `base_sha`, so a missing branch is created from the fetched default. Ops
  cards skip branch handling.
- The fix does not move an existing stale branch; those need a manual base
  correction.

## Consequences

- Plan and approval now fetch origin when a branch is missing, which can add a
  network round trip to the first claim.
- A card whose target is `main`/`master` now fails with a clear error at
  plan/approve instead of silently using a base branch.
- Existing cards with stale target branches remain stale; the operator must
  rebase or recreate them. Tests that used `main` as a feature branch were
  updated to use `feat`.

## References

- Commit: `08fa67f` (PR #50, merged as `baf80aa`).
- Code: `src/git.rs` (`ensure_local_branch`, `default_tip`, `base_branch`),
  `src/daemon.rs` (`act_approve`), `docs/usage.md`.
- Tests: `git::branch_tests`.

# ADR 0004: Automatic local merge and draft pull request

- Status: Accepted (supersedes the spec's no-push, CLI-only merge rules)
- Date: 2026-12-15
- Scope: merge lifecycle, feature branch, GitHub pull request

## Context

The spec made the human `keel merge` command the only way to move an item from
`awaiting_merge` to `merged`, and explicitly said v1 does not push or sync
GitHub. In practice, the daemon now lands accepted work automatically when the
checkout is ready, then publishes the feature branch as a draft pull request so
the human can review and merge it on GitHub. Local merge and GitHub merge remain
separate: Keel never merges the pull request itself.

## Decision

- On `awaiting_merge`, the daemon's sweep picks the oldest eligible item per
  repo when there is no `merge_conflict` and no active `resolve` /
  `resolve_review` claim, and runs `merge_local` in `Auto` mode.
- The local merge still takes the common-git-dir flock and follows the same
  integrate and primary checkout rules. Conflicts move the item to
  `merge_conflict` and start the resolver.
- Integrate uses `cherry-pick --ff` replay of accepted leaf commits instead of
  `git merge --no-ff`; the integrate branch therefore has no merge commit for a
  clean replay. `CHERRY_PICK_HEAD` marks an in-progress replay.
- After a local merge, the feature-branch sweep pushes the branch to `origin`
  when it is ahead and opens or reuses a **draft** pull request into `main` via
  `gh pr create --draft`. The URL is stored on the item. A branch named `main`
  or `master` is refused.
- The daemon does not merge the pull request. The human merges it.
- If a PR-skill is configured, the draft creation may be delegated to that
  skill (ADR 0012); the default Rust path uses `gh` directly.
- A finished pull-request worktree is released/detached before a later merge
  needs the checkout.

## Consequences

- "No push" and "only the human can merge locally" are no longer true. The
  local landing is automatic; the GitHub merge remains human.
- An operator who does not want the daemon to land a clean item must leave a
  conflict or keep the checkout ineligible; there is no separate "ask before
  auto-merge" switch in the current tree.
- The feature branch is visible on GitHub as a draft before review is finished.
  The spec's "GitHub/PR sync is a non-goal" needs to be read as historical.
- The PR base is fixed at `main`; the branch to update is the item's
  `target_branch`, which is created from fetched origin (ADR 0010).

## References

- Commits: `6d80086` (PR #9, auto-merge), `a6418d2` (PR #10, feature PR),
  `f253fe2` (PR #38, release PR worktree), `bdcca21` (PR #51, cherry-pick
  integrate), `08fa67f` (PR #50, target branch base).
- Code: `src/daemon.rs` (`sweep_auto_merge`, `merge_waiting`,
  `sweep_feature_prs`, `publish_feature_pr` calls), `src/git.rs`
  (`merge_local`, `finish_auto`, `publish_feature_pr`, `ensure_pr`,
  `cherry_pick_head`).
- Spec: "Goals", "Illegal transitions", "Jobs, depth, worktrees, merge" (merge
  and push clauses superseded).

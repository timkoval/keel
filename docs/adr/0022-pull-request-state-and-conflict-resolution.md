# ADR 0022: Pull request lifecycle after local merge

- Status: Accepted (extends ADR 0004)
- Date: 2026-12-30
- Scope: GitHub PR state tracking, PR conflict resolution, fixer budgets, closed PR cards

## Context

ADR 0004 covers landing accepted leaves locally and opening a draft pull request. The GitHub pull request has its own lifecycle after that: it can remain open, be merged on GitHub, be closed unmerged, or conflict with the default branch. The operator needed the board to show that lifecycle, a way to resolve a conflicting pull request from the merged card, and a way to clear a card whose pull request was closed without a merge.

## Decision

- Migration 016 adds `pr_state` (`open`, `merged`, `closed`), `pr_merged_at`, and `pr_merge_sha` to `items`. The stored item state stays `merged`; board/card/project/TUI reads derive `pr_open`, `remote_merged`, or `pr_closed` from the stored state plus those columns. There is no new item state in the database state machine.
- On startup and every five minutes the daemon runs a PR sweep (`gh pr view --json state,mergedAt,mergeCommit`) for cards with a stored PR URL. `remote_merged` records the GitHub merge time/commit. A merged card with a reply target gets a `Merged <url>` draft; no message is sent automatically. A current PR closed unmerged is rechecked against an earlier PR from the same branch when one exists, and a merged earlier PR restores `merged`.
- `pr_open` and `pr_closed` show the stop word `pr`, while `remote_merged` shows `done`. `pr_closed` sorts with cards that need a person and stays open to comments and drop; dropping it keeps accepted jobs accepted.
- Resolving a conflicting PR is a manual action from a merged card with an HTTPS PR link. Keel asks GitHub whether the PR is actually conflicting; if not, no agent starts. A clean merge of the publish base (ADR 0023) into the feature branch is pushed without starting an agent. A conflict starts the existing resolve fixer and resolution review, then pushes the feature branch and returns the card to `merged`. The primary checkout is not moved, and the GitHub PR itself is never merged by Keel.
- Local merge conflicts and pull-request conflicts have separate three-pass fixer budgets. A PR fixer is accepted on the feature branch instead of `keel/<item>/integrate`. `keel merge --continue` on a PR conflict pushes the branch; `--abort` returns the card to `merged` while keeping the local land.
- When the chat bridge accepts a proposal, it reports Keel's actual result back to chat, including a refusal after the proposal was accepted.

## Consequences

- The board and card show what GitHub did with the PR without changing the core `merged` transition or scheduling a second local merge.
- Closed PRs remain visible and actionable rather than becoming permanent `merged` cards.
- PR conflict resolution has its own budget and base, so it cannot consume the local merge fixer budget or reject a feature-branch commit for lacking an integrate branch.
- Keel still never merges the GitHub pull request; a human does that in GitHub.

## References

- Commits/PRs: `543588f` (PR #28, resolve a PR from the merged card), `36fd304` (PR #29, separate local and PR fixer counts), `ce13147`/`7f3b587` (PR #71, remote PR state sweep), `c8f1f8e` (PR #76, closed-PR cards and proposal result).
- Code: `src/git.rs` (`pr_mergeable`, `begin_pr_merge`, `classify_pr_view`), `src/state.rs` (`record_pr_url`, PR state updates), `src/daemon/mod.rs` (`sweep_feature_prs`, `act_resolve_pr`), `src/render.rs`, `migrations/016_pr_state.sql`.
- Related: ADR 0004 (auto-merge and draft PR), ADR 0023 (publication remote/base), ADR 0006 (fixer budgets and leaf merge).

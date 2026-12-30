# ADR 0025: Board attention ordering and the Needs You queue

- Status: Accepted (extends ADR 0008)
- Date: 2026-12-30
- Scope: Board row ranking, filters, permits, stop words, TUI list presentation

## Context

The board lists many cards across states; a person opens it to find work waiting on them. Sorting only by time or state made the important rows easy to miss, and the TUI and HTML board could drift if each implemented its own ranking. Permits from jobs also needed to stay attached to the card they block so answers target the right thing.

## Decision

- Share one attention rank in `src/render.rs`: `merge_conflict` (0), a question or pane wait (1), `awaiting_plan_review` (2), `awaiting_approval` (3), a job waiting for accept or `pr_closed` (4), ordinary moving work (5), landed/done (6), dropped (7). The board and TUI use the same rank and stop-word vocabulary (`inbox`, `plan`, `build`, `merge`, `pr`, `done`); exact state stays visible beside the stop word.
- TUI `f` cycles `all`, `needs you`, `plan review`, and `feedback`. `needs you` includes conflicts, questions, permits, plan approvals, op approvals, revision requests, ready jobs, feedback, and queued manual work. `feedback` includes cards waiting for approval as well as reviews.
- Placement rules: item permits annotate the item row and replace its detail; job permits sit directly after their parent card when the card is present, with orphan permits appended to the ranked rows. The TUI keeps the permit detail and full question content available rather than hiding it in the status line.
- TUI and HTML board actions target explicit IDs: list actions use the selected row and card-pane actions use the open card. Confirmations gate destructive or externally visible actions; help and key hints describe the active mode.
- The board remains one attention-ordered list, with the terminated/dropped tail at the bottom; the HTML page derives its row class from the same ranking. The HTML board also ships a manifest and icons for a home-screen link, with no service worker (PR #33).

## Consequences

- A person sees blockers and decisions first on both the browser board and `keel tui`.
- Permit answers cannot drift to a neighboring card, and orphan permits remain visible instead of disappearing.
- New states must be assigned a rank and stop word in the shared renderer; screen-specific sorting would reintroduce drift.
- `needs you` is a view over shared data, not a separate queue or database state.

## References

- Commits/PRs: `9409d5d` (PR #33, home-screen manifest and icons), `9d65618` (PR #34, list by attention and plan above comment), `7ecec82` (PR #35, visible edges and stop words), `cf9c3b6` (PR #36, one terminal face and card order), `4a444a9` (PR #46, accept-all), `b9358e7` (PR #48, action safety and card context), `d0c3160` (PR #61, Needs You filter and orphan permits), `f632e63` (PR #37, Teams/board surface).
- Code: `src/render.rs` (`attention_rank`, `stop_name`, board rendering), `src/tui.rs` (`needs_you`, `visible_rows`, `place_permits`), `src/daemon/mod.rs` (board snapshots), `docs/usage.md` (Board filter).
- Related: ADR 0007, ADR 0008.

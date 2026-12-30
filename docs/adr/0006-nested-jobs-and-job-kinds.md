# ADR 0006: Depth-2 jobs, containers, and job kinds

- Status: Accepted (supersedes the spec's slice-1 `subjobs` reject)
- Date: 2026-12-15
- Scope: plan jobs, nesting, merge eligibility

## Context

The spec planned nesting as a later PR and rejected any non-empty `subjobs` in
slice 1. The current tree has implemented depth-2 jobs and added job kinds for
non-code work.

## Decision

- Plans may contain jobs with one level of `subjobs`. A job with children is a
  container (depth 1) and is not claimable; children are leaves (depth 2).
  Depth 3 is rejected.
- `keel approve` inserts containers and leaves in order. Empty `jobs` still
  becomes one leaf titled with the item. Leaf `ord` remains strictly increasing
  across containers because merge resume uses `ord > integrate_ord`.
- Job `kind` is `code`, `findings`, or `manual`. Findings and manual jobs are
  not merged as code commits. A manual job waits in `awaiting_accept` after
  submit; a human accepts it like a reviewed leaf.
- Accepting a container propagates when all children are accepted. Merge only
  consumes code leaves; the item reaches `awaiting_merge` when every job row is
  accepted.
- `keel retry` is still the dirty-worktree recovery. Parallel implement leaves
  can share one card session and be claimed/run together.
- A later leaf starts at the latest earlier accepted commit when that commit
  fast-forwards the approved base, and the review diff starts there too. A
  branch that already has its own commits stays where it is (PR #27).

## Consequences

- The spec's "slice-1" restriction is gone; plans with `subjobs` are valid.
- Board/card views must distinguish containers, leaves, and manual/findings
  kinds. The card lists planned jobs before approve.
- Merge order and integrate resume must count ords across containers, not just
  top-level jobs.

## References

- Commits: initial stack PR 12 (`0140db0` / `2a1a47d`, depth-2 jobs), `43de3ac`
  (PR #27, start a later leaf at the accepted commit), `8437d83`
  (PR #31, job kind/tag/ask), `2615641` (PR #30, parallel leaves), `2667201`
  (PR #45, list planned jobs), `d96cf70` (PR #29, fixer passes).
- Code: `src/state.rs` (`validate_plan_json`, `approve`, `parse_plan_job`,
  job-kind handling, `submit_manual`), `migrations/012_job_kind.sql`.
- Spec: "Goals" item 5, "Nesting depth" and "PR 12" (superseded).

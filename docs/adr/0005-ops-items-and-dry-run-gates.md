# ADR 0005: Ops items and dry-run gates

- Status: Accepted
- Date: 2026-12-15
- Scope: non-code work, prepare/apply lifecycle, timed intake

## Context

The original spec described a code pipeline from plan to local merge. Production
changes and other non-code work need a different lifecycle: show the intended
change first, let a human approve the dry run, then apply it. Keel now models
those as `kind=ops` items, alongside timed intake skills and a configurable
work root.

## Decision

- Items have `kind=code` or `kind=ops`. Ops items have no branch.
- Ops states are `preparing`, `awaiting_approval`, `applying`, and `done`, in
  addition to the normal inbox/plan states. A human rejects a dry run or
  applies it.
- Prepare returns a JSON result with `diff`, `ready`, optional `summary`, and
  optional message drafts. `ready: false` is stored and the item waits in
  `awaiting_approval`; `approve_change` refuses until a later prepare says
  `ready: true`.
- Apply returns `applied`; `applied: false` returns to `awaiting_approval` with
  the reason. `done` requires `applied: true`.
- `keel reopen ID` returns a done ops item to `preparing`.
- A plan for an ops item must name the tools it uses; the adapter is limited to
  those tools. Ops prompts ask a human-only blocked step through the question
  tool (ADR 0013).
- Timed intake is configured by `[intake.<name>]` blocks and loads a markdown
  skill from `config_dir/skills/<name>/SKILL.md`, falling back to the bundled
  `plugin/skills/` copy. `work_root` moves worktrees/scratch out of the data
  directory.

## Consequences

- Ops items share the item table and event log but not the branch/job merge
  path. They must be excluded from branch creation and code approval logic.
- A blocked dry run is visible as `awaiting_approval` with the summary; the
  old "only reject with a note" retry path remains, while the prompt now
  prefers asking a question (ADR 0013).
- The spec's schema and state diagrams do not include these states; this ADR
  is the current reference for ops behavior.

## References

- Commits: `9c44919` (PR #13, ops intake), `ffe4a0f` (PR #14, skill file),
  `620b17f` (PR #15, config adapter), `aa8df5d` (PR #16, work root), `9f2c153`
  (PR #20, ready/applied gates), `8c6c541` (PR #44, session recovery),
  `39781b1` (PR #52, manual-step questions).
- Code: `src/state.rs` (`approve_ops`, `submit_prepare`, `approve_change`,
  `submit_apply`, `reopen_item`), `src/daemon.rs` (`ops_fields`),
  `src/intake.rs`, `src/config.rs`.
- Spec: "Data model" and "State machine" (ops is an addition).

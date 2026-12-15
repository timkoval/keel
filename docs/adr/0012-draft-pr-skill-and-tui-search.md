# ADR 0012: Draft PR skills, TUI search, and cherry-pick integrate

- Status: Accepted
- Date: 2026-12-15
- Scope: post-merge PR creation, TUI list search, integrate replay

## Context

After the local merge, Keel opens a draft pull request. The PR title/body were
built from the first code job and plan summary, which is not enough when a
repository has a house PR style. The TUI also lacked title search and did not
show approval cards in the feedback filter. Finally, the integrate branch used
merge commits for each leaf, while the desired join was a replay of leaf
commits without a merge commit.

## Decision

- Add optional `pr_skill` and `[pr_skills]` config. A repo key wins over org,
  which wins over `pr_skill`. When set, the daemon asks Claude to follow that
  skill to write the title/body and open the draft, with a cooldown after a
  failed run. With no skill, the Rust `gh pr create --draft` path remains.
  The skill is a name; the skill file must be available to the agent, not
  bundled automatically by this PR.
- Add `/` title search in the TUI; Enter keeps the query, Esc clears it. The
  feedback filter also includes cards awaiting approval.
- Integrate replays accepted job commits onto `keel/<item>/integrate` with
  cherry-pick, so the integrate join has no merge commit. `CHERRY_PICK_HEAD`
  is the in-progress marker; merge-resume logic still uses `integrate_ord`
  and `integrate_sha`.

## Consequences

- PR publishing can be repository-specific without changing daemon code.
  A bad skill run does not open a second request and is rate-limited.
- The PR flow depends on the configured skill being installed/visible in the
  agent session; otherwise it falls back to the error path/cooldown.
- The spec's `git merge --no-ff` leaf-join description is superseded by the
  cherry-pick replay; leaf merge order and accepted-only rules are unchanged.

## References

- Commit: `bdcca21` (PR #51, merged as `cf06b85`).
- Code: `src/pr.rs`, `src/config.rs` (`pr_skill`, `pr_skills`,
  `pr_skill_for`), `src/git.rs` (`replay_branch`, `cherry_pick_head`,
  `integrate_ready`), `src/tui.rs` (`/` search, feedback rows),
  `docs/usage.md` (Pull requests section).
- Tests: `pr::tests`, `tui::tests` search/feedback, `git`/`cli` cherry-pick
  resume tests.

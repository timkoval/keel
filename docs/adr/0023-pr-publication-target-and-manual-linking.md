# ADR 0023: Pull request publication remote, base, and manual linking

- Status: Accepted
- Date: 2026-12-30
- Scope: GitHub remote/base selection, HTTPS fallback, manual PR linking

## Context

Assuming `origin` and `main` breaks repositories whose `origin` is an archived mirror or whose GitHub remote has another name, and repositories whose default branch is `develop`. Keel also needed to adopt a pull request opened by hand and track it like one it created.

## Decision

- `publish_remote` chooses the GitHub remote in this order: git config `keel.remote` when it names a configured remote; `origin` when its URL is a GitHub URL; the repository's only GitHub remote; otherwise `origin`.
- `upstream` chooses the base in this order: git config `keel.base` when it resolves; `<remote>/HEAD`; the GitHub default branch (remembered as `<remote>/HEAD`); `main`. New target branches start from that base, PR conflict merges bring it into the feature branch, and `gh pr list`/`gh pr create` use it.
- A push, fetch, or `ls-remote` that fails over the configured remote URL is retried once over `https://github.com/<owner>/<repo>.git` using `gh auth git-credential` with the global git config omitted, so an `insteadOf` rewrite from https to ssh does not defeat the fallback.
- `keel pr ID URL` links a pull request opened by hand to a `merged` card. Keel reads the PR head branch with `gh` and refuses the link unless it matches the card's branch. Once linked, the PR sweep treats it like a Keel-created PR.

## Consequences

- Repositories need no rename of their git remotes; `keel.remote` and `keel.base` override when inference is insufficient.
- Publishing uses the repository's real GitHub remote and base branch rather than silently pushing to an unrelated origin or the wrong base.
- Manual PRs participate in remote state tracking only after the explicit link check passes.
- A missing GitHub remote or ambiguous default branch produces an error and no publication attempt.

## References

- Commit: `07c6742` (PR #79, publish to GitHub remote/base and link a PR by hand).
- Code: `src/git.rs` (`publish_remote`, `upstream`, `publish_feature_pr`, HTTPS retry helper), `src/daemon/mod.rs` (`act_link_pr`, `link_pr_response`), `src/cli.rs` (`pr` command), `docs/usage.md` (Pull requests).
- Related: ADR 0004, ADR 0010, ADR 0022.

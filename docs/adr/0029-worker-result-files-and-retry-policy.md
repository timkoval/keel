# ADR 0029: Worker result files and retry policy

- Status: Accepted
- Date: 2026-12-30
- Scope: worker result files, role isolation, clean-failure retries

## Context

Workers write JSON results to files under the profile data directory so the daemon can submit them. Plan/revise, implement/review, and resolve/resolve-review initially shared one `<id>.json` file. The Claude launcher treated the first readable JSON as the review result, so an implement report with no verdict could be stored as a review and Accept/Fix never appeared. Separately, a queued leaf that died or could not be handed to a worker stayed queued and could not be restarted.

## Decision

- Result path is per item id and role: `results/<id>.<role>.json` (`result_path` in `src/claim.rs`). Before prompting a worker, Keel removes only that role's previous result file (`reset_result`); stale files from other roles or earlier steps cannot satisfy the new prompt.
- A review result without a verdict is rejected rather than stored. Each role submits only to its own result file; role recovery reads the role-specific path.
- A queued leaf that dies, exits without a commit, or cannot be handed to a worker stays queued with its reason on the card/log. `keel retry JOB` starts it again, including a clean failure; `keel reject` starts from review. A dirty tree blocks until `keel retry`; a lease-cap miss is not recorded as a failure and is retried when a slot frees.
- Retry requires either a dirty tree or a recorded clean failure (`has_clean_failure`); ordinary ready jobs are not retried into a different state. Events record the retry and reason.

## Consequences

- One role can never consume another role's result file; stale result reuse is prevented by deletion before each prompt.
- Review outcomes are explicit, so missing verdicts surface as failures instead of silent accept/fix disappearance.
- Retry is deliberate and auditable rather than an automatic loop; clean failures remain actionable from the card and CLI.
- Result file paths are a stable contract for adapters and recovery code.

## References

- Commit: `c5a80c9` (PR #12, isolate role results and retry a clean failure); related review/claim fixes in PR #39 and PR #82.
- Code: `src/claim.rs` (`result_path`, `reset_result`), `src/state.rs` (`retry_job`, `has_clean_failure`), `src/adapters/claude.rs`, `src/adapters/grok.rs`, `src/daemon/mod.rs` (result submission/recovery), `docs/usage.md`.
- Related: ADR 0003, ADR 0006.

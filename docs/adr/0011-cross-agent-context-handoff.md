# ADR 0011: Cross-agent context handoff

- Status: Accepted
- Date: 2026-12-15
- Scope: external planners (e.g. agy), implement/review prompts, plan sections

## Context

A planner can be an external session rather than Keel's card worker. Without a
handoff, the implementer starts a new session and sees only the plan HTML and
job acceptance; the item body and the planner's analysis can be lost. The
external-claim path is supported, but ergonomics and context were incomplete.

## Decision

- `keel claim` prints the id, claim token, and prompt path, so an external
  worker does not have to reconstruct the prompt location.
- Plan schemas advertise the optional `sections` array; the plan page renders
  it so implementers and reviewers read the planner's analysis.
- Implement and review prompts include the original intake body, fenced as
  untrusted context, so external plans do not lose the source description.
  Empty bodies are skipped.
- The daemon `mcp` surface and prompts do not assume a particular planner;
  the plan HTML and job acceptance remain the contract between agents.

## Consequences

- Prompt size grows by the fenced body, capped by the existing prompt limit.
- The body is untrusted text in implement/review prompts, fenced; it is not a
  new instruction channel.
- Sections are stored raw in `plan_json` and rendered; validation does not
  reject unknown plan keys, so additional sections survive.
- The native `agy` adapter is still not implemented; external planning uses
  `keel claim`/`keel submit` (or MCP claim/submit) and reuses the card worker
  for implementation.

## References

- Commit: `1c6057d` (PR #47, merged as `fbad277`).
- Code: `src/claim.rs` (`push_intake_context`, `push_schema`, prompt building),
  `src/cli.rs` (`claim_cmd`), `docs/usage.md`.
- Tests: `claim::tests` prompt assertions.

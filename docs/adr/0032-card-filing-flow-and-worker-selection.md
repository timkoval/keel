# ADR 0032: Card filing flow and per-action worker selection

- Status: Accepted
- Date: 2026-12-30
- Scope: board inbox filing, card worker choice, per-action adapters

## Context

A board card starts as a plain description, but planning needs a repo and branch. Filing originally always used Claude, while card workers and `--adapter` selection had already introduced Grok and per-source adapters. A card could also need an action-specific worker without changing its worker for every other step.

## Decision

- A board card created without a repo starts with `filed = 0` (unfiled, inbox). One filing run at a time takes the oldest unfiled board card (`filed = 2` while running), asks the card's worker with the `board-file` skill to fill `{title, kind, repo, branch, note}`, and stores the result. A code card needs a valid repo and branch; an ops card needs no repo. A card with no repo match stays in the inbox with the reason from the filing run; a second failure gives up and leaves the card unfiled with its summary.
- `take_board_file` recovers a `filed = 2` card left by a dead run by resetting it to `filed = 0`. A card becomes eligible for planning only when `filed = 1`; `keel plan`/TUI `S`/chat proposal requires that state and an unclaimed inbox card (ADR 0026).
- Card worker resolution: `--adapter` flag; else the matching `[intake.<name>] adapter` block (even when disabled); else `default_adapter`; else Grok. The chosen worker is stored on the card. `[adapters]` overrides one action for a card without changing its worker; allowed keys are `file`, `plan`, `revise`, `implement`, `review`, `resolve`, `resolve_review`, `prepare`, and `apply`, each `grok` or `claude`. `--adapter fake` is a CLI test child only, not a stored model worker.
- A duplicate source/external id returns the existing item and leaves its adapter unchanged; `--adapter` chooses the worker when an item is created. Claude filing uses the same Herdr/session path as other Claude work; Grok filing uses the one-shot worker path.

## Consequences

- Filing and planning are separate phases: a plain inbox note becomes a filed card before any plan starts, and a filing failure is visible and does not spin forever.
- A card keeps one worker across its lifecycle unless configuration explicitly overrides an action, so adapter choice is inspectable per card.
- Adding a worker means adding its adapter implementation, config validation, card mapping, and daemon launch path; the filing and action-adapter seams remain unchanged.
- Per-action overrides affect only the named action; they do not rewrite the card worker or other roles.

## References

- Commits/PRs: `620b17f` (PR #15, intake/config adapter), `78d27fc` (PR #24, file plain description before planning), `68de79c` (PR #25, file with card worker), `f2c7081` (PR #26, plan can start).
- Code: `src/intake.rs` (`file_one_board_item`, `run_board_file`), `src/state.rs` (`take_board_file`, `apply_board_file`, `note_board_file_failure`), `src/config.rs` (`item_adapter`, `action_adapter`, `[adapters]` parsing), `src/daemon/mod.rs` (`spawn_board_file`, `try_start_auto`), `docs/usage.md`.
- Related: ADR 0003, ADR 0005, ADR 0026.

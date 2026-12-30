# ADR 0027: Timed intake checkpoints and session lifecycle

- Status: Accepted (complements ADR 0005)
- Date: 2026-12-30
- Scope: timed intake runs, checkpoint cursor, timeout, session close, checkpoint precedence

## Context

ADR 0005 introduced `[intake.<name>]` blocks and skill files, but long-running intake agents could end a turn without writing a result or stay registered as `done`/`idle`, blocking every later interval. A failed run also left the old cursor, so the next run reread the same backlog. The intake contract needed an explicit checkpoint and lifecycle.

## Decision

- Each enabled intake source runs a skill in a named Herdr session on its interval (minimum 60 seconds). A source has `timeout` (minimum 60 seconds; default 45 minutes). When a run exceeds the timeout or ends its turn without a usable result, Keel closes the session and retains the checkpoint cursor.
- The prompt names a checkpoint file `results/intake-<name>.checkpoint.json`; the skill overwrites it with `{"cursor":"..."}` as it pages through input. The daemon reads a result first, then the checkpoint; the first usable cursor wins, a broken result falls through to the checkpoint, and a missing cursor leaves the stored cursor unchanged. A checkpoint or result left by a daemon restart is read before files are cleared.
- After a result is read, Keel closes the intake session. A session left `done` or `idle` is closed before the next run; a session still working blocks the next interval. The prompt requires foreground commands so a finished turn is the run boundary, and older skills without a `done` field still finish on a plain result.
- A result records the cursor in the intake source state and clears temporary result/checkpoint files. A missing cursor keeps the previously stored cursor.

## Consequences

- Failed or timed-out runs advance progress without marking the whole backlog read when the skill wrote a checkpoint.
- Intake sessions do not pile up in Herdr or block later intervals after finishing.
- Cursor precedence is deterministic and testable; corrupt or partial files fail safely to the previous cursor.
- Intake runs remain skill-agnostic: Keel owns timing, cursor state, and session lifecycle; the skill owns source-specific paging.

## References

- Commits/PRs: `fde4ea9` (PR #17, close finished intake session), `c10aeb7` (PR #42, checkpoint cursor and timeout), plus timed intake baseline in `9c44919`/`ffe4a0f`/`620b17f` (PR #13/#14/#15, ADR 0005).
- Code: `src/intake.rs` (`tick`, `build_prompt`, `keep_progress`, checkpoint paths), `src/config.rs` (`IntakeSource`, `parse_intake_timeout`), `src/claim.rs` (intake prompt), `src/daemon/mod.rs` (intake scheduling), `plugin/skills/teams-intake/SKILL.md`.
- Related: ADR 0005, ADR 0013.

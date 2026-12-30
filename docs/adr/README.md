# Keel Architecture Decision Records

The original design specification lives outside this repository at
`~/agent-artifacts/shared/plans/keel.md`. It describes the initial v1 intent
and predates many merged changes. These ADRs record the decisions that explain
the current tree and call out where the specification and implementation have
diverged.

Status values:

- **Accepted** — in the current tree.
- **Proposed** — designed but not implemented.
- **Superseded** — replaced by a later ADR.

## Index

| ADR | Decision | Status |
|---|---|---|
| [0001](0001-one-daemon-single-writer.md) | One daemon, one SQLite writer, one wire protocol | Accepted |
| [0002](0002-sync-threads-not-tokio.md) | Standard threads and blocking I/O instead of Tokio | Accepted |
| [0003](0003-claude-through-herdr.md) | Claude runs through Herdr; Grok runs over private ACP | Accepted |
| [0004](0004-auto-merge-and-draft-pr.md) | Automatic local merge and draft pull request | Accepted |
| [0005](0005-ops-items-and-dry-run-gates.md) | Ops items with prepare/apply dry-run gates | Accepted |
| [0006](0006-nested-jobs-and-job-kinds.md) | Depth-2 jobs, containers, and job kinds | Accepted |
| [0007](0007-tcp-board-forms.md) | Same-origin board POST forms on the document port | Accepted |
| [0008](0008-tui-as-action-client.md) | TUI is the action client, not a read-only list | Accepted |
| [0009](0009-calendar-personal-entries.md) | Calendar entries are separate from Keel items | Accepted |
| [0010](0010-target-branches-from-fetched-origin.md) | New target branches start from fetched origin | Accepted |
| [0011](0011-cross-agent-context-handoff.md) | External planners get explicit context handoff | Accepted |
| [0012](0012-draft-pr-skill-and-tui-search.md) | Draft PR skills, TUI search, cherry-pick integrate | Accepted |
| [0013](0013-manual-step-questions-in-ops.md) | Prepare/apply ask for human-only steps | Accepted |
| [0014](0014-orchestrator-chat.md) | Embedded orchestrator chat in the TUI | Accepted |
| [0015](0015-postcard-only-unix-socket.md) | Unix socket speaks postcard only | Accepted |

## Specification drift

As of 2026-12-30, the tree includes projects, plan actions, hosted artifacts, and remote wire v8. The original spec is still useful for
v1 intent, but these areas no longer match the tree:

| Area | Specification | Current tree | ADR |
|---|---|---|---|
| Runtime | Multi-thread Tokio runtime (`Process model`, line 129) | Standard threads, blocking `tungstenite`, Herdr polling; Tokio was never added | 0002 |
| Claude adapter | Direct `claude` exec, no Herdr (`Worker adapters`, line 595) | Herdr panes, resume, `AskUserQuestion` hook, result files | 0003 |
| Claude modes | `plan` for plan/revise/review (`Worker adapters`, line 603) | `auto` for all roles; implement can override `plan`/`auto`/`acceptEdits` | 0003 |
| Merge | Human `keel merge`, no push, no remote update (`Goals`, `Illegal transitions`) | Daemon auto-merges when the checkout is ready; pushes the feature branch and opens a draft PR | 0004 |
| Integrate branch | `git merge --no-ff` each leaf (`Jobs, depth, worktrees, merge`) | Cherry-picks leaf commits onto `keel/<item>/integrate`; no merge commit | 0004, 0012 |
| Nesting | Slice 1 rejects non-empty `subjobs`; depth 2 later | Depth-2 jobs enabled; containers and leaves inserted at approve | 0006 |
| Job kinds | Code leaf only | `code`, `findings`, `manual`; manual jobs wait in `awaiting_accept` | 0006 |
| Ops items | Not described | `kind=ops`, prepare/apply, ready/applied gates, `preparing`/`awaiting_approval`/`applying`/`done`, timed intake skills | 0005 |
| Document port | TCP `:7431` is GET-only, no mutating routes (`Process model`) | Same-origin board POST forms for inbox, note, approve, apply, reject, message, answer, drop, repo, resolve-pr, job accept/fix/return, send/discard | 0007 |
| Teams | Not described | Message drafts, outbox files, stuck detection, reply targets | 0007 |
| Calendar | Not described | Schema 15, added at wire v3; personal entries, links to Keel cards, TUI view, CLI | 0009 |
| TUI | Basic list over the socket (PR 13) | Board/calendar action client: confirmations, questions, permits, search, replay, session recovery | 0008 |
| MCP | Eight worker/intake tools, no human verbs | Worker mode keeps those eight tools; orchestrator mode adds read-only board/card/review tools, opt-in calendar reads, and TUI-confirmed write proposals | 0007, 0014 |
| Socket surface | CLI-only routes check `x-keel-surface: cli` | Admin frames carry `surface` (`cli`, `mcp`, `internal`); most routes guard on CLI; `note`, `message`, `answer`, `ask`, and `submit` remain socket-only exceptions | 0007, 0015 |
| Config | `bind`, lease, adapter paths, Claude allow list | Adds `work_root`, `adapters`, `[intake.*]`, `project`, `[notify.teams]`, `pr_skill`/`[pr_skills]`, and `[orchestrator]` (`adapter`, `calendar_read`, `skills`) | 0005, 0012, 0014 |
| Schema/wire | Slice-1 schema | 18 migrations; wire `VERSION = 8` (remote TUI, admin parity, postcard firmware chunks); `keel --version` reports version/SHA/wire/schema | 0001, 0015, 0019 |
| Grok session | Per-run adapter session | One Grok session id per card, resumed across roles until merge | 0003 |
| Worktrees | Under `$XDG_DATA_HOME/keel/worktrees` | Configurable `work_root`; integrate and pull-request worktree slots | 0004, 0008 |
| Question hook | Grok user questions and permits | Also Claude `AskUserQuestion` via `src/ask.rs`; item/job question storage and TUI answers | 0003, 0008 |
| Manual steps | Not described | Prepare/apply prompts ask through the question tool instead of returning `ready: false`/`applied: false` | 0013 |
| Orchestrator | Not in spec | `View::Chat` with read-only tools, TUI-confirmed write proposals, Grok backend, persisted transcripts/sessions, skills, and opt-in calendar reads; voice remains a follow-up | 0014 |

## Adding an ADR

1. Pick the next number.
2. Use the structure: title, status, date, context, decision, consequences,
   references.
3. Cite the commit, PR, or code path where the decision is visible.
4. Link the ADR from the index.

| [0016](0016-remote-postcard-tcp-and-ota.md) | Remote postcard TCP and phone OTA | Accepted |

| [0017](0017-keel-hosted-artifacts.md) | Keel-hosted artifacts | Accepted |

| [0018](0018-projects.md) | Projects as owned product areas | Accepted |
| [0019](0019-wire-v8-remote-tui-and-postcard-firmware.md) | Wire v8 remote TUI and postcard firmware transfer | Accepted |

| [0020](0020-multi-mcu-flasher-and-serial-monitor.md) | Built-in multi-MCU flasher and serial monitor | Accepted |

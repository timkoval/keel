# Keel

Keel is the local pipeline from an inbox item to a local merge. This crate is the SQLite schema (`user_version` 18, wire v8), the item and job transitions, and the local daemon.

`keel serve` listens on a Unix socket and on `127.0.0.1` for GET document routes. `keel add` is the intake path. `keel inbox`, `keel list`, `keel show`, `keel url`, `keel open`, `keel status`, `keel doctor`, `keel mcp`, and `keel tui` talk to the socket. `keel restore [--from PATH] --yes` is the offline exception: it opens the database file directly while the daemon is stopped. `keel --version` reports the build, wire, and schema versions. `keel tui` also supports remote wire mode (`--wire`, `--token-file`) against an authenticated `keel serve`, plus built-in Flash and Serial Monitor views. `keel mcp` is a stdio proxy and has no merge tool. `keel mcp --mode orchestrator` exposes read-only card and board tools plus confirmed write proposals for the TUI chat view.

Usage: [docs/usage.md](docs/usage.md)

Original design (historical): `~/agent-artifacts/shared/plans/keel.md`

Decisions: [docs/adr/README.md](docs/adr/README.md)

The original design is the v1 intent and is kept as a historical record. It is not a live contract; `docs/adr/` records current behavior and the areas where the implementation has moved past it. This repository does not carry a second copy of the original design.

## Build

The toolchain is `devenv`, pinned by `rust-toolchain.toml` (Rust 1.91.1, with `rustfmt` and `clippy`). From this directory:

```
devenv shell -- cargo test
devenv shell -- cargo install --path . --locked --root ~/.local
```

`devenv.lock` pins the Nix inputs. After changing `devenv.yaml`, run `devenv update`.

## Ports

TCP `127.0.0.1:7431` serves the documents. `keel artifact` stores versioned artifact bundles under `<data_dir>/artifacts` and serves them at `/artifacts/` (also on the dedicated GET/HEAD listener `127.0.0.1:7433` when enabled). The card page is details, then the plan, then jobs, then the thread and the comment box. Drop asks for the word `drop`, or `drop force` while an agent is holding the card. The board is one list. A card that needs a person comes first, with its exact state and one stop word: inbox, plan, build, merge, or done. Finished and dropped cards sit at the bottom. A manifest and an icon let a phone keep the board on the home screen. There is no service worker. The top of the board takes one description. A short run with the card's worker fills the repo and branch, then planning starts. A card with no matching repo stays in the inbox. The board page can approve a plan. A comment during plan review starts a Grok revise. The card keeps one Grok session and resumes it until merge. A job runs as a subagent of that session, one Grok process at a time. Approve starts each implement leaf with Grok, and `keel reject` starts that leaf again. A submitted implement starts a Grok review. A comments verdict sends that leaf back to the implementer. An approve verdict with no residual risk stays on the board. The plan approve button stays visible. The job's review link and fix button sit under the card's disclosure. An approve or accept button stays outside it. A residual risk or a finding sends that leaf back to the implementer. Fix does the same when you press it. When every leaf is accepted, the daemon merges one item at a time per repo. A checkout that is already that branch, with no tracked edits, is merged in place. Any other checkout is left alone, and the merge lands in a worktree of the target branch. A merged card's clean pull request worktree detaches from the branch (the directory stays), and a merge still blocked because the branch is checked out elsewhere says so on the board. A conflict stays off that checkout: Grok resolves it in the integrate worktree, a different worker reviews the resolution, and a clean review continues the merge. The fixer starts at most three times. A finding sends the resolution back. After that local merge the board says `merged`: the job branches are on the feature branch from `keel add`, and `main` has not moved. The daemon then pushes that feature branch and opens a pull request into `main`. It does not merge that pull request, and it does not push a branch named `main`. An item is `code` unless `--kind ops`. An ops plan names the tools and creates no jobs. Approving it starts a prepare run that only shows the change, then the board waits at `awaiting_approval`. Approve applies it when the dry run says `ready`. A dry run that is not ready shows the reason and only reject. An apply result with `applied` false returns to that column with the reason instead of `done`. `keel reopen ID` brings a done ops item back to `preparing`. A prepare or apply result can also return a durable `needs` step; the card shows the command and retry (`R`, `keel retry-needs ID`, or the board form) resumes that role without a note. A config block `[intake.<name>]` starts a Claude triage skill on an interval. The skill is a markdown file: `~/.config/keel/skills/<name>/SKILL.md` replaces the copy that ships with Keel. Machine paths stay in that copy. The skill files items with `keel add` and does not name a worker. `work_root` moves new `worktrees/` and `scratch/` directories out of the data directory. An existing worktree stays where git recorded it. The database, logs, and results stay in the data directory. `adapter` on that block, or `default_adapter` in the same file, chooses `grok` or `claude` when `--adapter` is omitted. The flag wins, then the source block (even when that block is disabled), then `default_adapter`, otherwise Grok. When a Teams reply target was stored at intake, a plan, a revision, or an apply can leave several drafts, and a code item drafts a note with the pull request link. A person sends each draft from the card. `[notify.teams]` names that directory (`outbox = "~/TeamsOutbox"`) and stays off until `enabled = true`. A file still there after `stuck_after` (default `3m`) is marked stuck. Keel does not call Teams. Every other mutation stays on the Unix socket. Keel does not own `grokback-bridge` on 7429 or `grok agent serve` on 2419.

A Tailscale Serve of 7431 must not be pointed at the Unix socket, and it must not be a Funnel. This repository does not install that rule.

## User unit

`systemd/keel.service` runs `keel serve` with no arguments, which is the default profile (`default`, unless `~/.config/keel/config.toml` sets `profile`). It is a user unit. It is not part of `grokback.target`. Checking out this repository does not install or enable it.

`keel` must be on the `systemd --user` PATH (the unit calls `/usr/bin/env keel serve`; it does not hard-code a binary path). The unit is Linux-only. On macOS, run `keel serve` yourself. To install the unit:

```
mkdir -p ~/.config/systemd/user
ln -s /path/to/keel/systemd/keel.service ~/.config/systemd/user/keel.service
systemctl --user daemon-reload
systemctl --user enable --now keel.service
```

Stop it with `systemctl --user stop keel.service`.

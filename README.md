# Keel

```text
       /\
      /  \
    _/____\_
   \________/
   ~~~╲──╱~~~
       ╲╱
```

**Keel is a local inbox-to-merge pipeline for coding agents.** A short description becomes a planned, implemented, reviewed, locally merged feature branch and a draft pull request, with a person kept at the approval and merge gates.

One daemon owns the state. CLI, TUI, MCP clients, the browser board, and the Android companion all talk to it.

[Usage guide](docs/usage.md) · [Architecture decisions](docs/adr/README.md) · [Wire protocol](keel-wire/) · [Original design (historical)](~/agent-artifacts/shared/plans/keel.md)

## What it does

- **Inbox to merge**: file cards from the CLI, TUI, browser, MCP, or a timed intake skill; a worker fills the repo and branch; agents plan, implement, and review in isolated worktrees; Keel merges accepted work into the feature branch.
- **Draft PR, human merge**: after a local merge Keel pushes the feature branch and opens a draft pull request. It tracks GitHub's PR state (`pr_open`, `remote_merged`, `pr_closed`), can resolve a PR conflict, and leaves merging the PR to a person.
- **Review gates**: plan review, per-job review, findings/manual jobs, explicit permits, questions, retries, conflict fixer budgets, and durable human steps.
- **Ops without surprises**: ops items run prepare/apply dry runs, enforce tool limits, refuse drifted state, verify applied changes, and optionally auto-approve listed environments while keeping one human dry-run approval.
- **A real terminal workspace**: `keel tui` opens on a Home screen with the logo, live queue counts and needs-you cards, then switches to Board, Projects, Calendar, Orchestrator chat, Flash, and Serial Monitor. It works locally over the Unix socket or remotely over the authenticated wire endpoint.
- **Firmware and serial**: built-in multi-MCU flasher (ESP8266 profile) over wire v8 with SHA-verified chunk transfer, esptool v4/v5 commands, dry-run, safety validation, and a minicom-style serial monitor.
- **Projects, calendar, artifacts, chat**: owned project areas, personal calendar entries linked to cards, versioned hosted artifacts, and an orchestrator chat that proposes actions confirmed in the TUI.
- **Phone companion**: the sibling `keel-android` repository builds the Android app (`dev.keel.app`) with pairing, board access, and in-app OTA updates served by `keel serve`.

## Quick start

Prerequisites:

- Nix with [devenv](https://devenv.sh/) (the repo pins Rust 1.91.1 in `rust-toolchain.toml` and Nix inputs in `devenv.lock`)
- `git`; `gh` for GitHub PR workflows
- A supported worker on `PATH`: Claude through Herdr or Grok
- Optional: `esptool` for firmware flashing (included in the devenv shell), serial port access in `dialout`

Build, test, and install:

```bash
devenv shell -- cargo test --workspace --locked -- --test-threads=1
devenv shell -- cargo install --path . --locked --root ~/.local
keel --version
```

Start the daemon and use it:

```bash
keel serve                 # or run the user service below
keel status
keel add "Add the thing"   # prints id + card URL; filing/planning starts for board cards
keel url --board           # http://127.0.0.1:7431/board
keel tui                   # local TUI; opens on Home
```

Most commands auto-start `keel serve` when the Unix socket is missing. `keel restore` is the offline exception: stop the daemon first.

## How a card moves

```text
inbox → filing/planning → plan review → implementing → review → awaiting merge
      → merged on the feature branch → draft PR on GitHub → human merges PR
```

- **File**: `keel add` creates an inbox card. A board card without a repo gets a filing run; a short run fills repo/branch and then planning starts. No matching repo leaves the card in the inbox with a reason.
- **Plan and approve**: a worker produces a plan; a person approves it. Plans may contain one level of nested jobs; leaf kinds are `code`, `findings`, and `manual`.
- **Implement and review**: ready leaves run in their own worktrees from the approved base. Submitted work goes to review; review findings or a residual risk send it back; fixes are capped at three passes per conflict.
- **Merge locally**: accepted leaves merge into the feature branch one item at a time per repo. A conflict is resolved in its own worktree and reviewed. The card reaches `merged` once the feature branch has the work; `main` has not moved.
- **Publish PR**: the daemon pushes the feature branch and opens a draft PR. The GitHub pull request itself is merged by a person.

Exact states, queues, review forms, and edge behavior are documented in [docs/usage.md](docs/usage.md).

## The TUI

`keel tui` opens on **Home** with the Keel logo, connection/profile and version, live queue counts, the mode launcher, and the top `needs you` cards.

| From Home | Action |
|---|---|
| `j`/`k`, arrows | Move in the focused pane |
| `Enter` | Open the selected mode or attention card |
| `1`–`6` | Jump to Board, Projects, Calendar, Orchestrator chat, Flash, Serial |
| `Tab`, `h`/`l` | Switch between modes and needs-you panes |
| `b` / `n` | Open Board with all / needs-you filter |
| `i` | File a card |
| `M` | Modes menu (`1`–`7`, `0` also opens Home) |
| `H` | Return Home from Board, Calendar, Chat, Flash, or Serial |
| `*` | Toggle seasonal visuals for this session |
| `?` | Help; `q` quits |

Board/card view keeps the list on the left and the focused card on the right. `f` cycles all / needs you / plan review / feedback; Enter or `o` opens a card; `v` opens the calendar; `g` opens orchestrator chat (`V` returns); `W` waives an open note; `F` on a card fixes a job; `S` starts planning an inbox card. Full controls are in `docs/usage.md` and `?` help.

**Remote TUI** (for example from a laptop over Tailscale):

```bash
keel tui --wire tls://HOST:7432 --token-file ~/.local/share/keel/default/remote.token
keel tui --local   # force the local Unix socket
```

Token precedence is CLI flags > environment (`KEEL_REMOTE_WIRE`, `KEEL_CLIENT_TOKEN`/`KEEL_REMOTE_TOKEN`, `KEEL_REMOTE_TOKEN_FILE`) > `[client]` config > local Unix socket. Board actions and Flash run over wire v8; Chat stays local-only in remote mode. The RPC worker keeps the connection alive while idle and reconnects after errors.

**Seasonal visuals**: between December 1 and January 7 the TUI adds a dim winter layer — snow, a snowman/tree in empty states, a Home winter grove, and a header garland. Configure with `[tui] seasonal = "auto" | "on" | "off"`, `seasonal_motion`, or `KEEL_SEASONAL`; `NO_COLOR` and `TERM=dumb` are respected.

## Web, phone, and integrations

- **Browser board and documents**: `http://127.0.0.1:7431/board`, `/queue/plan-review`, `/queue/feedback`, `/health`; item cards are printed by `keel url ID`. The document port is GET-only except same-origin board forms.
- **Hosted artifacts**: `keel artifact` stores versioned HTML/JS bundles, PDFs, images, Markdown, and other files under `<data_dir>/artifacts`; served at `/artifacts/`, with an optional dedicated GET/HEAD listener (`127.0.0.1:7433` when enabled).
- **Android companion**: `keel pair` prints a QR code and JSON for the sibling `keel-android` app; `keel pair --rotate` rotates the token. APK OTA is served by `keel serve` (see `docs/usage.md`).
- **Teams drafts**: `[notify.teams]` enables file-based drafts in an outbox directory; a person sends or discards each draft from the card. Keel does not call Teams.
- **MCP**: `keel mcp` is a stdio proxy for worker/intake tools (no approve/merge/drop). `keel mcp --mode orchestrator` gives the TUI chat read-only board/card/review/artifact/calendar tools plus `propose_*` writes that the TUI confirms.

## Configuration

Config lives at `~/.config/keel/config.toml` (one daemon and database per profile). Common sections:

| Section / key | Purpose |
|---|---|
| `profile`, `port`, `work_root`, `project` | Profile selection, document port, worktree/scratch parent, default card project |
| `default_adapter`, `[adapters]` | Worker selection (`grok`/`claude`) and per-action overrides (`file`, `plan`, `implement`, `review`, `resolve`, `prepare`, `apply`, …) |
| `[intake.<name>]` | Timed skill runs, interval, skill name, worker, timeout, optional auto-plan |
| `[orchestrator]` | Chat adapter/model, skills, calendar reads, optional bridge |
| `[remote]`, `[client]` | Authenticated remote wire endpoint and client TLS/token/serial defaults |
| `[tui]` | `start = "home" | "board"`, `seasonal = "auto" | "on" | "off"`, `seasonal_motion` |
| `[firmware]`, `[firmware.<target>]` | Firmware target profile, app image, SDK directory, default layout |
| `[ops]` | `one_click_envs` for listed ops environments |
| `[notify.teams]` | File outbox path, `enabled`, `stuck_after` |
| `[artifacts]` | Hosted artifact enablement, directory, listener, limits |

Example:

```toml
profile = "default"
project = "my-project"

[tui]
start = "home"
seasonal = "auto"
seasonal_motion = true

[client]
wire = "tls://HOST:7432"
token_file = "~/.local/share/keel/default/remote.token"
serial_port = "/dev/ttyUSB0"
baud = 460800
monitor_baud = 115200
esptool = "esptool"
reopen_monitor = true

[firmware]
default_target = "esp8266"

[firmware.esp8266]
profile = "esp8266"
app = "~/path/to/app.bin"
sdk_dir = "~/path/to/esp8266-sdk"
default_layout = "app"
```

Configuration precedence, environment variables, and every key are documented in [docs/usage.md](docs/usage.md).

## Ports and services

| Port | Service |
|---|---|
| Unix socket | Primary CLI/TUI/MCP/admin transport (postcard wire v8) |
| `127.0.0.1:7431` | Loopback document/board HTTP port (GET + same-origin board forms) |
| `127.0.0.1:7432` | Optional authenticated remote wire TCP endpoint (typically published through Tailscale Serve as `tls://HOST:7432`) |
| `127.0.0.1:7433` | Optional dedicated GET/HEAD listener for hosted artifacts |

A Tailscale Serve of 7431 must not point at the Unix socket and must never be a Funnel. Keel does not own or manage `grokback-bridge` on 7429 or `grok agent serve` on 2419.

## Operations and safety

- **Single writer**: `keel serve` is the only live SQLite writer (`user_version` 18). CLI, TUI, MCP, and board clients go through the daemon; `keel restore` is the explicit offline exception.
- **Daily backup and restore**: Keel writes `keel.db.bak` beside the database at most once a day via a temp file + fsync + atomic rename. `keel restore [--from PATH] --yes` requires the daemon stopped and the lock free, stages the source with WAL/SHM sidecars, runs `quick_check`, checks schema compatibility, migrates an older schema in the stage, saves the previous DB as `keel.db.pre-restore-<timestamp>*`, and rolls back on failure. Generated docs and hosted artifacts stay outside SQLite restore; run `keel doctor` afterward.
- **Version identity**: `keel --version` is config-free and reports package version, Git SHA (when built from a checkout), wire version, and schema version.
- **PATH**: `keel` must be on the `systemd --user` PATH; the unit calls `/usr/bin/env keel serve`.

### User service (Linux)

`systemd/keel.service` runs `keel serve` with the default profile. It is a user unit, is not part of `grokback.target`, and checking out the repo does not install it. On macOS, run `keel serve` yourself.

```bash
mkdir -p ~/.config/systemd/user
ln -s /path/to/keel/systemd/keel.service ~/.config/systemd/user/keel.service
systemctl --user daemon-reload
systemctl --user enable --now keel.service
```

Stop it with `systemctl --user stop keel.service`.

## Repository layout

| Path | Contents |
|---|---|
| `src/` | Daemon, CLI, MCP, state machine, adapters, projects, artifacts, remote auth, firmware, serial |
| `src/tui/` | Home screen, seasonal layer, board/card, calendar, orchestrator chat, Flash, Serial |
| `keel-wire/` | Append-only postcard wire protocol (v8), types/codec, golden vectors |
| `migrations/` | SQLite schema migrations (18 current) |
| `docs/usage.md` | Complete operator and workflow guide |
| `docs/adr/` | Architecture decision records, spec-drift map, historical decisions |
| `plugin/skills/` | Bundled skills such as `board-file` and `teams-intake` |
| `design/` | Browser board/card templates, tokens, keep-place script |
| `systemd/` | User service unit |
| `devenv.nix`, `rust-toolchain.toml`, `.github/workflows/ci.yml` | Pinned build/test environment and CI gate |
| `tests/` | Integration tests (CLI/socket behavior) |

The original design specification at `~/agent-artifacts/shared/plans/keel.md` is the v1 intent. It is kept as a historical record; current behavior is described by [docs/usage.md](docs/usage.md) and the [ADRs](docs/adr/README.md), which also list where the implementation has moved past the original design.

## Development

```bash
devenv shell -- cargo test --workspace --locked -- --test-threads=1
devenv shell -- cargo clippy --workspace --all-targets --locked
```

- CI runs the locked workspace test suite on Rust 1.91.1.
- Wire changes are append-only in `keel-wire`, bump `VERSION` when needed, update golden vectors, and require matching `keel-android` codec/vector updates before the phone app talks to the new daemon.
- Record durable design decisions as ADRs in `docs/adr/` and update the index.
- TUI tests use `TestBackend` and keep time/seasonal behavior deterministic; `devenv.nix` includes `esptool` and the toolchain.

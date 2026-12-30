# Using Keel

Keel is the local queue from an inbox item to a merge on this machine. You add an item, an agent writes a plan, you review it, agents implement and review the jobs, and Keel merges those jobs into the feature branch from `keel add`. The board state `merged` means that feature branch, not `main`. The daemon then pushes the feature branch and opens a draft pull request into `main`. You merge that pull request. Keel does not.

The daemon starts with `keel serve`, and a command such as `keel status` starts it when the socket is missing. On this machine it is already running as the user service `keel.service`.

Commands talk to the Unix socket. The `keel restore` command is the one offline exception: it opens the database file directly while `keel.service` is stopped. The pages are the board, the queues, and each item's card and plan. Those pages are read-only except the forms on the board and the card.

## See the queue

```
keel --version
keel status
keel inbox
keel list
keel list --state awaiting_plan_review
keel show ID
keel url --board
keel open --board
```

`keel url --board` prints the board on this host, `http://127.0.0.1:7431/board`. `keel --version` prints the package version, git SHA when built from a checkout, wire version, and schema version. `keel url ID` and `keel open ID` are the item card. A tailnet device cannot open `127.0.0.1`. Publishing the document port is a Tailscale Serve of that port. Serve forwards the whole port, so the only writes on it are the board's own forms (inbox, comment, approve, apply, reject, retry-needs, message, answer, drop, repo, resolve-pr, and job accept/fix/return).

`keel tui` opens on a **Home** page with the Keel logo, connection/profile and version info, live queue counts, the six modes, and the top `needs you` cards. The default startup page is Home; set `[tui] start = "board"` (or `KEEL_TUI_START=board`) to open the board directly. From Home, `j`/`k` or arrows move, `Enter` opens the selected mode or card, `1`–`6` jump to Board, Projects, Calendar, Orchestrator chat, Flash, or Serial, `Tab` switches between the modes and attention panes, `b`/`n` open the board with all/needs-you filters, `i` files a card, `r` refreshes, and `?` lists the keys. Press `H` from any normal mode to return Home; `M` opens the modes menu, where `7` or `0` also opens Home.

After leaving Home, the board list is on the left and the card is on the right. It uses the same socket as the other commands. It does not open the database, and it does not open a browser. The web board is still there.

The card has five sections: facts, plan, jobs, talk, and rest. Talk is the thread: comments to the agent, the agent's turns, and Teams messages. Rest is what is left after the plan: the original description, an ops note, and the diff. `?` lists the keys. A prompt appears at the bottom only while a key is asking for text. Ctrl-S sends that text.

| Key | Action |
|---|---|
| `j` / `k` or arrows | Move in the list, or scroll the card |
| `<` / `>` or Shift+Left / Shift+Right | Narrow or widen the list |
| Enter, `o`, or Tab | Open the card in the right pane |
| `f` | Cycle the list: all, needs you, plan review, feedback. Feedback also lists a card waiting for approval |
| `/` | Search titles. The list narrows as you type. Enter keeps the search, Esc clears it |
| `i` | File a card |
| `r` | Refresh, or reconnect when the daemon was unreachable |
| `a` | Approve the plan, or apply a ready dry-run. No SHA is typed |
| `x` | Reject a dry-run |
| `d` | Drop. The prompt shows the word |
| `n` | On the list, answer a permit. On the card, comment |
| `y` / `n` / `A` | Answer a waiting permit: once, deny, or always for this claim |
| `1`–`9` | Pick a numbered question |
| `c` | New Teams message, when the card has a recipient |
| `s` | Send the draft under the cursor |
| `D` | Discard the draft under the cursor. It asks first |
| `C` | Resolve a pull-request conflict. It asks first because it can push |
| `R` | Retry a card's waiting needs step. It asks first |
| `Ctrl-D` / `Ctrl-U` | Scroll down or up inside a tall card section |
| `PgUp` / `PgDn` | Page through a card section |
| `m`, then `y` or Enter | Merge locally. This key does not push. The daemon still opens the pull request |
| `M` | Open the modes menu: Board, Projects, Calendar, Orchestrator chat, Flash, Serial monitor, and Home. Use `j`/`k` or `1`–`7` (`0` also opens Home), then Enter; `Esc` closes the menu |
| `H` | Return to Home from Board, Calendar, Chat, Flash, or Serial in normal/line mode |
| `*` | Toggle seasonal visuals on or off for this TUI session (Home, Board, and Calendar normal mode) |
| `g` / `V` | Open Orchestrator chat from the board / return from chat to the board. The modes menu also lists chat |
| `P` | Shortcut for the next project scope; the Projects entry in the modes menu picks any project directly |
| `q` | Quit |

Esc leaves the card for the list, or cancels the prompt. `M` does not open the menu while you are typing, confirming, or sending raw bytes in Serial. A confirmation asks before it acts; `y` or Enter confirms, and any other key cancels. `?` opens help, where `j` and `k` scroll.

### Seasonal visuals

Between December 1 and January 7 the TUI paints a sparse, dim seasonal layer: a snowman in an empty board list or empty calendar agenda, a small evergreen tree in an unopened card pane, and light snow in trailing blank rows. On Home it adds a winter grove in the modes pane, a snowman in the trailing needs-you space, and a subtle garland along the header border. Chat, Flash, Serial, prompts, confirmations, modes/help popups, status bars, and Home content rows stay clean. `*` toggles the layer for the current session. Configure it in `~/.config/keel/config.toml`:

```toml
[tui]
start = "home"            # "home" | "board"
seasonal = "auto"         # "auto" (Dec 1–Jan 7) | "on" | "off"
seasonal_motion = true    # false keeps static snow
```

`KEEL_TUI_START=home|board` overrides `tui.start`. `KEEL_SEASONAL=auto|on|off` overrides `tui.seasonal`. `NO_COLOR` keeps the glyphs without decorative colors, and `TERM=dumb` disables seasonal rendering. Narrow terminals suppress the vignettes and reduce snow density. Home uses the same seasonal layer in its attention pane and stays clean in the header, popups, and prompts.

## Phone remote and OTA

The phone companion is a sibling repo (`keel-android`) and talks postcard over TCP.
Enable it opt-in in `~/.config/keel/config.toml`:

```toml
[remote]
enabled = true
wire_bind = "127.0.0.1:7432"
host_name = "desk"
pair_wire = "tls://desk.tailnet.ts.net:7432"
pair_ota = "https://desk.tailnet.ts.net:8445"
apk = "~/git-local/keel-android/app/build/outputs/apk/release"
```

Run `keel pair` to print a QR code and JSON payload for the phone (`--json` omits the QR, `--rotate` mints a new token file). The token lives in `<data_dir>/remote.token` (mode `0600`) unless `[remote] token` or `KEEL_REMOTE_TOKEN` is set. On the host, expose both ports through Tailscale Serve (never Funnel):

```bash
sudo tailscale serve --bg --tls-terminated-tcp=7432 tcp://127.0.0.1:7432
sudo tailscale serve --bg --https=8445 http://127.0.0.1:7431
```

The HTTP port also serves Bearer-authenticated `GET /v1/app/latest` and `GET /v1/app/apk` for in-app APK updates. Build the app from `~/git-local/keel-android` with `./gradlew :app:assembleDebug` (or `assembleRelease` with a persistent signing keystore), then point `[remote] apk` at the output directory; `keel serve` picks up a new APK by mtime without a restart. The phone checks versionCode, downloads with progress, verifies SHA-256, and prompts Android's package installer. Wire v8 handles the `TAG_AUTH` handshake and rejects admin frames on TCP.

## Remote TUI, firmware flashing, and serial monitor

`keel tui` can run on a laptop and talk to `keel serve` over the authenticated Tailscale TLS/TCP postcard endpoint (wire v8):

```bash
keel tui --wire tls://ai.tail6629e.ts.net:7432 --token-file ~/.local/share/keel/default/remote.token
keel tui --local   # force the local Unix socket
```

Precedence is CLI flags (`--wire`, `--token`, `--token-file`, `--local`) > environment (`KEEL_REMOTE_WIRE`, `KEEL_CLIENT_TOKEN`/`KEEL_REMOTE_TOKEN`, `KEEL_REMOTE_TOKEN_FILE`) > `[client]` config > local Unix socket. Remote TUI uses postcard wire v8 for board/card/review/actions and for firmware manifest/chunk transfer; `Chat` (`g`, or Orchestrator chat in the `M` modes menu) stays local-only. `pair_ota` remains for Android APK OTA, `[client]` has no `http` key, and firmware has no HTTP endpoint or `--http` flag. Wire v8 requires updating `keel-android` clients alongside the daemon/TUI.

Host firmware targets use stable build output paths (not `/tmp`):

```toml
[firmware]
default_target = "esp8266"

[firmware.esp8266]
profile = "esp8266"
app = "~/git-local/esp8266-rs/build/app.bin"
sdk_dir = "~/git-local/esp8266-nonos-sdk"
default_layout = "app"
```

`sdk_dir` may point at the SDK root (its `bin/` directory is searched too) or directly at the directory holding the SDK `.bin` files. The built-in `esp8266` profile has `app` (`0x1000`) and `full` (`0x0` boot, `0x1000` app, `0x3FC000` init data, `0x3FE000`/`0x3FF000` blank) layouts, protects `0x3F8000..0x3FA000` (config store) and `0x3FB000..0x3FC000` (RF calibration), and never exposes erase. `full` uses unique image IDs `blank-3fe000`/`blank-3ff000`. Profiles and tool adapters are built into Keel (`DeviceProfile`/`FlashTool` seam) so other MCUs can be added without changing wire v8.

Laptop config:

```toml
[client]
wire = "tls://ai.tail6629e.ts.net:7432"
token_file = "~/.local/share/keel/default/remote.token"
serial_port = "/dev/ttyUSB0"
baud = 460800
monitor_baud = 115200
esptool = "esptool"
reopen_monitor = true
```

`pkgs.esptool` is included in the Keel `devenv.nix` shell; on `prol` enter the Keel devenv (or install `esptool`) and ensure the user is in the `dialout` group. Discovery checks explicit override/`KEEL_ESPTOOL`, `esptool`, `esptool.py`, `python3 -m esptool`, then `nix shell nixpkgs#esptool -c esptool`.

Flash view (press `M`, then choose Flash or press `5`; card focus `F` stays fix-job):

- `t` target, `l` layout, `p` cycle port, `P` edit port, `b` baud, `d` dry-run, `o` reopen monitor, `r` refresh manifest
- `Enter`/`s` start (confirmation required for real flash; dry-run prints the exact esptool command), `c` cancel, `j`/`k`/PgUp/PgDn scroll, `M` modes, `Esc` back

Serial Monitor view (press `M`, then choose Serial monitor or press `6`):

- `v` text/raw/hex, `t` timestamps, `a` autoscroll, `Space` pause, `x` clear, `w` save timestamped log, `/` filter, `i` send line, `s` raw send (Esc returns to line), `e` EOL, `D`/`R` DTR/RTS, `!` reset pulse
- `o` connect/disconnect, `p` port, `b` baud, `M` modes, `Esc` back

Flash and Serial share an exclusive per-port lock: starting a real flash closes an open monitor and can reopen it after completion. `mtime+size` metadata and SHA-256 are cached on the daemon; the client verifies exact length and SHA-256 before invoking esptool.

## Hosted artifacts

Keel hosts versioned artifact bundles itself: HTML/JS bundles, PDFs, images, Markdown, CSV, and other files from a local directory or small inline text.

```toml
[artifacts]
enabled = true                         # default true
bind = "127.0.0.1:7433"                # optional dedicated GET/HEAD-only listener (omitted/"" disables it)
public_base = "https://ai.tail6629e.ts.net" # origin used for printed/public URLs
max_file_mb = 25
max_artifact_mb = 50
max_files = 500
```

`publish_root = ""` disables the legacy copy of generated card/plan/review HTML into `~/agent-artifacts/local/artifacts/keel/`.

```
keel artifact put SLUG PATH|- [--title T] [--entry FILE] [--item ID] [--sandbox strict|interactive] [--note TEXT]
keel artifact list [--item ID] [--json]
keel artifact show ID_OR_SLUG
keel artifact url ID_OR_SLUG [--rev N]
keel artifact open ID_OR_SLUG
keel artifact link ID_OR_SLUG ITEM_ID
keel artifact unlink ID_OR_SLUG ITEM_ID
keel artifact rm ID_OR_SLUG
keel artifact import DIR [--sandbox strict|interactive] [--skip NAME]... [--prefix P]
```

A directory becomes one bundle revision; a single file becomes a one-file artifact. `put` on an existing slug creates the next immutable revision; unchanged content is a no-op. Slugs are lowercase words joined by single hyphens; reserved slugs are `id`, `api`, `login`, `logout`, and `v`.

Routes: `/artifacts/` (index), `/artifacts/<slug>/` (entry file or directory listing), `/artifacts/<slug>/<path>`, `/artifacts/<slug>/v/<rev>/...` (immutable pinned revision), `/artifacts/id/<artifact_id>/...` (stable permalink), and `/api/artifacts` (JSON). The document port and the dedicated listener both serve GET/HEAD; the dedicated listener has no board routes and is intended to be mapped to `/artifacts` and `/api/artifacts` on the tailnet hostname while Neurogate keeps the root site:

```bash
sudo tailscale serve --bg --https=443 --set-path=/artifacts http://127.0.0.1:7433/artifacts
sudo tailscale serve --bg --https=443 --set-path=/api/artifacts http://127.0.0.1:7433/api/artifacts
```

On the board origin, interactive HTML receives a sandbox CSP without `allow-same-origin`; the dedicated origin is isolated from board POST forms. `strict` artifacts get `script-src 'none'`. Tailscale Serve strips the mounted path before forwarding, so the proxy targets include `/artifacts` and `/api/artifacts` as shown above. Files support HEAD, single byte ranges, ETag/304, `no-store` for mutable aliases, and immutable caching for `/v/<rev>/` paths. `keel doctor` checks artifact files against their manifests and reports stale staging or orphan directories.

Worker MCP tools `keel_artifact_put`, `keel_artifact_list`, and `keel_artifact_show` write/read artifacts; orchestrator MCP exposes read-only `keel_artifacts` and `keel_artifact_show`. Grokback's artifact bridge still reads the old `publish_root` tree until updated to call Keel.

## Calendar

`v` in `keel tui` switches between the board and the calendar. The calendar is local: personal entries live in their own tables and never enter the Keel item state machine. A Keel card appears only through an explicit link.

| Key | Action |
|---|---|
| `h` / `j` / `k` / `l` | Previous day, next week, previous week, next day |
| `[` / `]` | Previous or next month |
| `t` | Today |
| `Tab` | Switch between the month grid and the day agenda |
| `n` | New personal entry on the selected day |
| `e` | Edit the selected entry |
| `Space` | Toggle done on a personal task |
| `d` | Delete the selected entry. It asks first |
| `L` | Link a Keel card to the selected entry |
| `u` | Unlink the selected linked card |
| `Enter` | Open a linked Keel card, or edit a personal entry |
| `r` | Refresh the month |
| `v` | Back to the board |
| `?` | Calendar help |

The day agenda keeps **Personal**, **Releases**, and **Linked Keel cards** in separate groups. A linked card opens in the board/card view.

Entries are created and edited from the TUI, or from the CLI:

```
keel cal add --date 2026-12-18 --kind task "Dentist"
keel cal add --date 2026-12-18 --time 18:00 --kind release \
  --meta '{"version":"0.2.0","repo":"keel","status":"planned"}' "keel 0.2.0"
keel cal list --from 2026-12-01 --to 2026-12-31
keel cal show c_...
keel cal done c_...
keel cal link c_... k_...
keel cal unlink c_... k_...
keel cal rm c_...
```

`--time` and `--end` are `HH:MM`; an entry with no time is all-day. `--meta` is a JSON object for every kind. Releases use `version`, `repo`, and `status`; the TUI renders those keys and preserves any others. Calendar mutations stay on the Unix socket; they are not on the HTML board, in Teams, or in worker `keel mcp`. The orchestrator MCP can read calendar entries only when `[orchestrator] calendar_read = true`; its write tools remain TUI-confirmed proposals.

## Add an item

```
keel add --repo ~/git-local/some-repo --branch feat/short-name "Short title"
keel add --repo ~/git-local/some-repo --body "What to change" "Short title"
```

The title is one argument. `--repo` is the checkout the agents will use. `--branch` is the branch `keel merge` updates, and it is fixed at add time. Set both for a code item. Keel does not substitute the repo's current branch, and a plan against a repo with no branch stops with `target_branch is unset`. Without `--body`, a terminal records an empty body. A pipe becomes the body, up to 32 KiB.

A missing target branch is created from `origin/main` (or `origin/master`) after a fetch. If the fetch fails, Keel uses the local `main` or `master`. An existing branch is never moved. `main` and `master` cannot be target branches.

`--project NAME` sets the card's project tag. A leading `#` is removed and the name is stored in lowercase. The board and the card show it as `#name`. Leaving the flag out uses `project` in `~/.config/keel/config.toml` when that key is set. An empty `--project` stores no tag. The same source and external id does not change a tag already on the card.

`--kind` is `code` or `ops`. Leaving it out means `code`. `--source` and `--external-id` record where the item came from. The same source and id return the existing item and do not open a second one. `--link` is an https URL back to that message. `--drop` files the item already `dropped`, with that text as the reason, so a skip is still on the board. `--reply-to` is a JSON object naming the chat or channel to answer later, plus the sender. A repeat of the same source and external id does not change that target.

The command prints the item id and the card URL. `keel add` does not start an agent, unless the item's source has `auto_plan`. That claims `plan` and moves the item from `inbox` to `planning`. An agent files an item with this same command, including both `--repo` and `--branch` when the work is code.

## A session that is already running

Claim the item, read the prompt Keel writes, and submit the JSON that prompt asks for. Do that work in the session you already have, including with its own subagents. This does not launch Claude or Grok.

```
keel claim ID --role plan
keel submit ID --token TOKEN --file plan.json
```

When Claude calls AskUserQuestion, Keel denies that tool and puts the question on the card. Answer it there, or with `keel answer ID --option LABEL`. Notes and a free-text other are on the card and on `--notes`. The same Claude session receives the answer as its next message. `keel ask-hook` is the hook Claude runs; it is not a human command. The hook belongs to that session, not to the job that started it. Each prompt points the session at the claim that is running, so a later job on the same card is not filed under the earlier one. A session whose hook still names the old job files the question on the card's only live claim, and does not guess when there are none or several.

`keel claim` prints the id, the claim token, and the prompt path. The prompt file is `$XDG_DATA_HOME/keel/<profile>/prompts/<id>.txt`, or `~/.local/share/keel/<profile>/prompts/<id>.txt` when `XDG_DATA_HOME` is unset. The profile is `default` unless config says otherwise. The prompt names the JSON shape and the output path. Plan and revise do not edit the repo.

`sections` in the plan JSON is optional. It is rendered in the plan the implementer and reviewer read, so use it for analysis that does not belong in a job acceptance.

`keel claim` stores no pid. `keel heartbeat ID --token TOKEN` only slides the lease timestamp. Keel does not expire this row, and it stays claimed until `keel release ID`.

Plan and revise of an item with no repo, including every ops item, run in a scratch directory under `work_root`. That is the same directory prepare and apply already use. It is not a git worktree. The prompt says to write only the result JSON and not to edit anything else. A code card with no repo may name `repo` and `branch` in that JSON. `repo` is an absolute git checkout and `branch` is the feature branch. Both are stored only when that field is still empty. An ops plan does not set them. The card page has the same two fields while the repo is unset.

`keel add --adapter claude` makes that card's later plan, revise, implement, review, prepare, apply, and conflict fixer start an interactive Claude session. The daemon calls `herdr`. It opens one workspace labeled `keel` without focusing it, so it stays out of the workspace you are typing in. A second card, or the same card in a different permission mode, gets another pane in that workspace. A free pane is reused only when it is already in that card's worktree. Plan, revise, review, and resolve review use `--permission-mode auto`. Claude plan mode cannot write the result file, and approving its exit dialog would carry out the plan. The prompt tells those roles to write only that file. Implement and resolve use `auto`, unless the plan names `plan`, `auto`, or `acceptEdits`. Plan and revise share one session, named apart from the permission mode, so a session already stopped in plan mode is not resumed. Review and resolve review each have their own session. Implement keeps the session for its permission mode. A session that is still finishing the previous turn is not prompted until it is idle. If that prompt does not start a turn, Keel closes the pane and starts another. Claude does the work itself. `-p` and `--message` are not used. Before Claude starts, Keel records trust for the item's repository in `~/.claude.json`. The path is that repository, not the worktree. A session already stopped on the trust prompt does not see the record until it is started again. Until then the item log contains `agent_not_ready` and names the repository. A scratch directory under `work_root` does not ask.

When `--adapter` is omitted, Keel uses the `[intake.<name>]` block whose name is `--source`, then `default_adapter` in `~/.config/keel/config.toml`, then Grok. The source block still applies when `enabled` is false. A second `keel add` with the same source and external id returns the existing item and does not change its adapter.

A card has one worker. Filing, planning, and every later action use it. `[adapters]` overrides one action and leaves the rest on the card. The keys are `file`, `plan`, `revise`, `implement`, `review`, `resolve`, `resolve_review`, `prepare`, and `apply`. Each value is `grok` or `claude`. `keel run` without `--adapter` uses that worker. `--adapter` still overrides it. `--adapter fake` is a test child, not a model.

```
[adapters]
file = "grok"
implement = "claude"
```

## One item, end to end

Use the id from `keel add`, or a unique prefix of it. If a prefix matches both an item and a job, pass the full id.

1. Plan. This takes the item id.

   ```
   keel run ID --role plan
   ```

   Omitting `--adapter` uses the card's worker. `--adapter grok` or `--adapter claude` overrides it. `--adapter fake` spawns a test child and does not call a model. `grok` starts the plan in `auto` permission mode and keeps this terminal. A call that mode will not allow still asks here. If this terminal is not a tty, run `keel permit ID` in another terminal. `y` allows once, `n` denies, `A` allows the rest of this claim. `--once`, `--deny`, and `--always` are the same answers without a prompt.

   `claude` starts the interactive session in the Herdr workspace named `keel`. It does not focus that workspace. A session that is already running can still `keel claim` and `keel submit` itself.

2. Read the plan. `keel open ID` opens the card. The card is details, then the current plan, then jobs, then the thread and the comment box. An older revision stays at `/i/ID/plan/r/N`. `keel url --board` opens the board.

3. Send it back, or accept it.

   ```
   keel note ID "The second job is still too big"
   keel waive ID POINT
   keel approve ID --base $(git -C ~/git-local/some-repo rev-parse HEAD)
   ```

   A note is an open point. On the card it stays in the thread, and a plan revision's summary is the reply under it. During plan review the item goes to `revision_requested`, and the daemon starts `revise` with the Grok adapter, in `auto` permission mode. One revise runs at a time. The card keeps one Grok session. The next revise, implement, or review loads that session, and each job is a subagent in it. A second Grok process is not started for the card while one claim is already held. A comment left while that revise is running waits, and the next comment after it finishes starts another. A revise that gets as far as a later claim and then exits is not started again until then. A claim recorded in the same second as the remark is started again. A claim released in that same second never started, so it does not block the next revise. If a tool still asks, there is no terminal: run `keel permit ID`. Waiving the last open point returns the item to plan review without another revise. `keel waive ID POINT`, `W` on the TUI card (the first open note, after asking), or the chat's `propose_waive` (after you accept it) closes a note. A first plan also sees the card's open notes and resolves the ones it answers. `keel run ID --role revise --adapter grok` is the same revise, started by hand.

   Approve needs the base SHA, the commit the jobs must start from. It is refused while any point is still open. Approve prints one job id per leaf and starts each leaf. Jobs are only two levels deep: a container is a label, and the leaves are the claimable jobs.

4. Implement each leaf. Approve starts them. The same run by hand takes a job id, not the item id.

   ```
   keel run JOB --role implement --adapter grok
   ```

   The branch is `keel/<item>/<job>`. A later wave starts at the latest earlier accepted commit when that commit fast-forwards the approved base, and the review diff starts there too. A branch that already has its own commits stays where it is. Ready leaves that are still queued start together in the one Grok session: it spawns a subagent per leaf, in parallel, each in its own worktree from the same base, so the checkout you are in does not move. Keel merges those branches in order afterward and resolves a conflict then. A second Grok process is not started while those claims are held. An implement run starts in Grok's `auto` permission mode. A call that mode will not allow still waits, and there is no terminal: `keel permit JOB`. A code leaf that dies, exits without a commit, or cannot be handed to the worker stays `queued` and is not started again. `keel retry JOB` starts that leaf again, including a clean failure. The reason is on the card and in `logs/<id>.log` and `logs/daemon.log` under the profile data directory. `keel reject JOB TEXT` starts that leaf again from review. A dirty tree stays blocked until `keel retry JOB`, which also starts it. The exception is `android/local.properties`: when that file is the only uncommitted change, the daemon restores it. If the branch already has the commit, the run is submitted, or retried when the worker has already exited. If restoring it leaves no commit, the job is queued and not started again. Any other dirty path still waits. The same checkout is reused if you release and run it again.

5. Review each leaf. A submitted implement starts the review. The same run by hand takes the job id:

   ```
   keel run JOB --role review --adapter grok
   ```

   The reviewer is a new worker, so it is not the implementer. It does not edit. A review starts in Grok's `auto` permission mode. A review that dies or is reaped stays `ready_for_review` and is not started again. `keel reject` starts the implementer again, and that next submit starts another review.

6. Accept or send the job back.

   A review whose verdict is `comments`, or whose residual risk or findings still name a change, is sent back on its own. The implementer starts again with that review as its note. A review whose verdict is `approve` and whose residual risk is none stays on the board: the job has a review link, a fix button, and an approve button. Fix sends the leaf back. The implementer reads that review and fixes the points it still leaves open, and the next submit is reviewed again. Approve accepts the leaf. It does not merge.

   ```
   keel accept JOB
   keel reject JOB "The migration is missing"
   ```

   Accept records your decision. It does not touch git. Reject keeps the branch and queues the job again.

7. Merge when every job is accepted and the item is `awaiting_merge`.

   The daemon merges that item. It does one item at a time in each repo, and a different repo is not held up. Accepted leaves land in order on `keel/<item>/integrate`, then that branch merges into the `--branch` from `keel add`. If your checkout is already clean and on that branch, the merge lands there. Untracked files do not block it, and `android/local.properties` is restored when it is the only tracked change. If your checkout is on another branch, or has other edits, the daemon leaves it alone and merges in its own worktree of the target branch. It does not switch your branch and does not delete your untracked files. A tracked edit on the target branch itself still waits. A merged card's pull request worktree is not that checkout: once the card is `merged`, unclaimed, and the tree is clean, the daemon detaches it at the same commit and leaves the directory. A conflict, a claim, or any uncommitted change keeps the branch. If something else still has the branch checked out, the `awaiting_merge` row shows `target branch … is checked out at …`. The item log has the same line. `keel merge` by hand still requires that checkout to be clean and on the branch.

   The job branches from step 4 stay in their own worktrees until that merge deletes the ones it landed. `keel merge` is the same merge, run by hand.

   ```
   git checkout feat/short-name
   keel merge ID
   git checkout -
   ```

   After a clean merge, Keel deletes the merged job branches. The item is `merged`. That word is the local feature branch, as [Where the commits land](#where-the-commits-land) describes. Job commits are cherry-picked onto the integrate branch, so that join has no merge commit. The daemon then pushes the feature branch, opens a draft pull request into `main` if one is not already open, and puts that link on the card. One request per feature branch. A branch named `main` or `master` is not pushed, and the pull request itself is not merged. In the TUI the local merge is still `m`, then `M`.

   Jobs, the latest remark, and a conflict path sit under a disclosure on the board card. The title, pull request, approve button, and fixer count stay visible. The plan is on the card.

   Pass a feature branch at `keel add` when the `main` ref must stay where it is. The daemon moves the target branch even when your checkout is on another branch. `keel merge` by hand still has to be run from that branch.

   If git stops, the item is `merge_conflict` and the primary checkout is left as it was. Only then does the daemon send the card's Grok session into the integrate worktree. That fixer reads both sides, keeps both behaviors, and commits the merge itself. The daemon does not retry a merge that still has unmerged paths. A different worker then reviews that commit. A clean review of a clean tree continues with the next leaf, and then into the target branch. A finding, a residual risk, or a tree that is still conflicted sends the merge back to the fixer. The daemon starts that fixer at most three times for one conflict. A pull request conflict has its own three passes. The local merge's passes do not count toward it, and a pull request's passes do not count toward the next local merge. The third commit can still be reviewed. After that it stops, so the loop cannot keep spending a session. `keel merge ID --abort` starts the count over. A fixer or a reviewer that dies is not started again, and that conflict holds other merges of the same repo until you `keel merge ID --continue` or `keel merge ID --abort`. Another repo keeps merging.

   You can still fix the integrate worktree yourself and run `keel merge ID --continue`. `keel merge ID --abort` returns the item to `awaiting_merge` and drops the integrate worktree. The daemon then tries the merge again. Abort does not change the target branch or the job branches. On a pull request conflict, `--continue` pushes the feature branch and returns the card to `merged`, and `--abort` returns it to `merged` without pushing. Neither merges the GitHub pull request.

`keel drop ID` leaves the queue. The card has the same control under the description. The field has to be `drop`, or `drop force` while an agent is holding the card. Any other word leaves the card where it is. `--force` is required while an agent is holding the item, and it stops a Keel-spawned process group. It does not signal an external claim.

`keel reopen ID` returns a done ops item to `preparing`.

### One click ops

```
[ops]
one_click_envs = "uat, sim"
```

An ops plan names `env` (`uat`, `sim`, or `prod`). When that env is listed in `one_click_envs`, the daemon approves the plan itself and starts prepare, which only shows the change. The card sets `one_click`. The prepare result is the one review: `diff` lists each change with its live before value and its after value, and `messages` is the final reply. Approve applies it and stamps the drafts on the card at that moment as approved. Apply is given the approved dry run: it reads the before state again and changes nothing if it moved (`applied` false, summary `drift: …`), then reads the change back and reports `verify: {ok, detail}`. Only `applied` true with `verify.ok` true moves the card to `done`. A one click apply without `verify`, or with `verify.ok` false, returns to `awaiting_approval` with the reason. After `done`, the daemon sends each approved draft through the Teams outbox on its next tick. A draft written later, by apply or a person, stays a draft. An env that is not listed, or a plan with no `env`, keeps the manual flow. Removing an env from the list and restarting stops new one click cards; a card already marked keeps its flag. `prod` is opt-in like any other name.

A prepare or apply result may carry `needs: [{label, command, check}]`. While the item is `awaiting_approval`, the card shows a `NEEDS YOU` block with the command and keeps approve hidden until the step is done. `R` on the card, `keel retry-needs ID`, the board `done, retry` button, or the chat proposal returns the card to `preparing` or `applying` with no typed note. The daemon starts a new prepare or apply run for that role; the next result decides whether the step is clear. A prepare result may include `messages`. When that field is set, it replaces the card's unsent agent drafts. Leaving it out keeps them. A person sends each draft.

`keel release ID` drops a claim you no longer want. A plan or revise worktree is removed. An implement worktree stays, so the next implement run reuses it.

When a plan, revise, prepare, or apply run ends without a usable result, the daemon releases the claim itself. The event is `daemon release` with `failed: <reason>`, and the card shows the reason under `failed` until the next claim. A plan that names a `repo` or `branch` for a card that already has both is not refused: the card keeps its own.

## Where the commits land

One card has one feature branch: the `--branch` passed to `keel add`. If that branch is not in the repo yet, plan creates it at `main` (or `master`, or `HEAD`) and leaves your checkout where it is. Every job on that card lands there. Another card lands on its own feature branch, unless you filed it onto this same branch.

Each implementing job has its own local branch, `keel/<item>/<job>`, in its own worktree. Your checkout does not move. A container is a label and has no branch.

When every leaf is accepted, Keel cherry-picks that job's commits, in order, onto `keel/<item>/integrate`, then merges that branch into the feature branch and deletes the job branches. The cherry-pick does not create a merge commit. The board state `merged` means that finished. `main` on this machine and `main` on GitHub are unchanged.

The daemon then pushes that feature branch and opens one draft pull request into the repo's base, `main` unless the repo names another (see [Pull requests](#pull-requests)). Cards that share a feature branch share that one request. The link is on the board card, next to plan, and on the item card. `main` and `master` are not pushed. Keel does not merge the pull request. You do that on GitHub. See [Pull requests](#pull-requests).

A merged card with that link has a resolve conflicts button. It merges `origin/main` into the feature branch. A clean merge is pushed and no agent starts. A conflict uses the same fixer and resolution review, then the daemon pushes the branch. The GitHub pull request stays open.

## What the states mean

Item states, in the order the board shows them:

| State | What you do |
|---|---|
| `inbox` | Run `plan` (`keel plan ID` or `S` in the TUI), or wait. `auto_plan` claims it and moves it to `planning` |
| `planning` | Wait. A call `auto` will not allow still needs `keel permit` |
| `awaiting_plan_review` | Note, waive, or approve |
| `revision_requested` | Run `revise`, or waive the last point |
| `revising` | Wait, or answer `keel permit` |
| `awaiting_implementation` | The daemon starts each queued leaf |
| `implementing` | Wait for the leaves to be accepted |
| `awaiting_merge` | Wait. The daemon merges when the checkout is clean and on the branch |
| `merge_conflict` | Wait for the resolution review, or fix the integrate worktree yourself. A pull request conflict uses the feature-branch worktree instead |
| `merged` | The job commits are on the feature branch. The draft pull request into `main` stays open until you merge it. resolve conflicts updates that branch when the pull request conflicts |
| `pr_open`, `remote_merged`, `pr_closed` | Shown in place of `merged` once the pull request url is stored. The database row stays `merged`. Every five minutes, and on the first tick after a start, the daemon asks `gh pr view` for each open request. `remote_merged` stores the GitHub merge time and commit and, when a reply target was stored, adds a `Merged <url>` draft. Nothing is sent: a person sends it. `pr_closed` was closed without a merge and sorts with the cards that need a person. The stop word is `pr` for `pr_open` and `pr_closed`, `done` for `remote_merged` |
| `preparing` | An ops item. The prepare run is showing the change and has not applied it |
| `awaiting_approval` | Read the dry-run on the board. Approve applies it only when `ready` is true. `ready: false` shows the reason and only reject. An apply with `applied: false` returns here with the reason |
| `applying` | The apply run is making that change. It does not commit or push |
| `done` | The ops change was applied (`applied` is true), or every job was findings or manual. This is not a git merge. `keel reopen ID` returns an ops item to `preparing` |
| `dropped` | Left the queue. A triage skip lands here with the reason |

A job moves `queued` → `implementing` → `ready_for_review` → `in_review` → `feedback_pending`. From `feedback_pending`, accept finishes it and reject returns it to `queued`.

A plan job's `kind` is `code`, `findings`, or `manual`. Omit it and the job is `code`. A findings job is accepted when the tree is clean, HEAD has not moved, and the result has a summary or a `skipped` reason such as `case (b), not (c)`. A code job uses that same result when it has nothing to commit: it is accepted with no review, and it is not merged. A commit still goes to review. A card whose only code jobs closed with no commit ends `done`. A manual job stops at `awaiting_accept` until `keel accept` or the board button; send back queues it again. A card with no code job ends `done` and is not merged.

A claim lasts fifteen minutes and is renewed while the agent runs. If it expires, Keel stops the process group it spawned and returns the row to the queue. A claim Keel did not spawn is not signalled. Release that one yourself. A Claude session the daemon opened also has no pid. After a restart, a result already written is submitted, a session still running is watched again, and a session that is gone is started again. That start is a restart, not a failed plan, so the card is not left in the inbox. An expired session is handled the same way on the usual timer. `keel claim` is still not expired.

## Pages

On the host:

| Page | URL |
|---|---|
| Board | `http://127.0.0.1:7431/board` |
| Plan queue | `http://127.0.0.1:7431/queue/plan-review` |
| Review queue | `http://127.0.0.1:7431/queue/feedback` |
| Card | printed by `keel add` and `keel url ID` |
| Health | `http://127.0.0.1:7431/health` |

While an item is `merge_conflict`, the card, the board, and any job review page show how many fixer passes this conflict has used (`fixer 2 of 3`, or `fixer stopped, 3 of 3` once the cap is reached). The board and the card each reload every 30 seconds and keep the scroll position. The board is one list, not a column per state. A conflict, a question, plan review, approval, and a job waiting for accept come first. Other cards follow by the latest change. Merged, done, and dropped cards sit at the bottom. Each row shows the exact state and one stop word: inbox, plan, build, merge, pr, or done. The board links a manifest and an icon so a phone can keep it on the home screen. There is no service worker, so the page is not cached. A field that is focused or already filled waits, so a half-written comment or inbox card is not wiped. The comment box is on the card, not the board. The top of the board is one description. A short run with the card's worker fills the repo and branch, then planning starts. No matching repo stays in the inbox, and the card says why. The repo map for that run is `~/.config/keel/skills/board-file/SKILL.md` when the file exists. Otherwise the placeholder map that shipped with Keel is used. A repo is required to implement or review. An empty description is shown on the board. That comment is an open point, the same as `keel note`. The card lists every remark and, under the ones a revision answered, that revision's summary. The board shows only the latest remark, linking to the card. A plan in review has an approve button on the board. Approve pins the current tip of the item's target branch and does not merge. An ops item has no jobs. That approve starts prepare instead. While the item is `awaiting_approval` the board shows the dry-run. Approve is there only when the prepare result says `ready` is true, and it starts apply. A dry run with `ready` false shows the reason and only the reject box, so it cannot be approved. Reject, with a note, starts prepare again. An apply result with `applied` false returns the card here and shows that reason. Only `applied` true moves it to `done`. When a reply target was stored at intake, that result's `reply` is the draft on the card. A code item drafts a note with the pull request link once the request is open. Send reply writes one outbox file. It does not send again, and nothing is sent without that click. `keel reopen ID` brings a done ops item back to `preparing`. The sent reply stays sent. A prepare or apply that dies stays where it is. `keel run ID --role prepare` or `--role apply` starts it again. Plan, revise, prepare, and apply of an item with no repo use a scratch directory, not a git worktree. A Claude prepare or apply session is limited to the tools named in the plan. A clean approved review has a review link, a fix button, and an approve button on that job. A residual risk is sent back without the approve button. Fix sends the leaf back to the implementer. Approve accepts the leaf and does not merge. A browser will only submit those forms from the page itself. `POST /board` and every document path except those forms are still rejected. The daemon merges an accepted item when the checkout is ready. The merge command stays on the CLI as well.

## Intake

Keel does not know Teams, Slack, or mail. A block in `~/.config/keel/config.toml` names a skill and an interval. `enabled = false`, or no `enabled` key, schedules nothing.

```
default_adapter = "claude"

[intake.teams]
enabled = true
every   = "15m"
skill   = "keel:teams-intake"
adapter = "claude"
auto_plan = true
```

`every` is at least 60 seconds and ends in `s`, `m`, or `h`. On each interval the daemon starts one Claude session in the Herdr workspace labeled `keel`, without focusing it. The skill files items with `keel add` and does not pass `--adapter`. `adapter` on the block is the worker for every item that source files. `default_adapter` is the worker for every other `keel add` that omits `--adapter`. Both are `grok` or `claude`. `auto_plan = true` claims `plan` for an inbox item from that source, including a block with `enabled = false`. The item is `planning` until the plan is submitted, then `awaiting_plan_review`. You still approve every plan. Omitting `auto_plan` leaves it false. The value is `true` or `false`. A plan that already has a claim is not started again. `keel plan ID`, `S` on the TUI card, or the chat's `propose_plan` (after you accept it) asks the daemon to start that one with the card's worker; it takes an inbox card that is filed and not claimed. `keel run ID --role plan` runs it in this terminal instead. The skill writes `{"cursor":"..."}` when it is done. A missing cursor keeps the previous one. Keel then closes that pane, so the next run starts with no leftover session. A session left `done` or `idle` from an earlier run is closed the same way. The next interval does not start while that session is still working. The prompt also names a checkpoint file, `results/intake-<name>.checkpoint.json`. The skill overwrites it with `{"cursor":"..."}` each time every message up to that point is recorded. When the session finishes its turn without a result, or passes `timeout` (at least 60 seconds, `45m` when omitted, and the session is then closed), Keel keeps the checkpoint's cursor, so one failed run does not make the next one read the same backlog again. A result or checkpoint left behind by a daemon restart is read the same way before the next run clears it. The prompt tells the session to run every command in the foreground: a finished turn is the end of the run, even if a background command is still filing items.

`skill` is `keel:<name>` or `<name>`. Keel reads `~/.config/keel/skills/<name>/SKILL.md` when that file exists. Otherwise it uses the copy that shipped in `plugin/skills/<name>/SKILL.md`. The config file wins, so a repo map can change without a rebuild. Paths and service names that exist only on this machine belong in that config copy, not in the skill file in the repository. A name that did not ship still runs when its file is there. `teams-intake` searches messages since the cursor, keeps those that mention your user id, and files `code`, `ops`, or a dropped skip. A name with no @-mention is not recorded. The skill does not post. It passes `--reply-to` with the chat or channel ids and the sender, and the card still links to the message. A person sends the reply from the card. Another source is another file plus another `[intake.<name>]` block.

## Projects

A project is a product area you own as a whole, such as "Homepage event bus" or "My Salary". One project can span several repos and services. Each one is a file, `~/.config/keel/projects/<name>.toml`, where `<name>` is the tag: lowercase letters, digits, `-` or `_`, at most 32 characters. Keel reads the files every time it needs them, so a saved edit applies without a restart. `keel project check` validates every file. A file that does not parse is skipped and named in `keel project list`; it never stops the daemon.

```
title = "Homepage event bus"
description = "Events flow through iris into plutus, which serves the homepage."
owners = "timur"
repos = "~/code/plutus, ~/code/iris"
keywords = "homepage, event bus, iris"

[component.iris-backend]
role = "event bus"
source = "inframind"        # the observability plugin that finds it
service = "iris-backend"
envs = "uat, sim, prod"
openobserve_stream = "iris_backend"   # unknown keys are kept for the plugin
```

Lists are comma-separated strings. The root keys are `title`, `description`, `owners`, `repos`, `keywords`, and `runbooks`. A `[component.<name>]` table takes `role`, `source`, `service`, `envs`, and `notes`, and keeps any other key for its source plugin. Plugins do not exist yet, so `check` does not resolve components.

A card gets its project in this order:

1. A tag you give it: `keel add --project NAME`, `keel project set ID NAME`, or the chat's `propose_project` after you accept it. `keel project set ID --clear` removes the tag, and a cleared card is never tagged again on its own.
2. The one project the card matches. A card matches when its repo is one of the project's `repos` (or inside one), or a keyword appears as a whole word in its title. A keyword that appears only in the body adds a little weight but does not tag a card on its own. If two projects tie, Keel tags neither.
3. The profile's `project` default in `config.toml`.

An untagged card is checked again each time it changes, so a card filed with no repo joins its project once the filing run or the plan sets one. At start the daemon checks every untagged card that is not dropped. Ops cards are not matched.

`quick` is built in and has no file. It holds ops asks and small tasks: every card with no tag, a cleared tag, or the tag `quick`. A tag with no file still shows up as a project.

- `keel project list`: each project with its open, PR-open, and shipped counts.
- `keel project show NAME [--json]`: the file, the counts, and the cards, newest first.
- `P` in the TUI list: narrows the board to one project at a time (project files first, then other tags, then `quick`, then all of them again). The right pane shows the project until you open a card.
- The chat reads projects with `keel_project`.

## Pull requests

Accepted job commits are cherry-picked onto `keel/<item>/integrate`, oldest first. That join does not write a merge commit. The integrate branch is still merged into the feature branch.

The GitHub request is a draft. Keel does not merge it.

The request goes to the repo's publish remote and base. The remote is git config `keel.remote` when set, else `origin` when it is on GitHub, else the repo's only GitHub remote, else `origin`. The base is `keel.base` when set, else `<remote>/HEAD`, else the GitHub default branch (Keel remembers it as `<remote>/HEAD`), else `main`. A new feature branch starts from that base, and a pull-request conflict merges that base in. A push, fetch, or `ls-remote` that fails over the remote's own URL is tried once more over `https://github.com/<owner>/<repo>.git` with `gh auth git-credential` and without the global git config, so an `insteadOf` that turns https into ssh does not apply. Set it by hand with `git config keel.remote gh` and `git config keel.base develop` in the checkout.

`keel pr ID URL` links a pull request opened by hand to a `merged` card. Keel reads its head branch with `gh` and refuses one that is not the card's branch. From then on the sweep tracks it as if Keel had opened it.

With no `pr_skill`, the draft title is the plan's first code job, kept to about 72 characters, and the body is the plan summary. The card title is not used. A branch with no plan uses the branch name.

`pr_skill` names a skill. `[pr_skills]` maps an `org` or `org/repo` to a skill. A repo entry wins, then the org, then `pr_skill`. After the local merge the daemon pushes the branch and asks Claude to follow that skill: write the title and body from the plan and the diff, open the draft, and watch CI. A failed run does not open a second request. No skill keeps the draft described above.

```
pr_skill = "name:pr"

[pr_skills]
acme = "name:pr"
acme/widget = "name:pr"
```

## Teams replies

`[notify.teams]` is off until `enabled` is true and `outbox` names a directory that already exists. A leading `~/` is your home directory. The path has to be absolute after that. The real directory belongs in this config file, not in the skill that ships with Keel.

```
[notify.teams]
enabled = true
outbox  = "~/TeamsOutbox"
stuck_after = "3m"
```

A card holds several messages. A plan, a revision, an apply, or a manual job can leave drafts. A person sends each one from the card, or with `keel message`, `keel send`, and `keel discard`. Send writes one JSON file per message: the chat or channel ids, an HTML body, and `mentions` when someone should be notified. Each entry is `{id, name}` and the HTML contains `{{@id}}` where `@Name` was, or just after the robot when the name is not in the text. That list is the sender when they are a person, unless the draft names other people. The text starts with 🤖 followed by a space. Keel writes a dotfile inside the outbox and then renames it, so a watcher does not open a half-written file. The flow posts the file and deletes it. Keel marks the message delivered when that file is gone. If the file is still there after `stuck_after` (default `3m`), the card says to check the flow's run history and will not queue another message to that same chat or channel. With notify off, the card still shows the draft and the click does not send.

## Check the daemon

```
keel doctor
```

Doctor reports the schema version, whether the HTML matches its JSON, backup state, leftover worktrees, lease mismatches, and whether a recorded merge still matches the target branch. It does not move git. The only rewrite it does is to rebuild a missing current plan or review page from the JSON already stored.

`keel restore [--from PATH] --yes` restores the live database from `keel.db.bak` (or `PATH`). Stop `keel.service` first: restore refuses while the daemon holds the lock. Restore stages a copy of the source including WAL sidecars, validates `quick_check`, schema compatibility, required tables, and migration before touching live files, then moves the current `keel.db` and its `-wal`/`-shm` aside as `keel.db.pre-restore-<timestamp>*` and swaps the prepared file in atomically. A failure restores the previous files and reports rollback errors. Generated HTML and published copies from the older state are not removed; run `keel doctor` after restore.

The database for the default profile is `$XDG_DATA_HOME/keel/default/keel.db` (`~/.local/share/keel/default/keel.db` when `XDG_DATA_HOME` is unset). The socket is `$XDG_RUNTIME_DIR/keel/default/keel.sock`. Logs, prompts, diffs, and results stay in that data directory.

`work_root` is where new `worktrees/` and `scratch/` directories are created. It defaults to the data directory, so leaving it unset changes nothing. A checkout that already exists under the data directory stays there. Git recorded that path, and Keel does not move it. A leading `~/` is your home directory. The path has to be absolute after that.

```
work_root = "~/git-local/.keel"
```

A second profile is a second daemon and a second database, not a filter on this one. Set `profile` and `port` in `~/.config/keel/config.toml`, or pass `KEEL_PROFILE` and `KEEL_PORT`. The profile name is ASCII letters, digits, `_`, or `-`.

## Commands you rarely type

`keel mcp` is a stdio proxy to the same socket. It can add, list, claim, and submit. It cannot approve, accept, merge, drop, or permit. A session Keel did not spawn uses the claim and submit steps above.

`keel mcp --mode orchestrator` is the orchestrator bridge for the TUI chat. It exposes `keel_board`, `keel_card`, `keel_find`, `keel_review`, `keel_artifacts`, and `keel_artifact_show`, plus `propose_*` tools for writes. `keel_find` tokenizes and fuzzily ranks cards across id, title, project, state and recent text, returning compact rows; pass `full: true` for complete board rows. With `[orchestrator] calendar_read = true`, it also exposes read-only `keel_calendar_list` and `keel_calendar_show`; calendar reads are off by default. The TUI chat view (`g` from the board or calendar) launches Claude by default, or Grok when `[orchestrator] adapter = "grok"` is set. Claude runs with write/shell tools disallowed; Grok uses single-turn `--resume` sessions with an isolated `GROK_HOME` and the Keel orchestrator MCP server. Both stream into the transcript pane. `i` types a prompt, `Ctrl-S` sends, `j`/`k` scrolls, `V` returns to the board, and `?` shows help. The chat transcript is stored at `<data_dir>/chat/transcript.jsonl`, and each backend keeps its own session id at `<data_dir>/chat/session-claude` or `session-grok` so the next start resumes it. A corrupt or expired session id is discarded and a fresh session starts. Grok runs with an isolated `GROK_HOME` under the data directory, the Keel MCP server, and only the `search_tool`/`use_tool` MCP meta-tools available. The status line shows the last turn's cost/token usage when available.

The board's `f` filter cycles `all`, `needs you`, `plan review`, and `feedback`. `needs you` lists decisions and blockers: conflicts, questions, permits, plan approvals, op approvals, revision requests, ready jobs, feedback, and queued manual work.

In chat, typing `@` opens a multi-word fuzzy card picker from the board (`@cms upload` matches project, state, id and title); Up/Down and Tab or Enter complete the `@k_id`. `a` toggles automatic context from the selected board card and `p` pins/unpins the active card. Each turn attaches compact card context for explicit `@k_id` references, pinned cards, then the active card, wrapped as untrusted `<keel_card_data>` blocks (16 KiB total budget, deduplicated across turns, with missing-card notices). A compact `<keel_board_index>` of the top 25 active/recent cards is included when the board changes so natural-language references resolve without an extra lookup; the model echoes the resolved `k_id (title)` and asks when ambiguous. `[orchestrator] skills = "board-file,teams-intake"` appends those `config_dir/skills/<name>/SKILL.md` files (or bundled copies) to the chat system prompt. A missing or unreadable skill fails chat startup with an error; total appended skill text is capped at 64 KiB.

The orchestrator cannot change a card directly. A `propose_*` call creates a pending action in the TUI and waits for a decision. Queued proposals are shown one at a time. Standard proposals confirm with `y`; strong proposals (`apply`, `drop`, `resolve PR`, `merge`, `send`, `discard`, calendar delete) require pressing `y`, typing `CONFIRM`, then `Enter` or `Ctrl-S`. `Esc` or `n` declines; `Esc` while entering `CONFIRM` cancels only the confirmation, and `y` can start it again. For `drop`, the proposal carries the exact drop word (`drop` or `drop force`) in its summary; the typed TUI confirmation is still `CONFIRM`. Accepted actions execute through the same wire verbs as the board and appear in the normal event log.

`keel run` without `--adapter` uses the card's worker. `--adapter fake` does not call a model.

# ADR 0002: Standard threads and blocking I/O instead of Tokio

- Status: Accepted
- Date: 2026-12-15
- Scope: daemon runtime, adapters, TUI event loop

## Context

The design spec calls for a multi-thread Tokio runtime so `keel status`,
heartbeats, and a second `keel run` proceed while a worker is active. Tokio was
never added to the repository. `git log -S tokio --all -- Cargo.toml` has no
matching commit.

The implemented workload is one human, at most four live claims, one SQLite
writer, a local Unix socket, and short transactions. The core dependencies are
blocking: `rusqlite`, `tungstenite`, Herdr process polling, and result-file
waits.

## Decision

Use standard library threads and blocking I/O:

- The daemon accepts on non-blocking sockets and spawns a thread per connection.
- Adapters run as threads or thread scopes; heartbeat loops are background
  threads. The single `Mutex<Connection>` is held only for transactions.
- The TUI event loop is synchronous: draw, poll terminal input, drain effects,
  and refresh the board over one blocking wire session.
- No async runtime (`tokio`, `async-std`, `smol`, `futures`, `crossbeam`) is a
  dependency.

## Consequences

- Simple ownership and deterministic tests; no runtime bridging around
  `rusqlite` or blocking subprocesses.
- Long TUI RPCs block the screen. That is the motivation for the planned
  async socket worker, not evidence that the whole daemon should switch.
- An embedded orchestrator chat should use one worker thread plus an `mpsc`
  channel for v1 (ADR 0014), not introduce Tokio for one pane.
- Revisit this ADR if Keel needs many concurrent sessions, parallel streaming
  tool calls, or a daemon-hosted orchestrator serving multiple clients.

## References

- Design spec: "Process model" (the Tokio sentence is stale).
- `Cargo.toml`, `src/daemon.rs`, `src/adapters/claude.rs`,
  `src/adapters/grok.rs`, `src/tui.rs` (event loop).
- ADR 0014 for the orchestrator thread model.

# ADR 0024: TUI background RPC worker and keepalive

- Status: Accepted (supersedes the synchronous TUI note in ADR 0002)
- Date: 2026-12-30
- Scope: TUI event loop, wire RPC execution, reconnect, idle keepalive

## Context

ADR 0002 recorded a synchronous TUI event loop over one blocking wire session. Long actions (merge, resolve PR, answering questions, and later firmware manifest/chunk fetching) froze rendering and keyboard input. Remote sessions also hit the daemon's 90-second post-auth idle timeout unless the client sent traffic. The TUI needed to stay responsive while keeping one ordered, long-lived session.

## Decision

- `RpcWorker` owns the wire session on a background thread and communicates with the UI through two `mpsc` channels: commands (`Reload`, typed `Request` with timeout and optional reply) and events (`Frame`, `Idle`). The dependency is a worker thread plus channel, not an async runtime (ADR 0002 still holds for the rest of Keel).
- The UI thread stays a synchronous state machine. It drains events and sends effects without blocking on a response; `pending_rpc` counts in-flight work, and a `Reload` applies the board frame before requesting a stale card refresh. Application errors keep the session; transport/frame failures drop it and reconnect on the next command or `r`.
- The worker blocks on `recv_timeout(30s)` while idle and sends `Request::Ping` before reconnecting if a ping fails. This keeps the session under the daemon's 90-second `WIRE_IDLE` limit across every view, including Flash and Serial. Remote TLS/TCP transport reuses the same worker (ADR 0019).
- Dedicated background threads keep separate sessions where blocking work must not share the board session: firmware transfers use a dedicated authenticated flash wire session and keepalive/reconnect; chat uses its own worker/channel (ADR 0014).
- Tests drive the worker against the test daemon and assert board/idle event delivery, pending accounting, and reconnect behavior.

## Consequences

- The TUI remains responsive during long daemon calls; responses are serialized through one worker per session.
- Wire requests cannot overlap corruptly on one socket; the UI can keep drawing while awaiting a frame.
- Idle sessions survive the daemon timeout without introducing a Tokio dependency.
- A disconnect is recoverable without restarting the TUI; callers that need ordered state see `Idle` as each command completes.

## References

- Commits/PRs: `5bf9479` (PR #63, move socket calls to a background RPC thread), `2f31464` (PR #69, reload ordering and pending-request accounting), `718f00b` (wire v8 `Request::Ping` keepalive and dedicated firmware wire session, ADR 0019).
- Code: `src/tui.rs` (`RpcWorker`, `RpcCmd`, `RpcEvent`, `open_wire`), `src/wire_client.rs`, `src/tui/chat/worker.rs`, `src/flash/wire.rs`, `docs/usage.md`.
- Related: ADR 0002, ADR 0014, ADR 0019.

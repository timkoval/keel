# ADR 0001: One daemon, one SQLite writer, one wire protocol

- Status: Accepted
- Date: 2026-12-15
- Scope: process model, storage, client boundary

## Context

Keel is a local single-operator implementation pipeline. CLI, TUI, MCP, HTML
documents, and workers all need the same state: item and job transitions, open
points, leases, notes, reviews, merges, and audit events. The original design
spec fixed the v1 shape around one daemon and one SQLite file.

## Decision

- `keel serve` is one process and the only writer of the SQLite database.
- CLI, TUI, and MCP talk to the daemon over the Unix socket. They do not open
  SQLite. MCP is a stdio JSON-RPC proxy over that socket.
- The document port is loopback HTTP. It serves rendered documents and the
  board; mutations use the socket except for the same-origin board forms
  recorded in ADR 0007.
- Board/TUI reads use the versioned postcard wire protocol in `keel-wire`.
  Variants are append-only; a schema change bumps `VERSION` (currently 4).
  The Unix admin surface also uses postcard frames (ADR 0015).
- MCP exposes only the worker/intake tools and deliberately does not send
  `x-keel-surface: cli`, so it cannot reach human-only verbs. The surface
  header is a schema split, not an authentication boundary.

## Consequences

- One transaction boundary owns every state transition and every event.
- Clients fail closed when the daemon is down; they never invent a projection.
- Daemon and TUI must rebuild and restart together when the wire version moves.
- The `keel-wire` version and SQLite `user_version` are independent and both
  currently moving (wire 4, schema 15).

## References

- Design spec: `~/agent-artifacts/shared/plans/keel.md`, sections
  "Key decisions", "Process model", "API and interface changes".
- `src/daemon.rs`, `src/db.rs`, `keel-wire/src/lib.rs`, `src/mcp.rs`.
- PRs #1 (initial stack), #2–#13 (daemon/adapters), #47 (wire handoff).

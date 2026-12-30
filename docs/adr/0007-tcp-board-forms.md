# ADR 0007: Same-origin board forms on the document port

- Status: Accepted (modifies the spec's GET-only document port)
- Date: 2026-12-15
- Scope: TCP document routes, board UI, Teams outbox, surface header

## Context

The original spec said TCP `:7431` serves `GET /health` and `GET /i/...` only,
with no mutating routes, because Tailscale Serve forwards the whole port. The
board later became an action surface: a person can comment, approve, apply,
reject, drop, resolve a PR, answer a question, and file an inbox card from the
page. Those actions must work without exposing a general API to the tailnet.

## Decision

- TCP GET routes serve the board, plan/review pages, documents, manifest, and
  icons. TCP POST is limited to explicit board form routes under `/board`,
  `/i/<id>/<action>`, and `/i/<item>/jobs/<job>/<action>`.
- Board POSTs require a same-origin form check (`Sec-Fetch-Site: same-origin`,
  or a matching `Origin`/`Host`; no header is allowed for simple clients).
  Cross-site and mismatched origins are refused.
- Board writes call the same daemon action functions as the CLI/TUI; they do
  not open a second write path into SQLite.
- Unix-socket CLI-only routes check the admin frame's `surface` field (`cli`);
  the daemon synthesizes the internal route header from it. Orchestrator MCP
  exposes read/propose tools and sends `mcp`, so it cannot reach human-only
  verbs. This is a tool schema split, not authentication; the socket is
  owner-only. The current exceptions are `note`, `message`, `answer`, `ask`,
  and `submit`, which do not check the surface. They are reachable over the
  socket by any local client that knows the route; MCP does not expose them.
- Board form bodies normalize textarea line endings before parsing, so
  browser CRLF posts match CLI input.
- Teams and reply flows are file/outbox based: the daemon writes drafts or
  outbox files, marks stuck drafts, and does not call Teams. A person sends.
- The board remains GET-only outside the listed form routes; there is no
  `POST /v1/intake` on TCP.

## Consequences

- The spec's "TCP is GET-only" and "no mutating routes" are no longer literally
  true. The security model is the form-origin check plus the restricted route
  list, not a GET-only port.
- Tailscale Serve on this port exposes the board forms to anyone with the
  origin; this is intentional for the phone/board.
- The surface-header exceptions should be documented or closed if a stronger
  local boundary is needed. The MCP tool list still excludes all human verbs.

## References

- Commits: `cfbf719` (PR #32, drop/scroll), `8437d83` (PR #31, ask/job kind),
  `9409d5d` (PR #33, home screen), `7ecec82` (PR #35, visible rows),
  `ac97336` (PR #36, terminal list), `f632e63` (PR #37, Teams messages),
  `489618a` (PR #22, reply), `8e13729` (PR #40, browser line endings).
- Code: `src/daemon.rs` (`route_tcp`, `route_board_post`, `same_origin_form`,
  `board_post_route`, `board_job_route`, `surface_cli` checks),
  `src/teams.rs`, `docs/usage.md`.
- Spec: "Process model", "API and interface changes", "Security and privacy"
  (TCP GET-only clause superseded).

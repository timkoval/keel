# ADR 0015: Unix socket speaks postcard only

- Status: Accepted
- Date: 2026-12-16
- Scope: Unix-socket transport, CLI/MCP admin frames, wire version

## Context

The Unix socket originally multiplexed HTTP-over-Unix and postcard frames by
sniffing the first four bytes (`KEEL` meant postcard; anything else was HTTP).
The CLI, MCP, hooks, fake heartbeat, and many test helpers used the HTTP/JSON
routes. The HTTP routes checked `x-keel-surface: cli` for human-only actions,
but that header was a schema convention, not authentication. The postcard
boundary was otherwise board/TUI-only. The TCP document port still needs HTTP
for the browser board, documents, icons, manifest, health, and same-origin
form posts.

## Decision

- Unix-socket clients now speak postcard only. The socket accepts
  `TAG_REQUEST` board/TUI frames and `TAG_ADMIN` admin frames; raw HTTP is
  rejected with a closed connection and a `frame rejected bad magic` log line.
- `keel-wire` adds the `AdminRequest` enum (`Route { surface, method, path,
  body }` plus typed read variants) and `AdminResponse { status, body }` with
  `TAG_ADMIN`/`TAG_ADMIN_RESPONSE`. Wire `VERSION` is 6 (v7 adds remote auth frames in ADR 0016).
- The CLI, MCP, `ask-hook`, fake heartbeat, and test helpers send admin frames
  with an explicit surface (`cli`, `mcp`, `internal`). The daemon synthesizes
  the internal route request from the frame; there is no `x-keel-surface` HTTP
  header and no HTTP parser on the Unix socket.
- The existing JSON route handlers, action functions, state machine, guards,
  and audit events remain behind the admin frame. `AdminRequest::Route` keeps
  the old method/path/JSON-body shape for routes that are not typed yet.
- Hot read routes are typed in `AdminRequest`: `Status`, `Doctor`, `List`,
  `Item`, `Board`, `Card`, `Review`, `Queue`, `Resolve`, `AskTarget`, `Worker`,
  and `Calendar`. The client builds these variants for matching GET paths; the
  daemon dispatches them directly. Everything else uses `AdminRequest::Route`
  with the old method/path/body shape.
- The TCP document port keeps HTTP and the same-origin board POST forms.

## Consequences

- A mismatched Unix client gets a closed connection instead of an HTTP
  response. The socket protocol is binary-only.
- The wire version moved from 4 to 6 across the stack (5 added `RetryNeeds`,
  6 typed the hot admin reads); daemon and TUI/CLI/MCP rebuild and restart
  together.
- The admin frame is still stringly typed around `method`/`path`/JSON. A
  follow-up can split `daemon.rs` into domain modules and promote hot routes
  to typed postcard variants incrementally; a flag-day rewrite is not required.
- The MCP tool list remains the worker/read/proposal boundary; the admin frame
  surface field is not authentication.

## References

- Commits: `21fe31a` (PR #58, merged as `e55f44c`), `ed158e2` (PR #67, typed hot admin reads).
- Code: `keel-wire/src/lib.rs` (`AdminRequest`, `TAG_ADMIN`),
  `src/daemon.rs` (`handle_unix`, `frame_session`, `admin_response`),
  `src/cli.rs` (`admin_exchange`), `src/mcp.rs`, `src/claim.rs`, `src/http.rs`.
- ADRs 0001 and 0007 (daemon/surface boundary).

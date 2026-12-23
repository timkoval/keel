# ADR 0017: Keel-hosted artifacts

- Status: Accepted
- Date: 2026-12-23
- Scope: hosted artifact bundles, schema 18, dedicated artifact listener, CLI/MCP import

## Context

Generated card/plan/review HTML lived in `<data_dir>/docs` and was mirrored to
`publish_root` for the Grokback bridge, while arbitrary web artifacts were
served by Neurogate from a separate directory. Agents needed a single owner
that can write, version, list, and serve both kinds of content without a watcher
race.

## Decision

- Keel stores hosted artifacts in `<data_dir>/artifacts/<artifact_id>/r<rev>/`
  with immutable revisions and a normalized JSON manifest (path, size, sha256,
  mime). Schema 18 adds `artifacts`, `artifact_revs`, and `artifact_links`.
- Slugs are lowercase path segments (`^[a-z0-9]+(-[a-z0-9]+)*$`, max 80 chars)
  and reserve `id`, `api`, `login`, `logout`, and `v`. Every bundle path is
  relative, normalized, depth-limited, and symlink-free at ingest. The HTTP
  server serves only files listed in the selected revision manifest and
  verifies the canonical path stays under that revision directory.
- Ingestion goes through the owner-only Unix admin route `POST /v1/artifacts`
  (and CLI/MCP wrappers): local `source_path` for directories/large files or
  inline `filename` + `content` for small text. Writes stage to `.staging/`,
  hash files, rename into the immutable revision directory, and update SQLite
  atomically. Existing slugs create the next revision; identical content is
  idempotent.
- When `[artifacts] bind` is set (for example `127.0.0.1:7433`), the daemon
  also listens there serving GET/HEAD only: `/artifacts/`, `/api/artifacts`,
  `/artifacts/<slug>/...`, `/artifacts/<slug>/v/<rev>/...`,
  `/artifacts/id/<id>/...`, and `/health`. The document port also serves the
  same routes when artifacts are enabled. On the dedicated listener interactive
  HTML/JS can run on its own origin; on the document/board origin interactive
  HTML gets a sandbox CSP without `allow-same-origin`, and strict artifacts get
  `script-src 'none'`.
- Responses support `HEAD`, single byte ranges (`206`/`416`), ETag/304,
  `Cache-Control: no-store` for mutable aliases, and immutable caching for
  pinned `/v/<rev>/` paths.
- CLI: `keel artifact put|list|show|url|open|link|unlink|rm|import`.
  Worker MCP gets `keel_artifact_put|list|show`; orchestrator MCP gets read-only
  `keel_artifacts` and `keel_artifact_show`.
- `publish_root = ""` disables the legacy best-effort Keel-generated HTML
  mirror to `~/agent-artifacts/local/artifacts/keel/`. Generated docs remain
  canonical in `<data_dir>/docs/` and are no longer required for hosting.
- The dedicated route is intended to be exposed as `/artifacts` and
  `/api/artifacts` through Tailscale Serve behind the tailnet hostname, while
  Neurogate keeps the rest of the root site. Tailscale Serve strips the mount
  prefix, so the proxy targets include `/artifacts` and `/api/artifacts`.
  Tailnet-only; no Funnel.

## Consequences

- Keel remains the single writer of its database and artifact files; no
  filesystem watcher is needed.
- Interactive artifact HTML is origin-isolated from board POST forms. The
  board origin never gets `allow-same-origin` for artifact pages.
- `keel restore` still restores SQLite only; `keel doctor` verifies artifact
  revisions/checksums and reports orphan directories or stale staging entries.
- Grokback's artifact index no longer receives Keel's generated pages through
  the mirror; updating Grokback to query Keel is a separate follow-up.

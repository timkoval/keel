# ADR 0018: Projects as owned product areas

- Status: Accepted
- Date: 2026-12-29
- Scope: project files, card tagging, `/v1/projects`, `keel project`, TUI `P`, `keel_project` / `propose_project`

## Context

Keel tracks a card from the ask to a merged pull request. The aim is that Keel tracks what a person owns after the merge too: releases, health, alerts, incidents. That work is grouped by product area, such as "Homepage event bus" or "My Salary", not by repo or service. One area spans several repos and services, and one service (plutus) can serve more than one area. Until now a project was only a free-text tag on a card (migration 010). Nothing said which repos and services the tag covered.

## Decision

- A project is a file, `<config_dir>/projects/<name>.toml`, in the same flat style as `config.toml`, with `[component.<name>]` tables for the running pieces. The file is the record. There is no table: the daemon reads the files on each use, so an edit applies without a restart, and a bad file is skipped and reported instead of stopping the daemon.
- A component names its observability `source` and keeps unknown keys for that plugin. Keel's core does not know any vendor, so each setup can plug in its own observability tools (InfraMind, OpenObserve, Kibana) later.
- Tagging order: an explicit tag, then the single matching project (a repo match or a title keyword; body keywords only break ties; a tie tags nothing), then the profile default. The daemon tags an untagged card each time `publish_card` runs, and checks every untagged card at start. Ops cards are not matched.
- An explicit clear is stored as `''`, so automatic tagging does not write over it (`state::set_project`). `NULL` means never tagged.
- `quick` is built in: untagged, cleared, and `quick` cards, meaning ops asks and small tasks.
- Reads go through the generic admin route (`GET /v1/projects`, `/v1/projects/<name>`), and the TUI reads the files directly. The postcard wire stays at version 7.
- Moving a card is a person's act: `POST /v1/items/<id>/project` requires the CLI surface. The chat's `propose_project` goes through the TUI confirm, like the other proposals.

## Consequences

- Phase 2 (release tracking) and phase 3 (observability plugins and monitors) attach to a project and its components without a schema change for the project itself.
- Each untagged card's publish reads the project files. These are a handful of small files.
- A repo listed in two projects tags its cards only when a title keyword breaks the tie.

## References

- `src/project.rs`, `src/daemon/projects.rs`, `state::set_project`
- docs/usage.md, "Projects"

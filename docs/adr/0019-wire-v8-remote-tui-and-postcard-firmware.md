# ADR 0019: Wire v8 remote TUI and postcard firmware transfer

- Status: Accepted
- Date: 2026-12-30
- Scope: wire v8, remote TUI transport, firmware manifest/chunk transfer

## Context

`keel tui` was local-only over the Unix socket, while `[remote]` already
provided authenticated postcard TCP for future clients and HTTP OTA routes
for Android APKs. Firmware flashing from a laptop (`prol`) against the host
(`ai`) needs both live TUI actions and multi-MB image transfer without an
inbound listener on the laptop.

## Decision

- `keel-wire` VERSION is 8. Append-only types add:
  - `Request::FirmwareManifest` / `Response::FirmwareManifest(FirmwareManifestSnap)`
  - `Request::FirmwareImage` / `Response::FirmwareChunk(FirmwareChunk)` with
    `FIRMWARE_CHUNK_MAX = 128 KiB` and sequential offset requests
  - `Request::StartPlan`, `Request::Waive`, `Request::SetProject` so the
    formerly admin-only TUI actions work over the same wire session.
- Remote TUI uses one `TAG_AUTH`-authenticated TLS/TCP wire connection
  (`--wire tls://host:7432`, token from flag/env/token-file/config `[client]`).
  `TAG_ADMIN` remains rejected on TCP. `View::Chat` remains local-only because
  it owns a local backend and chat bridge.
- Firmware manifest and image bytes travel only over wire v8; there are no
  firmware HTTP endpoints and no `--http` flag. A dedicated wire session on the
  flash background thread fetches chunks with retry, validates consistent
  size/SHA-256, and streams into a mode-0700 temporary directory.
- Existing APK OTA (`/v1/app/*`, `pair_ota`) and hosted-artifact HTTP routes
  remain for their existing surfaces.
- Wire v8 requires updating the `keel-android` companion codec and golden
  vectors; old v7 clients get `UnknownVersion(7)` and must upgrade alongside
  the daemon/TUI.

## Consequences

- One postcard transport covers remote TUI state/actions and firmware data.
- Framing stays under `FRAME_MAX` via fixed-size chunks and local SHA-256.
- Daemon, TUI, and companion binaries advance wire version together.

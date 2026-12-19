# ADR 0016: Remote postcard TCP and phone OTA

- Status: Accepted
- Date: 2026-12-18
- Scope: phone companion transport, auth handshake, APK OTA routes

## Context

The Android companion needs to talk to `keel serve` away from the host Unix
socket. The board HTTP port already sits behind Tailscale Serve, but it serves
HTML and same-origin forms. A phone also needs in-app APK self-update over the
same tailnet.

## Decision

- `keel-wire` VERSION is 7. Add `TAG_AUTH`/`TAG_AUTH_OK`, `AuthRequest`,
  `AuthOk`, `ProtoError::Unauthorized`, and append `Request::Reopen` and
  `Request::RetryJob`.
- `[remote]` is opt-in (`enabled = false` by default). When enabled, `keel serve`
  binds a dedicated postcard TCP listener (`wire_bind`, default
  `127.0.0.1:7432`) beside the HTTP document port. The first TCP frame must be
  `TAG_AUTH` within `AUTH_FRAME_MAX`; invalid tokens receive
  `ProtoError::Unauthorized` after a short delay, and the session then accepts
  `TAG_REQUEST` only. `TAG_ADMIN` is always rejected on TCP. Post-auth idle
  read timeout is 90 seconds and concurrent TCP sessions are capped at 16.
- A 32-byte hex token is written to `<data_dir>/remote.token` with mode `0600`
  (or supplied via `[remote] token` / `KEEL_REMOTE_TOKEN`). `keel pair` prints
  a terminal QR plus JSON pairing payload (`keel`, `name`, `wire`, `ota`,
  `token`); `--rotate` mints a new file token.
- Tailscale Serve terminates TLS for the binary listener:
  `tailscale serve --bg --tls-terminated-tcp=7432 tcp://127.0.0.1:7432`.
  Funnel is out of scope.
- The existing HTTP port adds Bearer-authenticated `GET /v1/app/latest` and
  streaming `GET /v1/app/apk` for the phone's in-app updater. APK metadata
  (versionCode/versionName from sibling `output-metadata.json`, SHA-256, size)
  is cached by path/mtime/size so a rebuilt APK is picked up without restarting
  `keel.service`.
- The Android app lives in the sibling `keel-android` repository with modules
  `:keel-wire` (Kotlin postcard codec and TLS client), `:keel-core` (board
  filtering/eligibility), and `:app` (Compose UI, QR pairing, calendar, OTA).
  Rust `keel-wire/vectors/v7/*.bin` are shared golden frames verified by Kotlin
  tests.

## Consequences

- Existing Unix-socket clients remain unauthenticated (owner-only `0600`),
  while remote TCP is authenticated and cannot use admin routes.
- `keel-wire` v7 and the daemon must be rebuilt together.
- Tailscale Serve is the security boundary for transport encryption; the token
  is still required for every TCP and OTA request.

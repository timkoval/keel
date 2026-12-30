# ADR 0031: macOS process identity and host support

- Status: Accepted
- Date: 2026-12-30
- Scope: Linux/macOS process identity, reaper portability, host service model

## Context

Keel runs as a local daemon on Linux (systemd user unit) and also on a developer macOS machine. The reaper needs to know whether a process group still has live members, distinguish zombies from running members, and compare process start identity without relying on Linux `/proc`.

## Decision

- Process identity lives behind `src/psinfo.rs` and is selected at compile time:
  - Linux reads `/proc/<pid>/stat` for start time (field 22, counting after `comm`), pgrp, and state, and scans `/proc` to detect zombie-only groups.
  - macOS uses libc `proc_pidinfo(PROC_PIDTBSDINFO)` / `proc_listallpids` and xnu `p_stat` values (`SRUN`, `SSLEEP`, `SZOMB`) for the same start time, pgrp, and zombie checks.
- The reaper treats an unreaped zombie as dead on both platforms, signals only process groups Keel spawned, and keeps the same lease/process-group semantics; platform differences stay in `psinfo.rs`.
- The systemd user unit is Linux-only. On macOS the operator runs `keel serve` directly; the rest of the CLI/TUI/daemon contract is unchanged. Platform-specific process tests are gated by `#[cfg(target_os = "linux")]` or `#[cfg(target_os = "macos")]`.

## Consequences

- Keel can run on macOS without a `/proc` shim or portability layer in the scheduler.
- Zombie and stale-pid handling behaves consistently across hosts, avoiding killing an unrelated reused pid.
- Linux retains the systemd user-unit deployment path; macOS uses a manually started daemon.
- Changes to process identity must update both platform modules; other daemon code stays platform-neutral.

## References

- PR #4 (`e969bf9`, port: read process identity without /proc on macOS).
- Code: `src/psinfo.rs`, `src/proc.rs`, `README.md` (User unit), `src/daemon/mod.rs`, `src/adapters/claude.rs`, `src/adapters/grok.rs`.
- Related: ADR 0001, ADR 0002.

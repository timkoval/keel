# ADR 0020: Built-in multi-MCU flasher and serial monitor

- Status: Accepted
- Date: 2026-12-30
- Scope: firmware profiles, flash tool adapters, local UART monitor

## Context

Keel needs to flash ESP8266 boards from a remote TUI laptop and later support
other MCUs without hardcoding one chip or running arbitrary plugins. Boards
also need a local minicom-style UART monitor for boot logs and debugging.

## Decision

- Build a generic flasher core inside Keel:
  - `DeviceProfile`/`FlashProfile` describe flash limits, protected ranges,
    parameters, named layouts, and a tool adapter ID.
  - A `FlashTool` adapter seam owns discovery, version probing, command
    construction, and streaming execution. ESP8266 is the first built-in
    profile (`app` and `full` layouts, protected Wi-Fi/config and RF ranges,
    DIO/40m/4MB-c1, `esptool` adapter). Future adapters (`openocd`,
    `dfu-util`, `avrdude`) fit the same seam without changing wire v8.
  - Server config uses `[firmware.<target>]` (`profile`, `app`, `sdk_dir`,
    `default_layout`) and optional `[firmware] default_target`. Manifest image
    IDs are unique per placement even when one SDK file is used twice
    (`blank-3fe000`/`blank-3ff000`). Both daemon and client validate empty
    files, duplicate IDs, overlaps, flash limits, and protected ranges; there
    is no erase command.
  - `pkgs.esptool` is provided by `devenv.nix`; discovery also supports an
    explicit `[client] esptool`/`KEEL_ESPTOOL`, `esptool.py`,
    `python3 -m esptool`, and a Nix fallback.
- Add a local minicom-style serial engine (`src/serial/`): shared port
  discovery and config, raw termios open with `dialout` guidance, background
  reader with bounded ring buffer, text/raw/hex views, timestamps, pause,
  clear, save log, search filter, line/raw send with EOL, DTR/RTS/reset
  controls, and exclusive `PortLock` shared with the flasher. Flashing closes
  an open monitor and can reopen it after completion.
- TUI adds `View::Flash` and `View::Serial` with background workers so
  `RpcWorker` keepalives continue during long operations. A single `M` modes
  menu lists Board, Projects, Calendar, Orchestrator chat, Flash, and Serial;
  `g`/`V` remain chat shortcuts, and card focus `F` stays fix-job.

## Consequences

- Device support grows by adding profiles/adapters, not one-off TUI code.
- Serial and flash cannot open the same port concurrently; handoff is explicit.
- Real hardware verification remains a manual step on the laptop with a
  connected board and `dialout` access.

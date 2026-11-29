# Changelog

The full notes of every version, with the installer and its SHA-256, are on the
[releases page](https://github.com/v94lere/solon/releases).

## 0.2.5 — 29 November 2026

- Local HTTPS addresses (`https://….solon.local`) work again (broken since 0.2.2).
- UDP published ports are relayed.
- A sleeping container is woken when another container calls it.

## 0.2.4 — 24 November 2026

- Docker commands no longer hang when the engine stops answering.

## 0.2.3 — 23 November 2026

- The never-sleep list accepts project and service names.
- The DNS relay also answers over TCP.

## 0.2.2 — 17 November 2026

- Fixes an engine that would not start again after an unclean shutdown.

## 0.2.1 — 1 November 2026

- The window and every screen are back, as they were in 0.1.18. Everything 0.2.0 added stays
  ([release notes](https://github.com/v94lere/solon/releases/tag/v0.2.1)).

## 0.2.0 — 31 October 2026

- The window was removed, leaving only the tray icon and the `solon` command (reverted in 0.2.1).
- New `solon` commands: `update`, `scan`, `shell`, `clone`, `import`.
- The tray icon starts with Windows.

## Earlier versions

0.1.0 to 0.1.18: see the [releases page](https://github.com/v94lere/solon/releases).

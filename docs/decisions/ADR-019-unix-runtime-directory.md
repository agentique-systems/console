# ADR-019: Unix runtime directory for the local endpoint — never under a world-writable parent

Status: Accepted (2026-11-14) · Spec: §7.1 transport table, §10.1 "Runtime" row, §6.3 (session host endpoints), §12.2 "IPC"

## Context

The spec puts the Unix socket in `$XDG_RUNTIME_DIR/console/` on Linux and in "a `0700` per-user
directory" on macOS. WP M0-01 first used `/tmp/console-<uid>/` on macOS and as the Linux
fallback. The reviewer showed that any local user can pre-create that name, after which the
daemon refuses to start (`InsecureDirectory`): confidentiality and integrity hold, availability
does not. The sticky bit of `/tmp` was assumed, not checked, and periodic `/tmp` cleaners may
remove a long-running daemon's socket.

## Decision

- **Linux:** `$XDG_RUNTIME_DIR/console/`; without it, `/run/user/<uid>/console/` if that
  directory exists; otherwise `$XDG_STATE_HOME/console/run/` (default `~/.local/state/console/run/`).
- **macOS:** the per-user temporary directory (`$TMPDIR`, the `_CS_DARWIN_USER_TEMP_DIR` location)
  plus `console/`.
- The directory is created `0700`. An existing directory with another owner or mode is
  **refused**, never repaired, because its contents can no longer be trusted.
- A path that does not fit `sun_path` (104 bytes on macOS, 108 on Linux) is an error, never
  truncated.
- Both the async and the blocking client verify the server's UID before sending anything.

## Rejected

- `/tmp/console-<uid>/`: pre-creation denial of service by another local user.

## Consequences

- No Console runtime file lives under a world-writable directory.
- Unverified on this machine (no macOS or Linux host): pending CI.
- The `$XDG_STATE_HOME/console/run/` fallback is an addition the spec (§7.1, §10.1) is silent on.
  Session hosts register under `<runtime>/hosts/<channel>` in the same directory (spec §6.3;
  `docs/progress/spikes/H.md`).

# ADR-018: Direct OS bindings for PTYs (no `portable-pty`)

Status: Accepted (2026-11-14) · Spec: §5.3, §6.6, §12.1 "PTY", §13.2 "Windows DLL loading"

## Context

Spec §12.1 asks to evaluate `portable-pty` against direct bindings for: maintenance, signal
handling, loading a side-by-side `conpty.dll`, and Job Object control. Scout findings
(2026-11-14, `portable-pty` 0.9.0, published 2025-02-11):

- It loads `conpty.dll` by bare name, which resolves through the DLL search order. Spec §13.2
  requires loading only from the install directory or System32.
- It passes creation flags `0x2 | 0x4` (resize quirk, win32-input-mode), which the current
  redistributable no longer defines (`conpty-static.h` lists only INHERIT_CURSOR and the
  glyph-width flags).
- It has no Job Object support and closes the pseudoconsole in `Drop`, so teardown order
  cannot be controlled. In-box `ClosePseudoConsole` before build 26100 blocks until the output
  pipe is drained, which matters on the Windows 10 22H2 baseline.

## Decision

`console-pty` binds the OS directly behind its own trait:

- **Windows:** the `windows` crate. `conpty.dll` is loaded by absolute path
  (`LoadLibraryExW` with `LOAD_WITH_ALTERED_SEARCH_PATH`, after `SetDefaultDllDirectories`), and
  its `Conpty*` exports are called through function pointers. Sessions are created with
  `STARTUPINFOEX` + `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` and placed in a per-session Job
  Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
- **Linux/macOS:** `rustix` (`openpt`/`grantpt`/`unlockpt`, `setsid`, process groups).

## Rejected

- `portable-pty`: the three points above each need a fork.

## Consequences

- More unsafe FFI in `console-pty`; every block carries a `// SAFETY:` comment and the crate is
  covered by the adapter contract tests (spec §14.1).

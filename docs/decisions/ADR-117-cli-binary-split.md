# ADR-117: The command line and the window are two programs

Status: Proposed 2026-11-23 (M3-10); the lead decided the names (M3 plan decision 10).
Spec: §6.1, §6.8, §9.2, §10.4, §13.3, §14.2, F-044
Code: `apps/console` (the command line, no GPUI), `apps/console-gui` (the window),
`crates/console-client/src/window.rs` (is a window open), `crates/console-platform/src/builds.rs`
(`UNHELD_PROGRAMS`), `xtask/src/hygiene/deps.rs` (the rule), `xtask/src/remote/{trial.rs,
scripts/trial.rs}` (the trial package)

## Context

Spec §6.1 names one `console` program for the window and the command line (`console ls`,
`console show`, `console runbook`, `console daemon status|stop`). Two requirements pull it apart:

- **§13.3:** on Windows the GUI is a Windows-subsystem program (no console window appears when
  it starts), and the CLI is a console-subsystem program "so `console ls` prints to the invoking
  terminal". A Windows program has exactly one subsystem. A Windows-subsystem `console show` run
  by PowerShell in a kernel returns at once and writes nowhere; the kernel's shell does not wait
  for it.
- **§9.2:** `console show` runs inside a WSL2 distribution as a Linux program. A program that
  links GPUI needs its display libraries (xkbcommon, fontconfig, Wayland/X11 client libraries),
  which a WSL2 distribution need not have (the M3-11 review, F10).

## Decision

1. **Two programs on every platform.** `console` is the command line: no GPUI (a hygiene rule,
   `deps.rs`: `console` must not reach `gpui*` or `console-ui`, tests included). `console-gui`
   is the window: the GPUI application, `console-ui`'s only caller. On Windows `console.exe` is
   a console-subsystem program and `console-gui.exe` a Windows-subsystem one
   (`#![windows_subsystem = "windows"]`, in every build).
2. **`console` without a command starts the window.** It starts `console-gui` from its own
   directory, detached as the daemon is (`console_platform::spawn`, spec §6.8: it outlives the
   terminal), passes the window's options on (`--channel`, `--data-dir`, `--connect-only`,
   `--no-daemon`, `--no-activate`, …), and returns at once. A desktop shortcut or a start menu
   entry names `console-gui` directly.
3. **`console runbook open` shows its notebook in the running window, or starts one.** The CLI
   imports the runbook and makes a view for it. A window holds a shared lock on
   `<data>/gui/window.lock` while it runs (`console_client::window`); when the lock is held the
   running window shows the view (it follows the workbench stream and shows a view another
   program made while it was connected), otherwise the CLI starts `console-gui --show-view <id>`.
4. **Builds.** The CLI holds its build in use while it runs (`builds::hold_current`), as the
   daemon and the session host do; the window does not yet, so `UNHELD_PROGRAMS` names
   `console-gui` instead of `console`. A trial package holds the four programs.

## Alternatives

- **One binary that attaches to its parent's console** (`AttachConsole(ATTACH_PARENT_PROCESS)`
  in a Windows-subsystem program). The shell does not wait for a GUI-subsystem program, so
  `console show` in a kernel would race the next prompt, its output would be interleaved with
  it, and a redirected `console ls > file` would get nothing. It also keeps GPUI in the program
  that must run inside WSL2. Rejected.
- **`consolew.exe` for the window** (the `python`/`pythonw` convention). Equivalent; the lead
  chose `console-gui` so that the name says what it is on every platform.
- **A per-binary feature in one package** (the window's dependencies behind a feature). Cargo
  resolves features per package, so a build of both programs would compile the CLI with GPUI in
  its dependency graph, and nothing could check that it stays out. Rejected for two packages.

## Consequences

- Starting `console.exe` by a double-click shows a console window for a moment; the window's
  shortcut names `console-gui.exe`.
- Tests that start the window start `console-gui` (the Linux driver, the smoke test, the
  end-to-end test); the Windows desktop drivers start `console.exe` through the desktop's shell,
  as a person does, and find the window by `console-gui`'s process.
- Spec §6.1 still lists one `console` process "GPUI application and the CLI"; this ADR asks for
  the row to name the two programs.

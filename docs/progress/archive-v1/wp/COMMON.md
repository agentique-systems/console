# Common facts for every work package (read once; part of every brief)

## Machine and toolchain

- Windows 10 Home 22H2 (build 19045), 12 cores, 16 GB RAM, about 33 GB free disk. **One build
  slot** shared by all workers: `cargo-slot` waiting for the slot is normal and can take many
  minutes while another worker builds GPUI. Do your reading, design, and editing while you wait.
- Rust **1.97.1** is pinned in `rust-toolchain.toml`. Edition 2024. Do not change the toolchain.
- Shells on this machine: `pwsh` 7.5, Windows PowerShell 5.1, `cmd`, Git Bash
  (`C:\Program Files\Git\bin\bash.exe`), `ssh.exe`. Not installed: zsh, fish, nvim, less, fzf.
- **WSL2 is not usable** right now (`wsl.exe` hangs). Do not call `wsl.exe`. Tests that need
  WSL2 or a missing tool print a visible skip reason and are listed in your report.
- No Linux or macOS machine exists. `cfg(unix)` code is **compile-checked only** (see gates).
  Write the unix implementation and its tests anyway: spec §11.1 rule 3 requires all three
  platforms in the same change. List unix tests in your report as "compile-checked, pending CI".

## Gates (run all; quote the result lines in your report)

```
cargo fmt --all --check
pwsh scripts/cargo-slot.ps1 clippy -p <crate> --all-targets -- -D warnings
pwsh scripts/cargo-slot.ps1 nextest run -p <crate>
pwsh scripts/cargo-slot.ps1 check -p <crate> --all-targets --target x86_64-unknown-linux-gnu
pwsh scripts/cargo-slot.ps1 check -p <crate> --all-targets --target aarch64-apple-darwin
```

- The last two apply to every crate without C dependencies or GPUI. If a cross check cannot
  work for your crate (for example bundled SQLite needs a C cross compiler), say so in the
  report with the error line; do not work around it.
- A hook blocks raw `cargo check|build|test|clippy|run|nextest|install|bench|doc`. Always use
  the wrapper. `cargo fmt`, `cargo metadata`, `cargo tree`, `cargo add`, `cargo deny` are fine.
- Never pass `--release`.
- Worktrees start from an old commit: `git merge main` first. If `xtask hygiene` then reports
  `scripts/cargo-slot:1: line-endings`, your working copy of that file is a stale CRLF copy
  (the index is LF): delete the file and `git checkout -- scripts/cargo-slot`. Nothing tracked
  changes.

## Workspace conventions

- `missing_docs` warns and clippy runs with `-D warnings`: **every public item needs a doc
  comment**, citing the spec section it implements. `clippy::undocumented_unsafe_blocks` is
  denied: every `unsafe` block needs a `// SAFETY:` comment.
- Dependencies: versions are in the root `[workspace.dependencies]`; use
  `dep = { workspace = true, features = [...] }` in your crate. If a crate you need is not
  listed there, add it to **your crate's** `Cargo.toml` with an explicit version and file a
  contract change request in your report so the lead can move it to the workspace table.
  Never edit the root `Cargo.toml`. If `Cargo.lock` changes, commit it.
- Errors: `thiserror` in libraries; `anyhow` only in binaries and tests. No `unwrap()` or
  `expect()` in library or daemon paths except on a proven invariant, with a comment.
- `tracing` with structured fields. Never log terminal output or secrets at info or above.
- OS-specific code (`cfg(windows)`, `cfg(unix)`, `cfg(target_os)`) is allowed only in
  `console-platform`, `console-pty`, `console-wsl`, and the GPUI crates (spec §11.1 rule 4).
- Keep paths short and file names lowercase; no symlinks; LF line endings.
- **Licences:** never copy or adapt GPL/AGPL code. In the Zed checkout only the `gpui*`,
  `sum_tree`, `collections`, `refineable`, `scheduler`, and `util`-style Apache-2.0 crates may be
  used as API references; `terminal`, `terminal_view`, and the editor crates are
  GPL-3.0-or-later. kitty and the Ghostty shell-integration scripts are GPL; Warp is AGPL.
  Check a crate's `license` field before reading it for implementation ideas.
- Stop every process you start. Test daemons and pipes use a unique channel name per test, for
  example `Channel::new(format!("t-{}", <random or pid+counter>))`.

## Contract crates on `main` (version C-0.1) — read them, never edit them

- `console-domain`: `ids` (UUIDv7 newtypes), `env` (`ExecEnv`, `EnvPath`, `LaunchSpec`),
  `session` (`SessionState`, `SessionEvent`).
- `console-protocol`: `pb` (generated from `proto/console/v1/ipc.proto`), `FrameCodec`
  (sans-I/O, 4-byte big-endian length prefix, 4 MiB default limit), `version::negotiate`,
  `handshake::{hello, accept_hello, hello_ack, check_ack}`, `Channel`, `RemoteError`.
- Decisions: `docs/decisions/ADR-010` (IPC), `ADR-012` (platforms), `ADR-016` (GPUI pin),
  `ADR-017` (toolchain and tooling), `ADR-018` (direct PTY bindings).

## Report

Write `docs/progress/wp/<WP-ID>.report.md` in the CLAUDE.md format (≤ 300 words), commit it on
your branch, and return the same text as your final message. Measurements are numbers with
units and conditions.

## The machine is in use by a person (binding)

The human works and plays on this PC while agents run. Therefore:

- **Never take focus or cover the screen.** Any window you open (the app, a demo, a test
  window) must start unfocused and off the primary display when a second display exists
  (`grid_demo` has `--display N --focus no`; give new tools the same switches), or minimized.
  Never call anything that activates a window, moves the mouse, or sends input.
- **Never capture the screen or other windows.** If you need an image, read your own window
  only (`PrintWindow` on your own HWND). Never use desktop or full-screen capture.
- **Keep real-window runs rare and short.** Use the headless test context for behaviour; do at
  most the real runs your brief names, then close the window. Reviewers do not launch GUI
  windows unless the lead's request says so.
- **Performance numbers taken while the machine is busy are indicative only.** Say so; do not
  present them as passing or failing a spec metric.
- Use unique file names in the shared scratchpad directory (other agents write there too).
- **Never tune anything against the machine's security software.** Microsoft Defender is
  active here and belongs to the person using the machine. Run a launch line or script as it
  is designed. If Defender (or any security software) refuses or flags something of ours
  (`Access is denied` on process creation, a detection in `Get-MpThreatDetection`): stop at the
  first refusal, try **no** variant to get past it, change no setting, add no exclusion, and
  report it to the lead with the exact command line and the detection name. Never run commit
  552e733 of the M1-06 branch or anything shaped like it (PowerShell with `-NoProfile` plus an
  inline text that loads profile files or creates a nested PowerShell object). ADR-008
  Amendment B.
- **Never override the machine's PowerShell execution policy** (lead, 2026-11-15). No
  `-ExecutionPolicy`/`-ep`, no `Set-ExecutionPolicy`, no `-EncodedCommand` in anything you
  write; the hygiene rule `policy-override` enforces it. **Your own shell runs with an inherited
  process-scope policy of `Bypass`** (the agent harness sets `PSExecutionPolicyPreference`), so
  a PowerShell your test starts inherits it and passes where the person's own terminal might
  not. A test or tool that starts PowerShell to prove something about the machine or the
  product removes `PSExecutionPolicyPreference` from the child's environment, so it runs under
  the machine's real policy (here: `RemoteSigned` for the current user), and prints `SKIP` with
  PowerShell's message when the policy refuses. A test that deliberately measures behaviour
  under a *stricter* policy (`Restricted`, `AllSigned`) may pass that switch, with a comment
  saying so, as an explicit hygiene allow-list entry.
- **Never generate synthetic load.** No busy-loop processes, stress tools, or "background load"
  to provoke a flaky test: the machine is shared with a person and with every other agent's
  builds and timing-sensitive tests (18 leaked busy loops held 11 of 12 cores for 90 minutes
  on 2026-11-14 and failed other packages' tests). Reproduce under the load that is already
  there, or raise the iteration count.
- **A process you start must be one you can stop.** `pwsh` on this machine is a launcher shim:
  `Start-Process pwsh … -PassThru` returns the shim's ID, and stopping that leaves the real
  `dotnet pwsh.dll` child running. Start helpers from a test (which holds the child handle or a
  Job Object), or start `powershell.exe` (a real executable), and verify by command line that
  nothing of yours is left before you report.
- **Never act on a process you did not start.** Terminate, signal, or suspend only a process
  your test created and still holds a handle to, or the members of a Job Object your test
  owns. Never kill by name, by a PID read from output or a file, or by walking parent links in
  the process table: process IDs are reused, and a walk has already matched a program of the
  person using this machine (WP M1-06). Read-only walks must check that a child is not older
  than its parent and hold the parent's handle open while looking. Never generate console
  control events or signals on a console or process group you share with anything else.

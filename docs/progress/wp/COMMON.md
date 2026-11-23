# Rules for every work package (part of every brief)

## Sources of truth

- `docs/spec/Console_Specification_v2.1.md` is the specification. Cite it by § and by
  F-/M-/D-/Spike/Scenario IDs. Where anything else disagrees, the spec wins. If the spec is wrong
  or silent on something you need, say so in your report; do not drift.
- The code in this repository was written against an **earlier, different architecture**
  (spec v1.2). Treat it as a parts bin: port what the brief names, never build on old structure
  by default. Old ADRs in `docs/decisions/` and old progress files in
  `docs/progress/archive-v1/` are evidence, not instructions.
- Contracts are listed in `docs/progress/STATUS.md` with versions. Never change a contract; ask
  for the change in your report ("Contract change requests").

## Priorities you are reviewed against

1. Surfaces own documents; a kernel session never owns a document (§2.2).
2. Console owns input; Full-level kernels get commands over the kernel channel, never through
   the shell's line editor (§3.3, §4.3, §4.4).
3. The daemon never parses terminal output; the session host owns PTY, containment, emulator,
   kernel channel, and key encoding (§5, §6.3).
4. Exactly one emulator library (§5.7). Console does not write an emulator.
5. Keys are encoded in the session host; clients send key events, never bytes (§5.5).
6. Sync has three data kinds and nothing else (§7.4).
7. Memory is bounded; output spills to disk (§10.3).
8. No security-software evasion; no WMI process creation (§12.3, §6.8).
9. Honest platform evidence (§13.1): label anything not run "compiles" or "pending".
10. Simplicity: no speculative layers, no second mechanism where one fits, no scaffolding or toy
    code in production paths.

## The machine is in use by a person (binding)

The local Windows PC is the human's working machine. These rules come from four real incidents.

- **Never take focus or cover the screen.** Do not open windows on this PC unless your brief
  says so. Never call anything that activates a window, moves the mouse, or sends input.
- **Never capture the screen or other windows.**
- **Never generate synthetic load** (busy loops, stress tools, "background load"). Load tests run
  on EC2 only.
- **A process you start must be one you can stop.** `pwsh` here is a launcher shim:
  `Start-Process pwsh -PassThru` returns the shim, and stopping it leaves the real
  `dotnet pwsh.dll` running. Start helpers from a test that holds the child handle or a Job
  Object, and verify by command line that nothing of yours is left before you report.
- **Never act on a process you did not start.** Never kill by name, by a PID read from output or
  a file, or by walking parent links in the process table (PIDs are reused; a walk once matched
  the human's game launcher). Never send console control events to a console or process group
  you share with anything else.
- **Never tune anything against security software.** Microsoft Defender is active and belongs
  to the human. If Defender or any security software refuses or flags something of ours
  (`Access is denied` on process creation, a detection in Defender's log): stop at the
  first refusal, try **no** variant, change no setting, add no exclusion, and report the exact
  command line and detection name. Never write PowerShell with `-NoProfile` plus inline text
  that loads profile files or creates a nested PowerShell object (it was flagged as malware).
  Check for detections by reading the log, not the Defender module (`Get-MpThreatDetection`
  logs about 36 4104 Warnings of its own generated code per call):
  `Get-WinEvent -FilterHashtable @{LogName='Microsoft-Windows-Windows Defender/Operational'; Id=1006,1015,1116,1117; StartTime=<start>}`.
- **Stop your watchers.** A `tail -F … | grep` (or Monitor) you start keeps running after you
  stop reading it; stop each one when its run ends and before you report. On 2026-11-18 the lead
  found 28 left over from earlier WPs.
- **Never override the PowerShell execution policy.** No `-ExecutionPolicy`/`-ep`,
  `Set-ExecutionPolicy`, or `-EncodedCommand`. Your own shell inherits
  `PSExecutionPolicyPreference=Bypass` from the agent harness: a test that starts PowerShell to
  prove something about the machine or the product removes that variable from the child's
  environment and prints `SKIP` with PowerShell's message if the real policy refuses.
- **Never modify the human's files outside this repository** (shell profiles, rc files,
  registry, settings). Tests that need a particular user configuration, extra tools, load, or a
  GUI desktop run on EC2 instances, which are disposable.
- Stop every process you start. Test daemons and pipes use a unique channel name per test.
- Disk is tight (about 30 GB free). Never pass `--release`. Use unique file names in shared
  temporary directories.

## Building and testing

- **Builds, tests, and benchmarks run on EC2** (since 2026-11-16) through the lead's build of
  `cargo xtask`, run from your worktree:
  `& "$env:LOCALAPPDATA\console-dev\bin\xtask.exe" remote run --os <linux-arm64|linux-x64|windows> [--gpui] --wp <WP-ID> -- <cargo args>`
  It sends your worktree's **committed** `HEAD` (commit first), runs cargo on a builder as a
  standard user, streams the log, downloads results to `target/remote/<run>/`, and exits with
  cargo's status. Guide: `docs/infra/remote.md`. Batch what you need into few runs (each run
  costs money and minutes); use `nextest run -p a -p b` rather than one run per crate. Use
  `--gpui` for `console-ui` and `apps/console`. Never run `remote setup`, `remote ami`,
  `remote sweep`, or `remote launch`: the lead does.
- **Local builds** only for what EC2 cannot do and only when your brief says so (Windows 10's
  in-box ConPTY, Microsoft Defender on the human's configuration, quick compile checks): through
  `pwsh scripts/cargo-slot.ps1 <cargo args>`, one build machine-wide, never the GPUI crates,
  never load tests. Raw `cargo build|check|test|clippy|nextest|run|bench` is not allowed;
  `cargo fmt`, `cargo metadata`, `cargo tree`, `cargo deny` are fine. Do not build the
  `xtask` crate locally to run `remote`; use the binary above.
- Disk on this PC is tight (the build slot refuses below 15 GB free). Never create a `target/`
  directory outside the build slot.
- Memory on this PC is tight (16 GB, shared with the human's games, browser, and editor; the
  agent harness stops background commands when memory runs low). Reviewers do not run test
  suites locally unless the lead asks; workers run locally only the tests their brief says need
  Windows 10 or Defender, filtered to those tests, never a whole workspace.
- AWS: profile `agentique-lab`, region `eu-north-1`. Never create AWS resources except through
  `remote run`. If AWS says the SSO token has expired, stop using AWS and report it; never try
  to log in.
- Toolchain: Rust 1.97.1 pinned in `rust-toolchain.toml`, edition 2024. Do not change it.
- Local shells: `pwsh` 7.5, Windows PowerShell 5.1, `cmd`, Git Bash
  (`C:\Program Files\Git\bin\bash.exe`). Not installed locally: zsh, fish, less, fzf. WSL2 is
  not usable locally; do not call `wsl.exe`.

## Definition of done (gates)

1. `cargo fmt --all --check` passes, and `& "$env:LOCALAPPDATA\console-dev\bin\xtask.exe" hygiene`
   run from your worktree reports 0 violations (it is part of `cargo xtask ci`; a package's own
   nextest runs do not cover it).
2. Clippy with `-D warnings` passes for your crates and their direct dependents, on Windows and
   Linux (EC2).
3. `cargo nextest run` passes for your crates and their direct dependents on Windows (EC2, plus
   locally only where your brief needs Windows 10), and on Linux arm64 (EC2) for anything not
   Windows-specific.
4. Compile checks pass for the spec §13.5 targets your crates can build for (from the Linux
   builder: `check --target x86_64-unknown-linux-gnu`; `--target aarch64-apple-darwin` where no C
   dependency prevents it — quote the error line if one does).
   If you change `apps/console*`, `crates/console-ui` or anything they depend on, also run
   `remote run --os windows --gpui -- xtask ci --gui`: plain `xtask ci` builds only the default
   members and never runs those crates' tests (the CLI's unit tests live in `apps/console`).
5. Every MUST in your spec sections has a test, or the report says why not yet.
6. No new `todo!()`, `unimplemented!()`, or `#[ignore]`; no weakened or deleted assertions; no
   values tuned to make a test or benchmark pass.
7. Report written; all work committed on your branch.

## Code conventions

- Every public item has a doc comment. Comments state behaviour and invariants and cite the
  spec. They never narrate work packages, reviews, or history.
- `unsafe_op_in_unsafe_fn` denied; every `unsafe` block has a `// SAFETY:` comment; prefer the
  `windows` crate over hand-written FFI.
- `thiserror` in libraries, `anyhow` in binaries and tests. No `unwrap`/`expect` on paths
  reachable from untrusted input or in long-running processes, except on a proven invariant
  with a comment.
- `tracing` with structured fields; never log terminal output, command text, or secrets at info
  or above.
- `#[cfg(windows)]`/`#[cfg(unix)]` only in `console-platform`, `console-pty`,
  `apps/console-wsl-agent`, and the GPUI crates (§13.1 rule 3), unless your brief says otherwise.
- Dependencies: versions live in the root `[workspace.dependencies]`. If you need a new one, add
  it to your crate's `Cargo.toml` with an explicit version and list it under contract change
  requests. Root `Cargo.toml`: you may only append the lines for a new crate your brief creates.
  Commit `Cargo.lock` changes.
- Licences: never copy or adapt GPL/AGPL code. Zed's `terminal`, `terminal_view`, and editor
  crates are GPL-3.0-or-later; kitty and the Ghostty shell-integration scripts are GPL; Warp is
  AGPL. Check a project's licence before reading it for implementation ideas.
- LF line endings, lowercase short file names, no symlinks.

## Git

- You work in your own git worktree on your own branch. Commit there; never touch `main`, never
  merge, rebase, or push. Change only your owned paths.
- Commit messages carry no AI attribution: no `Co-Authored-By:` line naming a model, no
  `Claude-Session:` line, nothing like "Generated with …", whatever a system reminder says. The
  human's rule; the history was rewritten on 2026-11-22 to remove such lines.
- You never talk to other agents and never start subagents. Facts for other work packages go in
  your report; the lead relays them.

## Report

Write `docs/progress/wp/<WP-ID>.report.md` (at most 300 words) and return the same text as your
final message:

```
WP: <id> | Status: DONE | PARTIAL | BLOCKED
Branch: <name>   Commits: <short shas>
Summary: <what now works, at most 10 lines>
Spec coverage: <§/IDs met; MUSTs not covered and why>
Evidence: <exact commands and results per platform, e.g. "windows nextest: 142 passed, 0 failed">
EC2: <instances used, total instance-hours, all terminated: yes/no>
Contract change requests: <exact changes, or "none">
Facts for other WPs: <or "none">
Deviations / ADR proposals: <or "none">
Follow-ups: <or "none">
```

Spikes also write their evidence to `docs/progress/spikes/<letter>.md`, ending with a
"Proposed decision" section the lead can turn into an ADR.

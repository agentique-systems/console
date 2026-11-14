# Console: project rules for Claude Code

Console is a Rust + GPUI terminal-born development environment. **Windows is the primary platform** (MSVC toolchain, ConPTY, named pipes, PowerShell). Code stays platform-neutral behind adapters, as the spec requires.

- **Spec (source of truth):** the single Markdown file in `docs/spec/`. Cite it by § and by F-/M-/Scenario/Spike IDs.
- **Decisions:** `docs/decisions/ADR-*.md`.
- **Progress:** `docs/progress/STATUS.md`.
- **Work-package briefs and reports:** `docs/progress/wp/`.

## Resource rules (MANDATORY: limited disk and RAM)

- **Never run `cargo` directly for build, check, test, clippy, run, bench, doc, nextest, fuzz, or install.** Always use the slot wrapper:
  - PowerShell tool: `pwsh scripts/cargo-slot.ps1 check -p console-blocks`
  - Bash tool (Git Bash): `scripts/cargo-slot check -p console-blocks`

  A hook blocks raw heavy cargo calls in both shells. `cargo fmt`, `cargo metadata`, `cargo tree`, `cargo add`, and `cargo --version` are allowed directly.
- The wrapper waits for a free build slot, uses a shared per-slot target directory, and caps jobs and test threads. Waiting for a slot is normal; don't try to work around it.
- Scope every build with `-p <crate>`. Prefer `check` over `build`. Test only the crates you changed plus their direct dependents.
- The workspace `default-members` excludes the GPUI crates (`console-ui`, `console-render`, `apps/console`). Build them only with an explicit `-p` when your work package needs them.
- No `--release` builds. The wrapper refuses them unless the lead sets `CONSOLE_ALLOW_RELEASE=1` for packaging.
- Don't vendor dependencies, download toolchains or SDKs, or add heavy dependencies without justification in your report.
- Fuzzing and benchmarks are time-boxed: `-max_total_time=300 -rss_limit_mb=1024` unless your brief says otherwise.
- Don't leave GUI apps, daemons, or servers running. Stop every process you start (`Stop-Process`). Test daemons use a unique pipe name per test.
- If the wrapper reports low disk, run `pwsh scripts/disk-gc.ps1` and retry once. If disk is still low, stop and report `BLOCKED`.

## Windows specifics

- Keep paths short. Don't create deep nested directories, because the Windows path-length limit still bites some tools.
- Line endings are normalized by `.gitattributes`. Shell-integration scripts for bash and zsh MUST stay LF.
- Tests that need POSIX-only features (POSIX PTY, signals) use `#[cfg(unix)]` and still compile on Windows. Windows-only code uses `#[cfg(windows)]`. Keep both sides compiling. The lead periodically runs a Linux target check (`check --target x86_64-unknown-linux-gnu`).

## Collaboration model (hub and spoke)

- The **lead is the only hub.** Subagents never coordinate with each other directly and never spawn subagents.
- **Everything you need is in your brief:** `docs/progress/wp/<WP-ID>.brief.md`. Before reporting, write your report to `docs/progress/wp/<WP-ID>.report.md` on your branch, then return the same report as your final message.
- **Modify only your owned paths.** For a change outside them, especially in `console-domain`, `console-protocol`, root `Cargo.toml`, or scripts, write a **Contract change request** in your report and continue with a local workaround if possible. The lead applies contract changes on `main` and relays them to every affected worker.
- If the lead sends you a message mid-task (a contract update, a reviewer finding, or a scope change), apply it before continuing. Run `git merge main` in your worktree when the lead says `main` has changed.
- New dependencies go in `[workspace.dependencies]` with `dep.workspace = true`. Licenses must pass `cargo deny`; no AGPL or GPL.
- Commit on your branch with conventional messages. Never push, never touch `main`, never merge into `main`.

## Engineering standards

- Rust edition 2024, toolchain pinned in `rust-toolchain.toml` (stable, MSVC host on Windows).
- `#![deny(unsafe_op_in_unsafe_fn)]`. Every `unsafe` block, including Win32 FFI, gets a `// SAFETY:` comment. Prefer the `windows` crate over hand-written FFI.
- Errors: `thiserror` in libraries, `anyhow` only in binaries and tests. No `unwrap()`/`expect()` in daemon or library paths except on proven invariants, with a comment.
- Use `tracing` with structured fields. Never log terminal output or secrets at info level or above.
- Domain and protocol crates have no GPUI and no I/O. UI crates never touch PTYs or VT-library internals.
- Prefer simple, explicit code. No speculative generality beyond the current milestone. Public items get doc comments that cite the spec section they implement.

## Testing

- Write tests first or alongside the code: unit tests, plus `proptest` for state machines and trees, plus `integration-tests/` for behavior across crates. Run them with `pwsh scripts/cargo-slot.ps1 nextest run -p <crate>`.
- Every MUST in your spec sections needs a test, or a note in your report explaining why it can't be tested yet.
- **Never** weaken assertions, delete failing tests, add `#[ignore]`, or hard-code values to pass a test or benchmark. If you are blocked, report `PARTIAL` or `BLOCKED` with evidence.
- GPUI tests use the headless test context.

## Definition of done (per work package)

All of the following, with output quoted in your report:
1. `cargo fmt --all --check` passes.
2. `pwsh scripts/cargo-slot.ps1 clippy -p <crates> --all-targets -- -D warnings` passes.
3. `pwsh scripts/cargo-slot.ps1 nextest run -p <crates>` passes, including the tests required by your brief.
4. No new `todo!()`, `unimplemented!()`, or `#[ignore]` in owned paths (unless your brief allows it).
5. The report file is written, all work is committed on your branch, and the worktree is clean.

## Subagent report format (≤ 300 words; file + final message)

```
WP: <id> | Status: DONE | PARTIAL | BLOCKED
Branch: <name>   Worktree: <path>   Commits: <short shas>
Summary: <≤10 lines, what now works>
Spec coverage: <§ / F-ids implemented; MUSTs not covered and why>
Evidence: <exact gate commands + results, e.g. "nextest: 142 passed, 0 failed">
Contract change requests: <exact type/signature/message changes needed, or "none">
Messages for other WPs: <facts other workers need (lead relays), or "none">
Deviations / ADR proposals: <or "none">
Follow-ups: <or "none">
```

## Workspace setup (lead, M0)

Root `Cargo.toml` MUST include the following, which saves disk and RAM:

```toml
[workspace]
resolver = "3"
members = ["apps/*", "crates/*"]
default-members = [ # everything except the GPUI crates and apps/console
]

[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = false
opt-level = 1

[profile.release]
lto = "thin"
strip = "debuginfo"
```

Also add:
- `deny.toml` (license allowlist)
- `rustfmt.toml`
- `.config/nextest.toml` (a `ci` profile with `fail-fast = false`)
- `.gitattributes` (`* text=auto`, `*.sh text eol=lf`, `*.zsh text eol=lf`, `*.bash text eol=lf`)
- `.gitignore` (`target/`, `.console-dev/`, `.claude/worktrees/`)

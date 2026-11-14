# Console × Claude Code kit — Windows setup

## What's here

| Path | Purpose |
|---|---|
| `KICKOFF_PROMPT.md` | The orchestrator prompt. Paste it as the first message of the lead session. |
| `CLAUDE.md` | Rules every session and subagent loads automatically: resources, Windows specifics, the hub-and-spoke protocol, definition of done, report format. |
| `.claude/agents/` | Five subagents, all on `fable`: `crate-implementer`, `ui-implementer`, `test-hardener` (each in its own worktree), `reviewer` (read-only), `scout` (read-only research). |
| `.claude/settings.json` | Subagent caps (12 concurrent, no nesting), permissions, hooks for both the Bash and PowerShell tools. |
| `.claude/hooks/guard.ps1` | Blocks raw heavy `cargo` calls and deletion of shared caches. |
| `.claude/hooks/session-context.ps1` | Injects resources and progress status at session start and after compaction. |
| `scripts/dev-env-probe.ps1` | Sizes `slots`/`jobs`/`workers` from your RAM, CPU, and disk. |
| `scripts/cargo-slot.ps1` | Cargo wrapper: named-mutex build slots, a shared target dir per slot, disk guard. `scripts/cargo-slot` is the Git Bash shim. |
| `scripts/disk-gc.ps1`, `scripts/ci-gate.ps1` | Safe disk reclaim; integration gate. |
| `docs/spec/` | **Put your spec file here** (exactly one `.md`). |

## Prerequisites (one-time; some need Administrator rights)

1. **PowerShell 7** (`winget install Microsoft.PowerShell`). The hooks call `pwsh`. Without it, hooks silently don't run.
2. **Git for Windows** (`winget install Git.Git`). Also enable long paths: `git config --global core.longpaths true`.
3. **Visual Studio 2022 Build Tools** with the "Desktop development with C++" workload and a Windows 11 SDK. Required by the MSVC Rust toolchain and GPUI.
4. **Rust** via rustup (`winget install Rustlang.Rustup`), default host `x86_64-pc-windows-msvc`. Also run `rustup target add x86_64-unknown-linux-gnu`; it's used only for `check` of the platform-neutral crates.
5. **Strongly recommended: a Dev Drive** (Settings → System → Storage → Disks & volumes → Create Dev Drive). Put the repo and the build cache on it, and set `CONSOLE_DEV_CACHE=D:\console-dev` (your Dev Drive letter) before probing. Defender scanning of Rust build output otherwise slows builds dramatically. If you can't use a Dev Drive, add Defender exclusions for the repo, `%USERPROFILE%\.cargo`, and the cache folder.
6. Optional: enable Win32 long paths (Administrator): `New-ItemProperty HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem -Name LongPathsEnabled -Value 1 -PropertyType DWord -Force`.

## Start

```powershell
# in an empty folder on the Dev Drive
# copy the kit contents here, then put your spec in docs\spec\
git init -b main; git add -A; git commit -m "chore: claude kit + spec"
pwsh scripts/dev-env-probe.ps1          # check the numbers; override e.g. $env:SLOTS=1; $env:WORKERS=4
claude --permission-mode auto           # then paste KICKOFF_PROMPT.md
```

To resume later: `claude --continue`. The SessionStart hook re-injects STATUS.md.

## Tuning

- **Less RAM or disk:** `$env:SLOTS=1`, a lower `$env:JOBS`, and raise `$env:MIN_FREE_GB`, then re-run the probe.
- **More machine:** `slots` up to 3. `workers` defaults to 3× slots, up to 8. Raise `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` in `.claude/settings.json` if you set `workers` above 8.
- **Cost:** every subagent uses `model: fable`. Effort is `high` for the code-writing agents and the reviewer, and `medium` for `scout`.

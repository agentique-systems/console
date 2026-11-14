# Console × Claude Code kit — setup

## What's here

| Path | Purpose |
|---|---|
| `KICKOFF_PROMPT.md` | The orchestrator prompt. Paste it as the first message of the lead session. |
| `CLAUDE.md` | Project rules every session and subagent loads automatically: resources, standards, definition of done, report format. |
| `.claude/agents/` | Four subagents: `crate-implementer`, `ui-implementer`, `test-hardener` (each in its own worktree), and `reviewer` (read-only). |
| `.claude/settings.json` | Subagent caps, permission allow/deny lists, hooks. |
| `.claude/hooks/guard-bash.sh` | Blocks raw heavy `cargo` calls and deletion of shared caches. |
| `.claude/hooks/session-context.sh` | Injects resources and progress status at session start and after compaction. |
| `scripts/dev-env-probe.sh` | Sizes `SLOTS`/`JOBS`/`WORKERS` from your RAM, CPU, and disk. |
| `scripts/cargo-slot` | Cargo wrapper: bounded build slots, a shared target dir per slot, disk guard. |
| `scripts/disk-gc.sh`, `scripts/ci-gate.sh` | Safe disk reclaim; integration gate. |
| `docs/spec/Console_Specification_v1.1.md` | The spec. |

## Start

1. Copy the contents of this kit into an empty directory and run `git init -b main && git add -A && git commit -m "chore: claude kit"`.
2. Requirements: `git`, `rustup` (stable), `jq` (or `python3`). Optional on Linux: `mold` or `lld` (faster linking, lower RAM). `cargo-nextest` and `cargo-deny` are installed by the lead in its first steps.
3. Optional: edit `<pre_decided>` in `KICKOFF_PROMPT.md`, for example to set the license.
4. Run `scripts/dev-env-probe.sh` once and check the numbers. Override them with, for example, `SLOTS=1 JOBS=4 WORKERS=3 scripts/dev-env-probe.sh`.
5. Start a long-lived session (inside `tmux` so it survives disconnects):
   ```bash
   claude --permission-mode auto
   ```
   Then paste the full contents of `KICKOFF_PROMPT.md`. To resume later: `claude --continue`.

## Tuning

- **Less RAM or disk:** set `SLOTS=1`, lower `JOBS`, and set `WORKERS=2`. Raise `MIN_FREE_GB` to stop builds earlier.
- **More machine:** `SLOTS` up to 3 and `WORKERS` up to 6. Raise `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` in `.claude/settings.json` if you go higher.
- **Cost versus quality:** every agent uses `model: opus`, `effort: high`. To cut cost, switch `test-hardener` to `sonnet`. For the hardest work packages (VT adapter, segmentation, mux), you can raise the implementer's effort to `xhigh`.
- **Shared caches** live in `~/.cache/console-dev` (one target dir per slot). Override with `CONSOLE_DEV_CACHE` before probing.

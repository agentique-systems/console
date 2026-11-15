# Console — status

Spec: `docs/spec/Console_Specification_v2.0.md`. Rules for workers: `docs/progress/wp/COMMON.md`.
History of the earlier architecture (spec v1.2): `docs/progress/archive-v1/` (removed at M0 exit).

## Milestone

**M0 — Foundations and spikes** (spec §17), started 2026-11-15.
Exit: every spike has a recorded result and decision; a fresh Windows machine with the
documented prerequisites can clone, build, test, and run a dev instance; `remote status` shows
nothing running.

## Settings

| Setting | Value |
|---|---|
| AWS profile / region | `agentique-lab` (SSO) / `eu-north-1` (cheapest EU region on 2026-11-15) |
| Budget | $150/month, AWS budget `console-build-farm` (tag `Project=console`), alerts 50/80/100 %; stop launching at $120 |
| Max EC2 instances / code-writing agents | 6 / 8 |
| Pushing to GitHub | Not authorised |
| Local builds | Bootstrap period only: one at a time through `scripts/cargo-slot.ps1`, no GPUI crates (human, 2026-11-15) |

## Contracts

| Version | Contents | State |
|---|---|---|
| C-2.0 | domain (§2), client protocol (§7), host protocol (§6.3) | being written (M0-02) |
| K-0 | kernel channel messages (§4.3) | being written (M0-04, Spike K) |

## Work

| WP | Title | Model | Depends | State |
|---|---|---|---|---|
| M0-01 | Salvage audit (read-only) | opus | — | **merged** (2a3e244): `docs/progress/salvage.md`, deletion order S1–S14 |
| M0-02 | Contracts: domain, client and host protocols, codec benchmark | opus | — | review 1: CHANGES_REQUIRED (host credit could block control; resume after daemon restart could re-run a handed-over run; validation gaps); fix round 1 running |
| M0-03 | `cargo xtask remote`: EC2 build farm, images, guardrails | opus | — | dispatched |
| M0-04 | Spike K: kernel loops, kernel channel, contract suite | opus | — | round 1 PARTIAL: PowerShell 7 and 5.1 **Full** (via `PSConsoleHostReadLine`, 21/21 contract tests, Defender clean, M-05 p50 0.3–1 ms indicative); Git Bash **Prompt** (MSYS2 cannot open inherited handles; only named pipes). Round 2 running: close channel inheritance to child programs (rebind). Pending: Linux bash/zsh/fish/pwsh, EC2 Windows policies and configs; then independent review |
| M0-05 | Spike V: emulator library | opus | — | round 1 PARTIAL: libghostty-vt 58/59 vs alacritty 55/59, far less memory, parser 9× faster, but output path 23 MiB/s (per-cell FFI). Lead: libghostty-vt provisionally, if bulk row read fixes the output path and Linux passes. Round 2 running (bulk read, XTVERSION). Then independent review of the FFI layer |
| M0-06 | Spike E part 1: ConPTY fidelity | opus | — | **merged** (dbe9786), PARTIAL as planned: pinned ConPTY passes every §5.8 case; marker = `OSC n ; ASCII ST`; pending: kernel suite through both builds (after M0-04), EC2 in-box run |
| M0-07 | Retire the WMI broker (S1) and `console-wsl-host` (S2); WMI hygiene rule | opus | M0-01 | **merged** (ac7d784) after review APPROVE_WITH_FOLLOWUPS and fix round 1; follow-ups folded into M0-09 |
| M0-08 | Store skeleton: C-2.0 schema, output chunks, line index, crash safety | opus | M0-02, M0-07 | briefed |
| M0-09 | Daemon and client core on C-2.0; retire v1 runtime (S7, S9, client S10) | opus | M0-02, M0-07, M0-03 | briefed |

Facts for every brief:
- Agent shells on the local PC run **elevated** (High integrity); SSM runs as SYSTEM on EC2.
  Evidence about jobs, DACLs, peer checks, and detachment counts only when run as a standard
  user (§12.4). M0-03 adds standard-user execution on builders.
- Agent worktrees are created from `origin/main` (`bb02d37`, the v1 briefs): every new agent
  first fast-forwards its branch to local `main`.

Next (not yet briefed): workspace layout per §14 and retirements (after M0-01), store skeleton
(after M0-02), Spike H (after M0-02, M0-03), Spike I (after the Windows image and a desktop
session), daemon skeleton with autostart and detachment, pinned GPUI window, benchmark harness,
`cargo xtask ci` on EC2, fresh-machine check.

## Open questions for the human (default taken meanwhile)

1. Spec §21 product decisions. Default: the spec's proposed answers; licence stays
   `MIT OR Apache-2.0` as in `Cargo.toml`; elevated profiles after the beta security review;
   minimum OS Windows 10 22H2, macOS 13, Linux glibc baseline set in M0.
2. Spec clarifications where the spec is silent (default: adopt; recorded in ADRs): output line
   indexes count 16 KiB segments that carry a "continues" flag (§7.4, bounded memory §10.3);
   background and startup output are fetched by cell (§7.4); malformed requests are answered
   `Unsupported` (§7.3 has no "invalid" code); insert, move, and submit carry no revision
   (§7.3 "where they edit"); rows erased by ED 2 before scrolling off are not run output, a
   "cleared here" marker is (§5.3).
3. Spec changes from Spike K (need the human's approval; default meanwhile: proceed as proposed):
   Git Bash and other MSYS2/Cygwin shells on Windows run at **Prompt** level (add to §13.6);
   §4.3 gains `init` (host → shell) and an in-band hello marker so startup output ends at a
   byte position, and `rebind` (fresh non-inheritable channel handles on Windows); the kernel
   adds each run's text to the shell's history itself; type-ahead is counted in the start
   marker; `Interrupted` is decided by the host.

## EC2 resources alive

None (checked all regions 2026-11-15 17:45 UTC: no instances, volumes, snapshots, images,
Elastic IPs, NAT gateways, spot requests, or buckets).

## Cost

| Date (UTC) | Console month-to-date | Account month-to-date | Note |
|---|---|---|---|
| 2026-11-15 | $0.00 | $195 (incl. tax) | Account spend is earlier, non-Console usage (a c7a.8xlarge, ~85 h, gone); the human's own $100 budget is already exceeded by it |

Spot choice 2026-11-15: Linux arm64 c7g.4xlarge $0.0685/h; Windows m6i.2xlarge $0.409/h.

## Gates on main

| Commit | Where | Result |
|---|---|---|
| ac7d784 (M0-06 + M0-07) | Windows 10 local (slot) | fmt ok; hygiene 0 violations; clippy `-D warnings` ok for console-pty, -platform, -client, consoled, integration-tests, xtask; nextest 1148/1148 passed (job cases print visible SKIPs inside cargo's job) |

# Console — status

Spec: `docs/spec/Console_Specification_v2.1.md`. Rules for workers: `docs/progress/wp/COMMON.md`.
History of the earlier architecture (spec v1.2): `docs/progress/archive-v1/` (removed at M0 exit).

## Paused 2026-11-16 evening (human's request) — resume here

Nothing new started after the pause request. Spike V's final round hung overnight waiting on a
dead background run (no hand-back); the lead stopped it 2026-11-17 07:40 — its round-5 code is
committed on its branch (e1b368a, 2c320d3; `V.md` edit uncommitted), the memcheck evidence
(item 4) is missing. EC2 verified 2026-11-17 by the lead in **all regions: 0 instances, 0
volumes, 0 spot requests, 0 Elastic IPs, 0 NAT gateways**; month to date $1.60 (1.1 %). Pace: the human asked about weekly Claude usage — prefer Sonnet for
routine work, 2–3 agents at a time, small fix rounds without full re-review. Next, in order:
1. ~~Spike V~~ **merged** 2026-11-17 (65371cd) after the lead's EC2 gate runs at 466697e:
   Linux arm64 and Windows, clippy clean, console-terminal 230/230 each; main on Linux
   2,074/2,075 (only deferred console-wsl). D-03 decided: libghostty-vt. Open: memcheck replay
   of the unexplained Linux seed (round 5 item 4); remove `alacritty_terminal` (Sonnet WP).
2. Spike H (M0-10) **DONE** 2026-11-18 (≈$1): recommends adopting D-04. 20 busy hosts survive
   a hard daemon kill on Windows and Linux and resume with no lost or repeated line; M-04 share
   p95 0.23–0.27 ms; idle host 4.6 MiB (Linux) / 7.7 MiB (Windows), no CPU; detachment and
   version skew pass; Linux 825/825, Windows 859/862 (2 known procenv + 1 flaky consoled idle
   test). Debug builds, in-box ConPTY on EC2. Review APPROVE_WITH_FOLLOWUPS → **merged**
   (9006e74); **D-04 adopted**. Main after merge: Linux clippy clean, nextest 2,119/2,120.
   Follow-ups → M0-13 **merged** (698b9e0; re-review APPROVE_WITH_FOLLOWUPS: interrupt off the
   loop thread, 5 s reading-time grace after kernel exit, monotonic screen clock, stale
   registrations pruned, channel check, encoded held frames — RSS 13.4 vs 34.8 MiB). **Before
   the M1 kernel manager uses hosts:** switch a host's connection only after the new
   `hello_ack` passes the channel check (a probe or wrong-channel daemon now displaces the real
   one); treat `Closed` after an acknowledged `kernel_exited` as a normal end (Windows
   last-frame gap); document grace and interrupt ordering in host.md; frame-size unit test.
   Main at 698b9e0 on Linux: clippy clean; nextest 2,129/2,131 — new defect: a client that
   connects at the daemon's idle deadline gets "connection reset" instead of a restarted daemon
   (`a_client_at_the_idle_deadline_is_served_or_restarts_the_daemon`; client/daemon race from
   M0-09) → fix WP. ADRs → M0-14 **merged**: ADR-101…109 and 111 (D-01…D-09,
   D-11; pending parts labelled); v1 ADRs 008/010/011/012/015/021/022 deleted, 016–020 updated.
   Follow-up: code comments still cite deleted ADRs (console-pty, console-kernel,
   console-platform) — repoint in the next cleanup. Spike V's final conformance: libghostty-vt
   69/70 vs alacritty 66/70 (V.md).
   (Earlier: code written, then BLOCKED before its first EC2 run when SSO expired.) Lead decisions for its resumption: the daemon side (`Link`, `HostConnection`,
   `spawn_host`, registry) moves into `apps/consoled` (§14.2: consoled must not reach
   console-session); fix `procenv`'s `CONSOLE_SESSION_ID` → `CONSOLE_KERNEL_SESSION_ID`
   (§6.7); a host-endpoint name type in console-platform; dev-dependency on integration-tests
   helpers allowed; "cleared here" in `output` → C-2.1 candidate (with `KernelSession::restore`).
   Branch `worktree-agent-ab12f5a0b95a2c52f`.
3. Spike E part 1 follow-up: kernel contract suite through pinned and in-box ConPTY (needs this
   PC for the pinned build; keep it small for memory).
4. Infra follow-ups (one Sonnet WP): pinned ConPTY in the Windows image; a `remote run` mode
   that runs `cargo-nextest` outside cargo's job; GPUI's Linux libraries in the Linux image;
   procenv identity variables from system sources; M0-03 review follow-ups.
5. Spike I (text input, IME) with an EC2 Windows desktop session; benchmark harness;
   `cargo xtask ci` on EC2; fresh-machine check (M0 exit); write the §19.1 ADRs.
6. Ask the human: open questions 2 and 3 (spec clarifications, Spike K's spec changes incl. Git
   Bash at Prompt level and fish pending); rust-analyzer ignoring `.claude/worktrees`.

## Paused 2026-11-15 ≈21:20 UTC (earlier pause; resolved)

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
| **C-2.0** | `console-domain` (§2), `console-protocol::{common, client}` (client protocol 2.0, §7), `console-protocol::host` (host protocol 1.0, §6.3); overviews `docs/protocols/{client,host}.md` | **declared** at cf05ad7 after three review rounds |
| K-0 | kernel channel messages (§4.3) | being written (M0-04, Spike K) |

## Work

| WP | Title | Model | Depends | State |
|---|---|---|---|---|
| M0-01 | Salvage audit (read-only) | opus | — | **merged** (2a3e244): `docs/progress/salvage.md`, deletion order S1–S14 |
| M0-02 | Contracts: domain, client and host protocols, codec benchmark | opus | — | **merged** (cf05ad7) after three review rounds (final APPROVE_WITH_FOLLOWUPS, follow-ups applied); 257 tests; codec: key event ≈0.5 µs, 50-row screen ≈100 µs, 64 KiB lines ≈0.45 ms per hop (indicative) |
| M0-03 | `cargo xtask remote`: EC2 build farm, images, guardrails | opus | — | DONE (≈$0.80, 17 spot instances, ≈2.5 instance-h): runs as standard user (Win Medium, `console-runner`; Linux `runner`), sccache warm, spot retry, self-destruct, sweep verified zero. Review: CHANGES_REQUIRED (no strict blocker; shell quoting as root, per-run task not removed, lease released on transient error, sweep depends on S3, timers lost on reboot); fix round 1 DONE (args as quoted array, task unregistered, persistent per-minute guard reading `ExpiresAt` from IMDS — reboot and idle shutdowns observed on both OSes, scoped SSM agent policy without `GetParameter`, 6-builder cap, `sweep --all` without S3; 214 tests). Re-review CHANGES_REQUIRED (PATH hijack to SYSTEM) → fix round 2 (full paths, ACL hardening with bake checks, deadline cap, launch lock, ≈$1.90 total) → APPROVE_WITH_FOLLOWUPS. **Merged** (a4da723). Shared binary `%LOCALAPPDATA%\console-dev\bin\xtask.exe` built from main. Follow-ups (low): SYSTEM reads of runner files via SYSTEM-owned pre-created files; launch-lock expiry while held; bake check of directory owners and marker dirs; takeown before slot cleanup |
| M0-04 | Spike K: kernel loops, kernel channel, contract suite | opus | — | round 1 PARTIAL: PowerShell 7 and 5.1 **Full** (via `PSConsoleHostReadLine`, 21/21 contract tests, Defender clean, M-05 p50 0.3–1 ms indicative); Git Bash **Prompt** (MSYS2 cannot open inherited handles; only named pipes). Round 2 PARTIAL: `rebind` closes channel inheritance on Windows (probes: run-started programs hold nothing; profile-started ones hold dead handles; tests fail with rebind off; Defender clean). Independent review (Windows part): CHANGES_REQUIRED — blocker: incomplete input put PowerShell into `>>` block mode so later runs silently did not execute; plus channel open during bash hooks, token exported under `set -a`, `-NoProfile` passthrough, end marker lost on Ctrl-C at the end. Round 3 done; re-review of the Windows part: APPROVE_WITH_FOLLOWUPS (394/394; incomplete text → exit 1 with the parse error; probes clean). **Merged** (18fab42) after rounds 5–6 (Windows PowerShell text built per platform: script-block-logging warnings 108 → 0 on this PC; bash errexit and incomplete text; zsh hist_verify and hook recursion; K-0 principle and threat model in K.md). Linux round (≈$0.15): bash, zsh, pwsh **Full** on Linux arm64, 269/269 with starship, oh-my-zsh, bash-preexec, heavy `.bashrc` + `set -u`; M-05 p50 bash 1.7, zsh 0.3, fish 2.6, pwsh 0.6 ms. Lead decisions: k0 gains optional `O;RUN_ID;TOKEN` (start of a run's own output) and fish's `CSI 5 n` dependency; **fish not adopted at Full yet** (children hold the channel; `begin…end` wrapping to try before M3); pwsh 7 under AllSigned → Prompt fallback. Windows Server in-box ConPTY: 21/66 fail (known in-box limitation; EC2 image lacks the pinned ConPTY). Re-review of the Linux round running, then merge |
| M0-05 | Spike V: emulator library | opus | — | libghostty-vt 58/59 vs alacritty 55/59; after bulk row read: plain text 23 → 109 MiB/s (alacritty 23–35 same runs), SGR-heavy ~50 MiB/s, 172 KiB vs 2 MiB per instance. Round 3 (style cache, row multi-get, buffer reuse): plain 127 MiB/s (≈2.8× alacritty), SGR-heavy 58 MiB/s (1.1×); gains within noise by A/B. Decision libghostty-vt, pending Linux. Independent FFI review: APPROVE_WITH_FOLLOWUPS → round 4 (finish_run hardening, `parse.rs` follower, DECCOLM, kitty off in the library, byte bounds) → Linux round DONE: 219/219 on Linux arm64 and Windows EC2, x86_64 Linux cross-build checks; EC2 throughput libghostty-vt vs alacritty: plain 88 vs 42, TUI 160 vs 80, SGR-heavy 40 vs 43 MiB/s (SGR cost: library 36 %, Console's parser follow 29 %, row conversion 17 %). Re-review of rounds 4+Linux running; then merge, remove alacritty, ADR D-03. Follow-up: one-pass parser follow and cheaper row conversion |
| M0-06 | Spike E part 1: ConPTY fidelity | opus | — | **merged** (dbe9786), PARTIAL as planned: pinned ConPTY passes every §5.8 case; marker = `OSC n ; ASCII ST`; pending: kernel suite through both builds (after M0-04), EC2 in-box run |
| M0-07 | Retire the WMI broker (S1) and `console-wsl-host` (S2); WMI hygiene rule | opus | M0-01 | **merged** (ac7d784) after review APPROVE_WITH_FOLLOWUPS and fix round 1; follow-ups folded into M0-09 |
| M0-08 | Store skeleton: C-2.0 schema, output chunks, line index, crash safety | opus | M0-02, M0-07 | PARTIAL (Linux pending): schema v1 with DB-enforced invariants, CRC'd chunks, 110 tests, kill test 80 kills clean, 100k lines written in 219 ms (debug). Review: CHANGES_REQUIRED (blank lines grew one chunk without bound until unreadable; a failed op could still commit); fix round 1 (encoded-size accounting, 2 M blank-line test, savepoints per op, chunk-row trigger) → re-review APPROVE_WITH_FOLLOWUPS → round 2 (Windows publish through one handle: flush, `FileRenameInfoEx` POSIX replace, flush). **Merged** (1112ac1); store 119, platform 317, mux 191 tests. Pending: Linux run. Contract request: `KernelSession::restore` (C-2.1 candidate) |
| M0-09 | Daemon and client core on C-2.0; retire v1 runtime (S7, S9, client S10) | opus | M0-02, M0-07, M0-03 | DONE (≈$1): consoled serves C-2.0 (handshake, daemon status/stop, UNSUPPORTED otherwise, op log), console-client core, ports of integration-tests/console-ui/console; console-mux and console-blocks deleted; Linux 166/166, Windows 171/171 (+429 GUI on EC2); idle exit observed. Review APPROVE_WITH_FOLLOWUPS → short round → **merged** (429ab82), PARTIAL: Windows lifecycle scenarios pending (**gap accepted by the lead** until a runner mode outside cargo's job exists); §12.4 elevation and `stop_daemon` force recorded as unenforced; Linux 172/172, Windows 177/177. For M1 before `input` is served: byte-bounded client event queue; op-log limits (input/resize/pane state are mutating) |
| M0-10 | Spike H: session hosts (`console-session`, `apps/console-host`) | opus | M0-02, M0-03, M0-05 | briefed; waits for M0-05 merge |
| M0-13 | Session host hardening (Spike H review follow-ups) | opus | M0-10 | **merged** (698b9e0) |
| M0-14 | ADRs for §19.1 | sonnet | spikes | **merged** (25b31dd) |
| M0-15 | Spec v2.1 (approved clarifications) | sonnet | M0-14 | **merged** (645d3df) |
| M0-16 | Daemon idle-deadline race; host connection switch after `hello_ack` | opus | M0-09, M0-13 | **merged** (1b83e75): race cause found (queued connect reset at endpoint close; random select order), fixed; 50/50 Linux, 20/20 Windows repeats; hosts switch only after an accepted `hello_ack` |
| M0-20 | Spike E part 1 last item: kernel suite through pinned and in-box ConPTY (this PC) | sonnet | M0-04, M0-06 | **merged** (a106b9f): pinned 52/52 shell-running tests pass; Windows 10 in-box 0/52 (hello marker never arrives) — kernel sessions require the pinned build; event log and Defender clean. **Spike E part 1 complete.** |
| M0-17 | Build farm: complete images (pinned ConPTY, vt library, GPUI Linux deps), Windows desktop mode, M0-03 follow-ups | opus | M0-03 | **merged** (final fff0298; rounds 1–2 at babbe73, 248a7a9) after three reviews (CHANGES_REQUIRED ×2 → APPROVE_WITH_FOLLOWUPS, follow-ups applied): one run per builder; SYSTEM/root never act on runner-writable paths; bake builds as the runner and SYSTEM verifies and copies; read-only toolchain; shutdown backstop; spot interruptions detected and retried once; desktop mode (auto-logon password only in LSA; Medium). Per-user state on reused builders accepted and documented (HKCU lockdown and profile deletion dropped after three bakes). Images: Windows ami-0cf9b241fdcb3b12c (pinned ConPTY; vt x86_64 + aarch64), Linux ami-0989be5e446a4ea47. Windows 611/611 with pinned ConPTY required, Linux 449/449. ≈$10 in all. Follow-ups: bake IDs need a random suffix; per-run S3 scoping (results, cache, exit-code) |
| M0-18 | `cargo xtask ci` gates, CI workflow file, ADR references, console-wsl test | sonnet | M0-14 | **merged** (9a8c45b): `xtask ci` runs all gates with a step table; Linux arm64 PASSED; Windows fails only the 2 procenv tests (fixed by M0-19) and 3 pinned-ConPTY sentinels (M0-17 image). Follow-ups for the next cleanup: remaining ADR citations (console-terminal, -render, -ui, protocol protos, xtask bootstrap/conpty/hygiene, root Cargo.toml, README), README gate table, procenv §6.6 → §6.7 |
| M0-19 | Windows identity variables from system sources (procenv) | opus | M0-11 | **merged** (cde13dc): token user's profile, known folders, account name; Windows 329/329, Linux 291/291; follow-ups: procenv cites §6.6 (should be §6.7); run `procenv_windows` once on an interactive desktop (M0-17 desktop mode) |
| M0-21 | One emulator library (remove alacritty); current ADR citations; README gates | sonnet | M0-17 | **merged** (dd4b9a6): libghostty-vt only; `cargo tree -i alacritty_terminal` empty; no stale ADR citations; Linux `xtask ci` PASSED 2,174/2,174, console-ui clippy clean; Windows: `check aarch64-pc-windows-msvc` needs the vt library in the image (next bake), one PowerShell 5.1 completion timeout (lead checking) |
| M0-22 | Spike I: text input and accessibility on pinned GPUI (EC2 desktop) | opus | M0-17 | **merged** (62bd19b): 22 cases on a real Windows desktop — dead keys/AltGr (de, pl, sv), modifier sides, ja/zh/ko IMEs (composition and candidates at the caret, exact commits), UIA Edit with Value/Text, polite live region all pass; gaps closed by a 129-line `gpui_windows` patch in `vendor/` (physical key, Pause/Scroll/Num Lock, reconversion) plus Console code (system caret for the emoji panel); IMM32 meets every case. **D-10 decided: keep GPUI with the patch (ADR-110).** Open for the human: §8.4 "TSF" wording. ≈$1 |
| M0-23 | Benchmark harness on v2: reference builders, §1.5 ids, baselines, noise table | sonnet | M0-17 | **merged** (0940439): `cargo xtask bench` on reference builders (c7g.4xlarge, c7i.2xlarge; `remote run --exclusive --instance-type`), C-2.0 codec, endpoint ping/connect, M-04 share, M-05 pwsh/bash, emulator throughput; 10 % gate, metrics with spread ≥ 7 % informational (`docs/progress/bench.md`); first baselines; review APPROVE_WITH_FOLLOWUPS (applied); < $2. Follow-ups: re-measure spreads on the final images; M-08 flood when the daemon serves output. Flaky v1 proptest found: `console-render viewport::tests::visible_range_matches_a_naive_scan` fails for line_counts [2,3,3,5,2], fanout 4, height 0, target 1, overdraw 0 (expected 0..1, got 0..0) — fix when the viewport is ported to `console-document-view` (M1) |
| M0-24 | Fresh-machine check (M0 exit): base Windows image, documented prerequisites, clone/build/test/run; `procenv_windows` on a desktop | sonnet | M0-17, M0-21 | **merged** (27b1c3d) after review APPROVE_WITH_FOLLOWUPS (applied: no SYSTEM step on a resumed machine; terminate only what this invocation launched): `cargo xtask remote fresh` (base Windows Server 2025, on demand); run 4: all 12 README steps unmodified, ≈40 min, `xtask ci` passed (2,393 tests), dev window "Daemon: connected (version 0.1.0)", `procenv_windows` 12/12 interactive; README fixed; ≈$2.5. **M0 exit criterion met on Windows Server 2025**; a Windows 10/11 desktop PC run needs a person. Follow-up: `console daemon status` (F-044) |
| M1 | v1 retirements S4, S10–S12 (console-text, console-document-view, encoders into console-terminal, console-ui port; delete console-render, console-input, session.proto): moved to M1, mostly UI porting that needs Spike I's result | | | planned |
| M0-12 | Cleanup: delete `console-shell`, broker leftovers, hygiene rules per §14.2 | sonnet | M0-04, M0-07, M0-09 | **merged** (04776a2): −10,600 lines; dep-direction and os-cfg rules per §14.2 with tests; Linux 898/898; Windows: only the 2 known procenv failures |
| M0-11 | `console-platform` on Linux: first runtime evidence | opus | M0-03 | **merged** (fec5b56): cause was group-writable test roots (builder umask 002), not `/tmp`; tests use `0700` roots, no check changed, stricter assertions, new real second-user peer test (root run); arm64 cpuinfo model. Linux 444/444. Windows EC2: 2 procenv tests fail under batch logon (no USERPROFILE in `HKCU\Volatile Environment`) — pre-existing, follow-up below |

Follow-ups queued (not yet briefed): procenv identity variables (USERPROFILE, APPDATA,
LOCALAPPDATA, USERNAME, USERDOMAIN) from system sources so non-interactive logons work; M0-03
review follow-ups (SYSTEM reads of runner files, launch-lock expiry, bake owner checks);
GPUI's Linux system libraries in the Linux image; stop rust-analyzer building agent worktrees
(asked the human); a `remote run` mode that runs `cargo-nextest` directly (outside cargo's
kill-on-close job) so Windows detachment tests run for real; the pinned ConPTY in the Windows
builder image (EC2 Windows tests currently run through in-box ConPTY); delete `console-shell`,
`broker_helper_main`, `SpawnMethod::InsideJob`, stale crate names in hygiene `deps.rs` and docs.

Facts for every brief:
- Agent shells on the local PC run **elevated** (High integrity); SSM runs as SYSTEM on EC2.
  Evidence about jobs, DACLs, peer checks, and detachment counts only when run as a standard
  user (§12.4). M0-03 adds standard-user execution on builders.
- For the M1 daemon (from the M0-08 review): publish a run's pending lines before the delta
  that finishes it; publish every writer of a kernel session before `set_acked_seq`; commit a
  queued run before `submit_run`; keep one `PasteOrder` per kernel session.
- The shared `%LOCALAPPDATA%\console-dev\bin\xtask.exe` sent the main checkout's HEAD from any
  worktree until 533182c (2026-11-16 19:34); runs before that from worktrees are suspect.
  Rebuild and swap it (rename the old file, it may be running) after any change to
  `xtask/src/remote`.
- Agent worktrees are created from `origin/main` (`bb02d37`, the v1 briefs): every new agent
  first fast-forwards its branch to local `main`.

Next (not yet briefed): workspace layout per §14 and retirements (after M0-01), store skeleton
(after M0-02), Spike H (after M0-02, M0-03), Spike I (after the Windows image and a desktop
session), daemon skeleton with autostart and detachment, pinned GPUI window, benchmark harness,
`cargo xtask ci` on EC2, fresh-machine check.

## Open questions for the human (default taken meanwhile)

**Resolved 2026-11-18:** the human approved questions 1–3 below as proposed (spec
clarifications adopted → spec v2.1 by M0-15; Git Bash at Prompt level and fish pending go into
§13.6; §21 product decisions kept as proposed) and allowed a local `.vscode/settings.json`
(git-ignored) that makes rust-analyzer ignore `.claude/worktrees`.

1. Spec §21 product decisions. Default: the spec's proposed answers; licence stays
   `MIT OR Apache-2.0` as in `Cargo.toml`; elevated profiles after the beta security review;
   minimum OS Windows 10 22H2, macOS 13, Linux glibc baseline set in M0.
2. Spec clarifications where the spec is silent (default: adopt; recorded in ADRs): output line
   indexes count 16 KiB segments that carry a "continues" flag (§7.4, bounded memory §10.3);
   background and startup output are fetched by cell (§7.4); malformed requests are answered
   `Unsupported` (§7.3 has no "invalid" code); insert, move, and submit carry no revision
   (§7.3 "where they edit"); rows erased by ED 2 before scrolling off are not run output, a
   "cleared here" marker is (§5.3); on Windows the store publishes files with
   `SetFileInformationByHandle(FileRenameInfoEx, POSIX replace)` through one handle rather than
   the `MoveFileExW` §10.2 names (a scanner holding the old file can no longer fail a publish;
   ADR-108).
3. Spec changes from Spike K (need the human's approval; default meanwhile: proceed as proposed):
   Git Bash and other MSYS2/Cygwin shells on Windows run at **Prompt** level (add to §13.6);
   §4.3 gains `init` (host → shell) and an in-band hello marker so startup output ends at a
   byte position, and `rebind` (fresh non-inheritable channel handles on Windows); the kernel
   adds each run's text to the shell's history itself; type-ahead is counted in the start
   marker; `Interrupted` is decided by the host.

## EC2 resources alive

All regions, checked by the lead 2026-11-15 ≈21:15 UTC: **0 instances, 0 open spot requests,
0 Elastic IPs, 0 NAT gateways**; one root volume (`vol-0dcc2d0799412a155`) of a builder
terminated at 21:07 in AWS-side `deleting`. Kept between sessions (allowed by the kickoff):
builder images `console-linux-arm64-20261115-202627` (≈$0.57/mo) and
`console-windows-20261115-203028` (≈$1.56/mo), the project bucket (≈$0.003/mo), IAM role,
instance profile and scoped agent policy, security group (no inbound), log group (7 days), and
a default VPC that setup created because the region had none (free).

## Cost

| Date (UTC) | Console month-to-date | Account month-to-date | Note |
|---|---|---|---|
| 2026-11-15 | $0.00 | $195 (incl. tax) | Account spend is earlier, non-Console usage (a c7a.8xlarge, ~85 h, gone); the human's own $100 budget is already exceeded by it |
| 2026-11-15 end | ≈$1.30 estimated (24 spot instances, ≈4.4 instance-h; budget figure not yet updated by AWS) | — | All from M0-03 |
| 2026-11-16 16:40 | $0.62 (budget `console-build-farm` and Cost Explorer, tag `Project=console`; 0.4 % of cap) | — | Session start; 0 instances; spot: c7g.2xlarge $0.051, c7g.4xlarge $0.067, r6i.xlarge (Win) $0.211, c6i.2xlarge (Win) $0.404 |

Spot choice 2026-11-15: Linux arm64 c7g.4xlarge $0.0685/h; Windows m6i.2xlarge $0.409/h.

## Gates on main

| Commit | Where | Result |
|---|---|---|
| ac7d784 (M0-06 + M0-07) | Windows 10 local (slot) | fmt ok; hygiene 0 violations; clippy `-D warnings` ok for console-pty, -platform, -client, consoled, integration-tests, xtask; nextest 1148/1148 passed (job cases print visible SKIPs inside cargo's job) |
| 1b83e75 (after M0-18, M0-19, M0-16) | Linux arm64, EC2 | **`cargo xtask ci` PASSED**: fmt, hygiene, clippy, nextest 2,146/2,146, x86_64 Linux check, deny (Windows/Apple targets skipped with reasons) |
| e315e04 (after M0-17 rounds 1–2, M0-21, M0-22, hygiene fix for `vendor/`) | Linux arm64, EC2 | **`cargo xtask ci` PASSED**: nextest 2,176/2,176 (run 20261118-184738-c0ef). Windows pending M0-17 final image (aarch64 vt) and M0-25 (first completion latency on a fresh builder: powershell 5.1 fails at 32 s, pwsh passes at 46 s) |
| 27b1c3d (after M0-17 final, M0-23, M0-24) | Linux arm64, EC2 | **`cargo xtask ci` PASSED** (run 20261118-211428-c4a7). Windows: fresh base image passes `xtask ci` (2,393 tests, M0-24); builder image waits for M0-25 |
| adca946 (after M0-05, M0-12, lock and clippy fixes) | Linux arm64, EC2 | clippy `--all-targets -D warnings` on all default members: clean (M0-12 had left 3 xtask clippy errors; fixed by the lead). Rule from now on: every merge batch runs clippy **and** nextest on Linux |
| 65371cd (after M0-05) | Linux arm64, EC2 | nextest 2,074/2,075 (only deferred console-wsl) |
| 18fab42 (after M0-09, M0-11, M0-04) | Linux arm64, EC2 | nextest default members 2,140/2,143; failing only retiring `console-shell` (2) and deferred `console-wsl` (1) |
| 22ac9fe (after M0-02, M0-03, M0-08) | **Linux arm64, EC2 — first Linux run ever** | nextest default members: 2,444/2,511 passed, 67 failed. Clean: domain, protocol, store, terminal, xtask. Failing: v1 daemon/client/integration tests (54, being rewritten by M0-09), console-platform (9) + benchmarks (1) → M0-11, console-pty c10 → Spike K, retiring console-mux (2)/console-shell (2), deferred console-wsl (1). Common cause in sampled cases: tests put runtime dirs directly under `/tmp` (the check correctly refuses a world-writable parent). GPUI crates need Linux system libraries on the image (fontconfig etc.) — image follow-up |

| M0-25 | Windows gate green on EC2: first completion latency on builder images (fresh machine passes) | sonnet | M0-17 | running |
# Console — status

Spec: `docs/spec/Console_Specification_v2.1.md`. Rules for workers: `docs/progress/wp/COMMON.md`.
History of the earlier architecture (spec v1.2): `docs/progress/archive-v1/` (kept until the M1 retirements S4, S10–S12 are done; `salvage.md` cites it).

## M0 complete (2026-11-18)

Exit criteria met (report: `docs/progress/m0-exit.md`): every spike has a result and an ADR
(K → ADR-102, V → ADR-103, H → ADR-104, I → ADR-110, E part 1 → ADR-111); a fresh Windows
Server 2025 machine followed the README unmodified through clone, build, `cargo xtask ci`, and a
dev instance (M0-24). Items carried into M1 are listed in the exit report.

## M1 complete (2026-11-20): merged to main

M1-11 (branch `worktree-agent-a0cc8a70a9f765e10`, report and `docs/progress/m1-exit.md` there):
Scenarios A, C, D, E, F, G pass headless (real shells through daemon and hosts) and in the
window on an EC2 Windows desktop with screenshots. M-05 submit-to-running p95: PowerShell 7
5.71 ms, Windows PowerShell 5.24–5.79 ms, Git Bash 5.24 ms (target 15 ms). M-02/M-03 measured
62.6/62.5 ms p95 on a software-rendering desktop, floor-limited by the basic display adapter
(~47 ms per frame) — inconclusive; GPU question open (question 5). Open: screen readers see only
the first line of a cell's output (UIA, Scenario A check); M-05 baselines need one bench run.
Merged to main with M2 phase 1–2 (merge of `lead-int3` at 5e740e1, 4 gates green). After the store
fix the M1 scenarios pass headless (7/7) and on the desktop (0 failed checks, including the
former screen-reader gap in A); full Windows baselines re-saved from one commit (M-05 end to end
p95 5.3–6.6 ms).

## M3 complete except M3-16 (2026-11-24): the human's UI list is awaited

**Human decision (2026-11-23): macOS is deferred entirely.** No macOS work, runtime tests, builders, installer or exit rows until the human reopens it; M4 (public beta) targets Windows, Linux and WSL2, and its other items and M5 (agents) stay in the plan. The spec text is unchanged; this decision overrides its macOS parts. The free `aarch64-apple-darwin` compile check in `xtask ci` stays while it costs nothing.

**History rewrite (2026-11-22).** At the human's request every commit message lost its AI attribution lines (`Co-Authored-By: Claude …`, `Claude-Session: …`); trees are unchanged. All local branches were rewritten except the two agent branches still being worked on (rich output, the window on Linux), which are rewritten with the same filter before they merge. `origin/main` was force-pushed with the cleaned copy of what it held (old d401ec0 → 5eb5143). Commit IDs quoted in docs and benchmark baselines were updated. Backups: `refs/original/*` (local only) and a bundle of the old history. Commit messages carry no attribution from now on (COMMON.md; a local commit-msg hook strips such lines).

Plan: `docs/progress/m3-plan.md` (18 WPs in two EC2 lanes, five phases, trial builds 5–8).

| M3 WP | State |
|---|---|
| M3-01 contract C-2.3 (client 2.3, host 1.3), ADR-115 | done (gates linux 2584, windows 2792); review APPROVE WITH FIXES (F1 `resolve_link` must refuse network paths; F2 CROP below host 1.3; F3 item budgets; F4 clipboard Allow-by-setting; F5–F11, nits) → **M3-01b** fixing all of them |
| M3-01b review fixes | **merged** with M3-01 (4f082dd); `url` 2.5.9 for RUSTSEC-2026-0592 (009d459) |
| M3-02 farm for M3 | **merged** (f870be96 via lead-int14): Linux desktop runs (X11 and sway, lavapipe, AT-SPI, screenshots), `--user-manager`, `--wsl` (nested virtualization, fresh Ubuntu per run, `.wslconfig` cleared on reuse), `--bare-metal` (≤ 240 min/day), `--desktop --gpu` (A10G; SHA-256-pinned driver; ≤ 180 min/day), boot-time read of PowerShell, `ci --gui` builds the daemon and host (`show.rs` runs for real on Linux; on Windows only with `--direct-nextest`), cross-checks skip with a reason. Review and fixes in `wp/M3-02.review.md`. Shared xtask rebuilt from main e7e5c9ad; Windows image rebaked with the musl targets (ami-08614734621d741b5). Never sweep, prune or bake Windows with an xtask older than this merge. Gates at f79da936: linux ci 2740/2740, ci --gui 567/567; windows ci --gui 563/563, windows ci 2934/2935 (one WSL stand-in test from main, fix in M3-13 half 2) |
| M3-08 daemon serves C-2.3 (schema v7) | **merged** (lead-int9 → e0ded15). Review MERGE AFTER FIXES, all fixed (F1 Settle reaches every live session; F2 workbench events also capped at 16 MiB; F5 `--clipboard deny` is a floor; F6 profiles matched by detection ID; F8 trigger guards `id`; F4/F7 wording). F3 (the client starts the newest daemon build after a hand-over) → M3-10. Gates: linux 2640/2640; windows 2846/2848, the 2 = `console-host::full pwsh` start tests on a cold builder (known; robustness fix → M3-05) |
| M3-11 CROP engine and `console show` (schema v8) | **merged** (1f5601a via lead-int11): host and daemon speak host 1.3; `console show` attaches tables, images, Markdown and text to the run that ran it. Security review (`wp/M3-11.review.md`): F1 blocker (unfinished uploads outside the quotas) fixed by reservations; F2 the daemon re-checks with `console-crop`; F3 resumable uploads across a hand-over; F4–F9 fixed; fix check MERGE; minor follow-ups and CROP inside WSL go to M3-14; F10 (CLI without GPUI) to M3-10. Docs: `docs/protocols/crop.md`, host.md "Versions", client.md. Gates at fd11346: windows 2907/2907, linux 2712/2712; windows `ci --gui` after the show tests skip without the daemon and host built |
| Flaky shell-start tests (`console-host::full` pwsh, zsh) | **fixed** (7e7a24a): the tests used a 4 s hello timeout (product: 20 s) and a cold PowerShell starts slower; each shell is now warmed once per test process and the tests wait 10 s; no assertion loosened. Passed Linux arm64 ×3, Windows ×2, Linux `xtask ci` |
| Flaky daemon clipboard and order tests | **fixed** (18be0d9): a 300 ms quiet period replaced by waiting for the store to be idle (30 s bound); no assertion changed |
| Search paging bug and a CROP test flake | **fixed** (b70f97e4): the store search property test found that a page ending at a line cut off by an empty segment went on from before its own match (`OutOfOrder`); `OutputSearch::finish` now goes on from the line's last character; the CROP token test waited only for the endpoint line |
| Registry enumeration race (Windows environment) | **fixed**: `Key::values()` repeats a pass when the key changed during it (last-write time and value count, or a duplicate name), up to 5 times; found as a test flake where parallel tests added and removed values, but in use it could skip a variable such as `PATH` |
| M3-09 iterate and notes in the window | **merged** (d9da730; Windows GUI gate 548/548 at 009d459) |
| M3-13 WSL agent (Spike E part 2) | **merged** (half 1, and half 2 at 3aff2743 via lead-int15): the musl agent with checksum and private install, the descriptor start checked through `/proc/self/fd/3`, Raw fallback (`wsl.exe` under ConPTY), `Lost(WslStopped)`; half 2 live in a real distribution on WSL builders (10 tests: install, Full bash and zsh, interrupt/terminate/kill, `wsl --shutdown`, fallback, `wslpath`, root refused, tampered copies refused, private session directory); the CROP relay (`kernel::offer_wsl_crop`: one endpoint gives the token and serves the relay; dropping it closes every relayed connection). Start about 160 ms; M-05 bash 2.6 ms, zsh 1.4 ms. Shortfall: M-08 through WSL 24 MiB/s with the agent (fallback 15–17); the pipe alone carries 164–265 MiB/s, so the cost is per-frame work (follow-up with M3-14/M3-17). Reviews in `wp/M3-13.review.md`. Gates at f9878ed4: windows 2943/2943, linux 2748/2748. For M3-14: set the spawn's token and the kernel's `CONSOLE_CROP_*` through `offer_wsl_crop`; a Linux `console` CLI build inside the distribution for `console show` |
| M3-03 the window on Linux | **merged, partial** (a07c841 via lead-int12): Linux desktop driver (AT-SPI/zbus, XTEST/xdotool, wtype on sway); notebook A C D E F G O R, workbench, W, A on sway, Spike I on Linux (dead keys and AltGr on de/pl/sv, Japanese with IBus/Mozc, CLIPBOARD, PRIMARY, Compose) pass; console-ui fixes (terminal text for AT-SPI with a 250 ms refresh throttle, Linux monospace families, PRIMARY and middle-click paste, dead keys and Compose in a live cell); GPUI Linux patch applied (`vendor/gpui_linux`: modifier sides, AltGr, physical key by key code). Review and fix check (`wp/M3-03.review.md`) done. Open: typing during a flood (Scenario H) fails on software rendering with accessibility off and on (window CPU-bound: 246 s CPU in a 49 s flood) → M3-17 and a GPU run; fontconfig `monospace` alias not used (named families; deviation); no live region; a focused live cell has no accessibility node (→ M3-16). Gates at 116ef7a: windows ci 2907/2907, ci --gui 562/562; linux ci 2712/2712, ci --gui 566/566 |
| M3-12 rich output in the window | **merged** (2471e97 via lead-int13): tables (sort by click and keyboard, virtualized, copy as TSV), images (format from the bytes, decoded off the UI thread within §9.5: 50 MP, 100 MB, 256 MB per kernel session across panes), Markdown, text and error items in the cell; "view as table/Markdown" for recognized output (≤ 10 MB); accessibility (grid, image names, polite error announcements); find in fallback text. Security review and two fix rounds (`wp/M3-12.review.md`): the 1,000,000-cell limit in `console-crop` (also `console show` and the daemon), Markdown nesting drawn to 8 levels, decoder peaks from headers and decoders, every job guarded, copy bounded, `file:` links only from host kernels and never to another computer. Scenario J 19/19. Gates at 405e0d43: windows ci 2940/2940, ci --gui 613/613; linux ci 2745/2745, ci --gui 617/617 |
| M3-07 the output flood (M-08 margin) | **merged** (546609f via lead-int19): M-08 medians Windows **62.9** (63.9/59.0/62.9), Linux **52.5** (50.5/54.9/52.5) MB/s, targets 55 / 50 met (were 47.6 and 32.3); host reader queue, credit every 32 KiB (ADR-114 addendum accepted, `host.md` updated), an I/O thread in the host, at most 64 KiB of output per loop turn (longest feeding turn Windows 7.6 ms, Linux ≤ 2.5 ms). Cost: M-04.host p95 on Windows +0.1 ms (0.23 ms of a 1 ms budget). Not met: the live cell's flood p95 at 2× idle (Linux 4.6–5.5×, Windows 1.8–2.8×) → phase-3 follow-ups. Review in `wp/M3-07.review.md`. Gates at ad7898a8: windows ci 2993/2993, ci --gui 648/648; linux ci 2803/2803 |
| M3-10 runbooks, C-2.3 in the window, the CLI | **merged** (4ed0c30b via lead-int17): runbooks (open from a file, nothing runs on open, Run all / from here / selection with a confirmation that shows every character of every command, stop at the first failure, export and re-import), pins and bookmarks, the workspace clipboard setting, the workbench stream with resume; the CLI `console` without GPUI (`show`, `runbook open|export`, `daemon status|stop`, `ls`) and the window `console-gui` (Windows subsystem; ADR-117); F3 newest daemon build. Scenario I on the Windows desktop 15/15 (and with a padded command). Review in `wp/M3-10.review.md`. Gates at 29df1164: windows ci 2984/2984, ci --gui 648/648; linux ci 2795/2795, ci --gui 652/652. Open: `CONSOLE_CHANNEL` for kernels (plan follow-ups) |
| M3-15 multiple windows and size authority | **merged** (3f572599 via lead-int20): several windows, each its own connection (New window, Move pane / notebook to new window, Show in another window, Quit); size authority on the first typing (key press, text, paste) after focus, not on focus, click or key release; the other window letterboxes or clips; finished output wraps per window; "another window is typing" (10 s, announced at most once in 5 s); keys typed during another window's paste are retried (`Error.reason = PASTE_OPEN`, client 2.3) and arrive once, in order; the window set restored from the GUI cache (format 2, at most 16, clamped to the display); the M3-10 M9 gap fixed. Scenario K on the Windows and Linux desktops. Review in `wp/M3-15.review.md`. Gates at cde7fcf3: windows ci 3006/3006, linux ci 2816/2816; ci --gui 669/670 (Windows) and 673/674 (Linux): the one failure was main's `cli::show` exponent test, a test fault fixed in 21e26ce1 (the payload sent was already short) |
| M3-14 WSL2 and paths in the product | **merged** (07146369 via lead-int21): "<distro> (WSL)" profiles; host 1.3 amended (`kernel_hello.wsl`, `kernel_lost`; unknown reasons read as Unknown); "Session ended — WSL stopped" with Restart kernel; CROP and a checked Linux `console` copied into the session inside the distribution; `CONSOLE_CHANNEL`; drops quoted per shell (unknown shells refused), WSL links through `\wsl.localhost` with the native shortcut and network-drive refusals; WSL M-08 34.8 MiB/s (target 50 not met; the distribution's own terminal tops at 60.6). Review in `wp/M3-14.review.md`. Gates at 38ecadaa: windows ci 3032/3032, ci --gui 683/683; linux ci 2844/2844, ci --gui 687/687 (one fix at merge: M3-15's new tests lacked the `wsl` field) |
| M3-11b CROP storage follow-ups | **merged** (987f321c): unfinished uploads hold at most half a session's quota and half the total (a reservation evicts nothing; a second concurrent 100 MB upload in one session is refused), store give-ups reach the book (`Done::AssetsLost`; an attached item becomes ERROR in place), eviction only after the item is added, resumed uploads' idle clock from the host's reconnection, numbers in the shorter of plain or exponent form, `read_json` within 16× its input, silent token holders closed after 1 s when all 8 places are held (ADR-115). Gates: windows 3003/3003, linux 2813/2813, Windows show 3/3 |
| M3-17 Spike S (scale) | **merged** (bd9328ec via lead-int22): M-06 met and flat from 1 k to 10 k cells (CPU p95 Linux 3.6–5.1, Windows 1.7–1.9, Windows GPU 3.4–3.6 ms; the per-frame cell search replaced by an index); M-10 met (20 × 250 MB: daemon ≤ 155 MiB, hosts ≤ 27 MiB, flat; pruning, flat IPC, distant fetch 0.2–0.5 ms); redraw pacing for streamed output; M-08 Windows 58.3, Linux 58.1 MB/s; baselines for both OSes from 0a80869a. Not met → M3-19: Linux typing during a flood 2.5–2.8× idle; a click during a flood does not take the keyboard (`root.rs`); Windows M-05 e2e p95 pwsh 15.7, Git Bash 22.6 ms. Review in `wp/M3-17.review.md`. Gates at 8740622c: windows ci 3033/3033, ci --gui 688/688; linux ci 2845/2845, ci --gui 694/694 |
| M3-19 responsiveness under floods, phase-3 follow-ups | **merged** (89e14f09 via lead-int23): the daemon runs on 2 worker threads on Windows and 1 elsewhere (ADR-118; `ipc::SERVER_THREADS`); Windows live cell 1.3–1.8× idle and window typing 1.6× during a flood (met), M-08 Windows 57.7, Linux 53.1 MB/s; a click during a flood takes the keyboard on both desktops; `Document` indexed; fish runs end 15 ms after submit (was 1.013 s, the daemon's flush interval) and its prompt returns after a Raw fallback; Windows M-05 e2e p95 3.7–5.9 ms (stores off the lazily restored root volume; the idle checkpoint after 50 ms). Not met: Linux live cell 4.5–5.6× idle and Linux window typing 2.4× (lavapipe); fetches under 20 floods wait 222 ms behind store writes (a read path beside the writer → later). Review MERGE (`wp/M3-19.review.md`). Gates at 4adf4d2b: windows ci 3039/3039, ci --gui 692/692; linux ci 2851/2851, ci --gui 698/698 |
| M3-18 M3 exit | **merged** (17663ad6): every row of the exit evidence evidenced (`m3-exit.md`): Windows desktop A, B, I, J, K; Linux X11 B, I, J, K and the P0 parity set, A on sway; WSL desktop P and Q; one x86_64 pass (A window, H headless, M-08 73.6 MB/s); gates at f8e577ea windows 3039/692, linux 2851/698. Shortfalls with destinations in `m3-exit.md`. One x86_64 C check ("the window closes by itself") failed once, not investigated |
| M3-05 Linux kernels and lifecycle | **merged** (9b3082fb via lead-int16): zsh at Full with compsys (Ctrl-C ends a held completion; live channel copies unreachable from completion, substitutions, jobs and runs); fish at Prompt everywhere it runs, also on an explicit Full launch (Full cannot keep the channel in fish 3.7; §13.6 row kept); daemon and hosts in `systemd-run --user --scope` units (random names, a start marker against double starts) with a logged fallback; §6.7 environment from the user manager (2 s limit); M-05 e2e p95 bash 8.0, zsh 7.3, pwsh 7.4, fish 4.2 ms. Review in `wp/M3-05.review.md`. Gates at 172e6313: linux 2776/2776, windows 2966/2966. Fresh Ubuntu 24.04 README check passed end to end (run 20261123-081647-a54b: nine steps, the dev window opened and connected; the x86_64 cross-check now skips without its C compiler). Follow-ups in the plan: fish's 1.013 s end, fish's blank prompt after a Raw fallback |

## M2 complete (2026-11-21): met with one named shortfall

`docs/progress/m2-exit.md`: all P0 on Windows (23/24, F-004 not Windows); L, M, O, R, W pass;
Scenario H passes headless and in the window (desktop 20261121-222449-34a3, every check: typing
during a 1 GB flood ratio 1.79, find near the end of 5.3 M lines in 0.6 s, head, hidden and
removed rows). Shortfall: M-08 median 47.6 of 50 MB/s (43.7 / 52.2 / 47.6), carried to M3
(M3-07, Spike S). Linux M-08 32.3 MB/s (pty reader).

## M2 history (2026-11-20 … 21)

Plan: `docs/progress/m2-plan.md`. Phase 1 dispatched while M1-11 finishes M1's exit evidence:
M2-01 (contract C-2.2), M2-02 (daemon workbench), M2-06 (budgets, flood), M2-07 (upgrade
survival), M2-08 (untrusted output, SSH), M2-09 (M1 carry-overs).

| M2 WP | State |
|---|---|
| M2-01 contract C-2.2 (search, KeyEvent, clipboard) | reviews CHANGES_REQUIRED (clipboard authority) → APPROVE_WITH_FOLLOWUPS; round 2 done; **merged** |
| M2-02 daemon workbench | reviews CHANGES_REQUIRED ×2 → APPROVE_WITH_FOLLOWUPS; **merged** |
| M2-03 GUI workbench | DONE: sidebar, split views, several notebooks, lifecycle dialogs; desktop A, C, D, E, F, S, C, R, M, C2, L, P pass; **merged** |
| M2-06 budgets, flood | review APPROVE_WITH_FOLLOWUPS; round 2 done; schema v5; M-08 29 MB/s (50 → M2-11); **merged** |
| M2-07 upgrade survival | reviews CHANGES_REQUIRED (never kill on release) → APPROVE_WITH_FOLLOWUPS; round 2 (discovery per registration) lead-checked; **merged** |
| M2-08 untrusted output, SSH | review APPROVE_WITH_FOLLOWUPS; round 2 done; **merged** |
| M2-09 M1 carry-overs | **merged** (f0859d1): deterministic serving test, §12.4 elevated peers refused, Apple cross-check scope, DECBKM |
| M2-05 search | reviews CHANGES_REQUIRED ×2 (indexing budget, robustness, page bound, index share) → accepted round 2; built on M2-11; **merged** |
| M2-11 flood speed (credit on write, chunk v2 append in place) | review APPROVE_WITH_FOLLOWUPS → round 1 accepted; M-08 38.5 MB/s (was 29; target 50); **merged** |
| M2-12 clipboard and keys end to end | reviews CHANGES_REQUIRED ×3 (type-ahead allow, click hijack, activation click) → accepted round 3; **merged** |
| M2-04 palette, keymaps, keyboard operation | **merged** (06ebba3): 53 commands in one registry, Ctrl+Shift+P palette over any focus, `keymap.toml` (bad file → one notice); desktop keyboard-only walk 35/35 (94/94 checks); gui gates win 522, linux 517 |
| M2-14 store follow-ups | **merged** (via lead-int4, linux 2529 / windows 2737): flush thread (writes no longer wait behind commits), idle index steps ≤ ~12 ms (was 143), checkpoint after a flood 13 ms (was up to 545), store alone ~80 MB/s; review CHANGES_REQUIRED (write ordering) → fixed. M-08 end to end ~35–40 MB/s: the session host (≈ 47 MB/s alone) is the limit; builder volumes restored lazily distort runs |
| M2-10 M2 exit | merged (3c9593b): `docs/progress/m2-exit.md` verdict **not met** — L, M, O, R, W pass; P0 21/24; Scenario H headless passes except M-08 (38.0 MB/s, host-limited); the window under a 1 GB flood fails (ingestion ~2 MB/s with a window, typing p95 567 ms, find stops before the end, head/removed rows unverifiable) |
| M2-15 window under a flood | **merged** with M2-15b (lead-int6): a client never slows ingestion (−5 % to +4 %); typing in the flood ratio 1.79; find starts where the user is; Ctrl+Home/End; the finished cell shows its end; the narrow-pane find bar. Reviews: APPROVE WITH FIXES ×2 → fixed. Gates linux 2554, win --gui 528; desktop H 34a3 all checks pass |
| M2-16 M-08 host data path + scratch volume | review APPROVE; **merged** (ee62e7c; linux 2538, windows 2746). Host stage 47.5 → 53–61 MB/s. Three confirming M-08 runs **43.7 / 52.2 / 47.6 MB/s** (median 47.6; each stage moves ~15 % with the builder, the CPU-only emulator too); the margin goes to M3 (M3-07, Spike S) |
| UI improvements | the human tried trial 3 (2026-11-20): "a good start"; UI improvements → M3-16, built on the human's list (question 7) |
| M2-13 Git Bash Prompt-level fixes | **merged** (8121cb3): resizes kept apart from pastes bash has not taken, readline woken (space, backspace) before the first paste after a resize — `[200~` measured 1/32 before, 0 after; a redrawn prompt is no output cell (6 stray cells in 50 runs before, 0 after); Windows 122/122 targeted |

**Main (2026-11-20 evening):** 8121cb3. `lead-int3` merged twice after green gates: 5e740e1
(windows ci 2718, ci --gui 493, linux ci 2510, ci --gui 488) and d331bae (linux ci 2519, windows ci
2727; GUI crates unchanged). First runs after the AWS outage found a store-thread panic (Tokio
timeout made outside its runtime) and test bugs, all fixed. Then: M2-02's restart race (a resize
or a second restart during a restart stopped the daemon) and M2-13's Git Bash fixes. Trial build 3
building. The PC ran short of memory (the human was using it): at most two local watchers, no
local builds; killed watchers' runs read from CloudWatch (`/console/remote`).

## Trial build (current): 9, M3 exit (2026-11-24)

`%LOCALAPPDATA%\console-dev\try\20261124-162146-665a\` (main f8e577ea). Start it with `console.exe`; the steps for
Scenarios B, I, J, K, P and Q are in `docs/progress/m3-exit.md`. New since trial 8: a click
into another notebook during an output flood takes the keyboard; typing stays responsive on
Windows during floods; fish runs end at once; large notebooks scroll at a flat cost.

## Trial build 8 (2026-11-23)

`%LOCALAPPDATA%\console-dev\try\20261123-220222-76be\` (main 5832d76c, release build on its own builder, 9 files
verified, now with the WSL2 agent and the Linux `console` in `wsl-agent\x86_64\`). Start it with
`console.exe`. New since trial 7:
- **WSL2 notebooks** (a PC with WSL and a distribution): Ctrl+Shift+N → "Ubuntu (WSL)" runs
  bash or zsh at Full level; `console show some.csv` works inside the distribution; close and
  reopen the window and the shell is still there; `wsl --shutdown` from a PowerShell notebook
  shows "Session ended — WSL stopped" with *Restart kernel* (⋯ menu).
- **Drag a file** onto a notebook: the path arrives quoted for that shell (`/mnt/c/…` in WSL);
  Ctrl+click a WSL `file:` link opens it through `\\wsl.localhost`.
- **Several windows:** Ctrl+Shift+P → *New window*; the terminal size follows the window that
  typed last; ⋯ → *Move to new window*; Ctrl+Shift+Q quits, and the windows come back on start.

## Trial build 7 (2026-11-23)

`%LOCALAPPDATA%\console-dev\try\20261123-080001-b7b3\` (main ed51216b, release build on its own builder, 7 files
verified; start and stop lines in its README.txt). Start it with `console.exe` (it opens
`console-gui.exe`, the window). New since trial 6:
- **Rich output:** in the PowerShell notebook, `Set-Content some.csv "a,b`n1,2`n3,1"`, then
  `& '<folder>\console.exe' show some.csv`: a table appears under that cell; click a column
  name to sort, Ctrl+C copies it. `console show` also takes images and Markdown. A finished
  run whose whole output is CSV, JSON or Markdown offers "View as table" / "View as Markdown".
- **Runbooks:** write `deploy.md` with a heading and three ```` ```pwsh ```` blocks
  (`Write-Output first-step`, `cmd /c exit 3`, `Write-Output never-runs`); Ctrl+Shift+P →
  *Open runbook…* → the file → PowerShell 7: three imported cells, nothing run. Alt+Shift+R
  lists the three commands (every character shown); Enter runs them and it stops at the
  failure ("Run all stopped at command 2 of 3").
- **Pins and bookmarks** on runs (cell header, Alt+Shift+P / K, *Show bookmarks*), the
  workspace clipboard setting (palette), export as runbook.
- **The command line:** `console daemon status`, `console ls`, `console runbook open|export`.
Trial 6: `try\20261122-224656-f94a`.

## M1 planned (2026-11-19)

Plan: `docs/progress/m1-plan.md` (11 work packages, three phases, three trial builds). The
human approved it on 2026-11-19 and asked for fully autonomous work overnight, as far as
possible (M1 and beyond). Phase 1 dispatched 2026-11-19: M1-01 … M1-06 (briefs in
`docs/progress/wp/`).

| WP | Title | Model | State |
|---|---|---|---|
| M1-01 | Contract C-2.1, host protocol 1.1 | opus | **merged** (57f3286) after review APPROVE_WITH_FOLLOWUPS; round 2 for follow-ups |
| M1-02 | Session engine at Full level | opus | **merged** (72e2359) after review CHANGES_REQUIRED → rounds 2–3 → APPROVE_WITH_FOLLOWUPS (follow-ups in M1-10 item 0) |
| M1-03 | Key encoder in `console-terminal` | opus | **merged** (04ed0f9) |
| M1-04 | Daemon core | opus | **merged** (0ed72a0) after four rounds (reviews CHANGES_REQUIRED ×2 → APPROVE_WITH_FOLLOWUPS ×2, follow-ups done): store thread, kernel manager, document service, first run, history, reconnect after a daemon restart, durable operation IDs, burst numbers (schema v3), fallback; Full-level kernel tests run on Windows and Linux |
| M1-05 | `console-text`, `console-document-view` | sonnet | **merged** (03c4e86) |
| M1-06 | Farm: trial builds, image tools, follow-ups | opus | **merged** (de9a389) after review CHANGES_REQUIRED (trial manifest forgeable through S3) → rounds 1–2 → approved; shared xtask rebuilt |
| M1-09 | Text input layer: input editor, live-cell key capture | opus | **merged** (645be11): desktop 19/19 (dead keys de/pl/sv, ja/zh/ko IMEs, UIA Edit, history, search, completion) |
| M1-07 | Daemon serving and sync | opus | **merged** (8a49813) after three rounds (review CHANGES_REQUIRED → APPROVE_WITH_FOLLOWUPS ×2 → APPROVE): sync publishers, client API, subscriptions, fetch, screens, input and paste order, size authority, completion (kernel, history, local paths only — never UNC/network/automount; OneDrive placeholders allowed), history queries |
| M1-10 | Prompt level: cmd and Git Bash | opus | **merged** (8dc585e, round 5 gating) after five rounds (reviews CHANGES_REQUIRED ×2 → APPROVE_WITH_FOLLOWUPS ×3): per-session prompt nonce learned only from a settled prompt; cmd settle rule; echo-anchored attribution; Ctrl-C → Interrupted when it ended the program; late Ctrl-C race narrowed (100 ms after stopped runs); §13.6 wording for the human (open question 4) |
| M1-11 | M1 exit: scenarios and metrics | sonnet | dispatched early (headless scenarios, M-05) |
| M1-08 | GUI notebook surface | opus | **merged** (all steps): the window on the real daemon; desktop Scenarios A, C, D, E, F pass on EC2 with screenshots (run 20261120-045953-5e76); v1 GUI code gone (S10–S12) |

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
| **C-2.0** | `console-domain` (§2), `console-protocol::{common, client}` (client protocol 2.0, §7), `console-protocol::host` (host protocol 1.0, §6.3); overviews `docs/protocols/{client,host}.md` | **declared** at 7c04278 after three review rounds |
| **C-2.1** | client protocol 2.1, host protocol 1.1: completion, history, sequenced operation IDs, cleared-here lines, `KernelSession::restore` | **declared** at 57f3286 (M1-01, review APPROVE_WITH_FOLLOWUPS; round 2 for the follow-ups) |
| K-0 | kernel channel messages (§4.3) | declared with ADR-102 |

## Work

| WP | Title | Model | Depends | State |
|---|---|---|---|---|
| M0-01 | Salvage audit (read-only) | opus | — | **merged** (d3710a2): `docs/progress/salvage.md`, deletion order S1–S14 |
| M0-02 | Contracts: domain, client and host protocols, codec benchmark | opus | — | **merged** (7c04278) after three review rounds (final APPROVE_WITH_FOLLOWUPS, follow-ups applied); 257 tests; codec: key event ≈0.5 µs, 50-row screen ≈100 µs, 64 KiB lines ≈0.45 ms per hop (indicative) |
| M0-03 | `cargo xtask remote`: EC2 build farm, images, guardrails | opus | — | DONE (≈$0.80, 17 spot instances, ≈2.5 instance-h): runs as standard user (Win Medium, `console-runner`; Linux `runner`), sccache warm, spot retry, self-destruct, sweep verified zero. Review: CHANGES_REQUIRED (no strict blocker; shell quoting as root, per-run task not removed, lease released on transient error, sweep depends on S3, timers lost on reboot); fix round 1 DONE (args as quoted array, task unregistered, persistent per-minute guard reading `ExpiresAt` from IMDS — reboot and idle shutdowns observed on both OSes, scoped SSM agent policy without `GetParameter`, 6-builder cap, `sweep --all` without S3; 214 tests). Re-review CHANGES_REQUIRED (PATH hijack to SYSTEM) → fix round 2 (full paths, ACL hardening with bake checks, deadline cap, launch lock, ≈$1.90 total) → APPROVE_WITH_FOLLOWUPS. **Merged** (7d27e74). Shared binary `%LOCALAPPDATA%\console-dev\bin\xtask.exe` built from main. Follow-ups (low): SYSTEM reads of runner files via SYSTEM-owned pre-created files; launch-lock expiry while held; bake check of directory owners and marker dirs; takeown before slot cleanup |
| M0-04 | Spike K: kernel loops, kernel channel, contract suite | opus | — | round 1 PARTIAL: PowerShell 7 and 5.1 **Full** (via `PSConsoleHostReadLine`, 21/21 contract tests, Defender clean, M-05 p50 0.3–1 ms indicative); Git Bash **Prompt** (MSYS2 cannot open inherited handles; only named pipes). Round 2 PARTIAL: `rebind` closes channel inheritance on Windows (probes: run-started programs hold nothing; profile-started ones hold dead handles; tests fail with rebind off; Defender clean). Independent review (Windows part): CHANGES_REQUIRED — blocker: incomplete input put PowerShell into `>>` block mode so later runs silently did not execute; plus channel open during bash hooks, token exported under `set -a`, `-NoProfile` passthrough, end marker lost on Ctrl-C at the end. Round 3 done; re-review of the Windows part: APPROVE_WITH_FOLLOWUPS (394/394; incomplete text → exit 1 with the parse error; probes clean). **Merged** (04439f2) after rounds 5–6 (Windows PowerShell text built per platform: script-block-logging warnings 108 → 0 on this PC; bash errexit and incomplete text; zsh hist_verify and hook recursion; K-0 principle and threat model in K.md). Linux round (≈$0.15): bash, zsh, pwsh **Full** on Linux arm64, 269/269 with starship, oh-my-zsh, bash-preexec, heavy `.bashrc` + `set -u`; M-05 p50 bash 1.7, zsh 0.3, fish 2.6, pwsh 0.6 ms. Lead decisions: k0 gains optional `O;RUN_ID;TOKEN` (start of a run's own output) and fish's `CSI 5 n` dependency; **fish not adopted at Full yet** (children hold the channel; `begin…end` wrapping to try before M3); pwsh 7 under AllSigned → Prompt fallback. Windows Server in-box ConPTY: 21/66 fail (known in-box limitation; EC2 image lacks the pinned ConPTY). Re-review of the Linux round running, then merge |
| M0-05 | Spike V: emulator library | opus | — | libghostty-vt 58/59 vs alacritty 55/59; after bulk row read: plain text 23 → 109 MiB/s (alacritty 23–35 same runs), SGR-heavy ~50 MiB/s, 172 KiB vs 2 MiB per instance. Round 3 (style cache, row multi-get, buffer reuse): plain 127 MiB/s (≈2.8× alacritty), SGR-heavy 58 MiB/s (1.1×); gains within noise by A/B. Decision libghostty-vt, pending Linux. Independent FFI review: APPROVE_WITH_FOLLOWUPS → round 4 (finish_run hardening, `parse.rs` follower, DECCOLM, kitty off in the library, byte bounds) → Linux round DONE: 219/219 on Linux arm64 and Windows EC2, x86_64 Linux cross-build checks; EC2 throughput libghostty-vt vs alacritty: plain 88 vs 42, TUI 160 vs 80, SGR-heavy 40 vs 43 MiB/s (SGR cost: library 36 %, Console's parser follow 29 %, row conversion 17 %). Re-review of rounds 4+Linux running; then merge, remove alacritty, ADR D-03. Follow-up: one-pass parser follow and cheaper row conversion |
| M0-06 | Spike E part 1: ConPTY fidelity | opus | — | **merged** (9a9791a), PARTIAL as planned: pinned ConPTY passes every §5.8 case; marker = `OSC n ; ASCII ST`; pending: kernel suite through both builds (after M0-04), EC2 in-box run |
| M0-07 | Retire the WMI broker (S1) and `console-wsl-host` (S2); WMI hygiene rule | opus | M0-01 | **merged** (a2a60d1) after review APPROVE_WITH_FOLLOWUPS and fix round 1; follow-ups folded into M0-09 |
| M0-08 | Store skeleton: C-2.0 schema, output chunks, line index, crash safety | opus | M0-02, M0-07 | PARTIAL (Linux pending): schema v1 with DB-enforced invariants, CRC'd chunks, 110 tests, kill test 80 kills clean, 100k lines written in 219 ms (debug). Review: CHANGES_REQUIRED (blank lines grew one chunk without bound until unreadable; a failed op could still commit); fix round 1 (encoded-size accounting, 2 M blank-line test, savepoints per op, chunk-row trigger) → re-review APPROVE_WITH_FOLLOWUPS → round 2 (Windows publish through one handle: flush, `FileRenameInfoEx` POSIX replace, flush). **Merged** (2fb8f55); store 119, platform 317, mux 191 tests. Pending: Linux run. Contract request: `KernelSession::restore` (C-2.1 candidate) |
| M0-09 | Daemon and client core on C-2.0; retire v1 runtime (S7, S9, client S10) | opus | M0-02, M0-07, M0-03 | DONE (≈$1): consoled serves C-2.0 (handshake, daemon status/stop, UNSUPPORTED otherwise, op log), console-client core, ports of integration-tests/console-ui/console; console-mux and console-blocks deleted; Linux 166/166, Windows 171/171 (+429 GUI on EC2); idle exit observed. Review APPROVE_WITH_FOLLOWUPS → short round → **merged** (b340705), PARTIAL: Windows lifecycle scenarios pending (**gap accepted by the lead** until a runner mode outside cargo's job exists); §12.4 elevation and `stop_daemon` force recorded as unenforced; Linux 172/172, Windows 177/177. For M1 before `input` is served: byte-bounded client event queue; op-log limits (input/resize/pane state are mutating) |
| M0-10 | Spike H: session hosts (`console-session`, `apps/console-host`) | opus | M0-02, M0-03, M0-05 | briefed; waits for M0-05 merge |
| M0-13 | Session host hardening (Spike H review follow-ups) | opus | M0-10 | **merged** (ff3ea04) |
| M0-14 | ADRs for §19.1 | sonnet | spikes | **merged** (74823cd) |
| M0-15 | Spec v2.1 (approved clarifications) | sonnet | M0-14 | **merged** (2a25df6) |
| M0-16 | Daemon idle-deadline race; host connection switch after `hello_ack` | opus | M0-09, M0-13 | **merged** (4b6fb43): race cause found (queued connect reset at endpoint close; random select order), fixed; 50/50 Linux, 20/20 Windows repeats; hosts switch only after an accepted `hello_ack` |
| M0-20 | Spike E part 1 last item: kernel suite through pinned and in-box ConPTY (this PC) | sonnet | M0-04, M0-06 | **merged** (106729c): pinned 52/52 shell-running tests pass; Windows 10 in-box 0/52 (hello marker never arrives) — kernel sessions require the pinned build; event log and Defender clean. **Spike E part 1 complete.** |
| M0-17 | Build farm: complete images (pinned ConPTY, vt library, GPUI Linux deps), Windows desktop mode, M0-03 follow-ups | opus | M0-03 | **merged** (final c5b88b2; rounds 1–2 at 4213a30, 642688f) after three reviews (CHANGES_REQUIRED ×2 → APPROVE_WITH_FOLLOWUPS, follow-ups applied): one run per builder; SYSTEM/root never act on runner-writable paths; bake builds as the runner and SYSTEM verifies and copies; read-only toolchain; shutdown backstop; spot interruptions detected and retried once; desktop mode (auto-logon password only in LSA; Medium). Per-user state on reused builders accepted and documented (HKCU lockdown and profile deletion dropped after three bakes). Images: Windows ami-0cf9b241fdcb3b12c (pinned ConPTY; vt x86_64 + aarch64), Linux ami-0989be5e446a4ea47. Windows 611/611 with pinned ConPTY required, Linux 449/449. ≈$10 in all. Follow-ups: bake IDs need a random suffix; per-run S3 scoping (results, cache, exit-code) |
| M0-18 | `cargo xtask ci` gates, CI workflow file, ADR references, console-wsl test | sonnet | M0-14 | **merged** (4ae656f): `xtask ci` runs all gates with a step table; Linux arm64 PASSED; Windows fails only the 2 procenv tests (fixed by M0-19) and 3 pinned-ConPTY sentinels (M0-17 image). Follow-ups for the next cleanup: remaining ADR citations (console-terminal, -render, -ui, protocol protos, xtask bootstrap/conpty/hygiene, root Cargo.toml, README), README gate table, procenv §6.6 → §6.7 |
| M0-19 | Windows identity variables from system sources (procenv) | opus | M0-11 | **merged** (7015ac0): token user's profile, known folders, account name; Windows 329/329, Linux 291/291; follow-ups: procenv cites §6.6 (should be §6.7); run `procenv_windows` once on an interactive desktop (M0-17 desktop mode) |
| M0-21 | One emulator library (remove alacritty); current ADR citations; README gates | sonnet | M0-17 | **merged** (bad79e8): libghostty-vt only; `cargo tree -i alacritty_terminal` empty; no stale ADR citations; Linux `xtask ci` PASSED 2,174/2,174, console-ui clippy clean; Windows: `check aarch64-pc-windows-msvc` needs the vt library in the image (next bake), one PowerShell 5.1 completion timeout (lead checking) |
| M0-22 | Spike I: text input and accessibility on pinned GPUI (EC2 desktop) | opus | M0-17 | **merged** (d613915): 22 cases on a real Windows desktop — dead keys/AltGr (de, pl, sv), modifier sides, ja/zh/ko IMEs (composition and candidates at the caret, exact commits), UIA Edit with Value/Text, polite live region all pass; gaps closed by a 129-line `gpui_windows` patch in `vendor/` (physical key, Pause/Scroll/Num Lock, reconversion) plus Console code (system caret for the emoji panel); IMM32 meets every case. **D-10 decided: keep GPUI with the patch (ADR-110).** Open for the human: §8.4 "TSF" wording. ≈$1 |
| M0-23 | Benchmark harness on v2: reference builders, §1.5 ids, baselines, noise table | sonnet | M0-17 | **merged** (4273c1b): `cargo xtask bench` on reference builders (c7g.4xlarge, c7i.2xlarge; `remote run --exclusive --instance-type`), C-2.0 codec, endpoint ping/connect, M-04 share, M-05 pwsh/bash, emulator throughput; 10 % gate, metrics with spread ≥ 7 % informational (`docs/progress/bench.md`); first baselines; review APPROVE_WITH_FOLLOWUPS (applied); < $2. Follow-ups: re-measure spreads on the final images; M-08 flood when the daemon serves output. Flaky v1 proptest found: `console-render viewport::tests::visible_range_matches_a_naive_scan` fails for line_counts [2,3,3,5,2], fanout 4, height 0, target 1, overdraw 0 (expected 0..1, got 0..0) — fix when the viewport is ported to `console-document-view` (M1) |
| M0-24 | Fresh-machine check (M0 exit): base Windows image, documented prerequisites, clone/build/test/run; `procenv_windows` on a desktop | sonnet | M0-17, M0-21 | **merged** (ad240b0) after review APPROVE_WITH_FOLLOWUPS (applied: no SYSTEM step on a resumed machine; terminate only what this invocation launched): `cargo xtask remote fresh` (base Windows Server 2025, on demand); run 4: all 12 README steps unmodified, ≈40 min, `xtask ci` passed (2,393 tests), dev window "Daemon: connected (version 0.1.0)", `procenv_windows` 12/12 interactive; README fixed; ≈$2.5. **M0 exit criterion met on Windows Server 2025**; a Windows 10/11 desktop PC run needs a person. Follow-up: `console daemon status` (F-044) |
| M0-25 | Windows gate green on EC2: first completion latency on builder images | sonnet | M0-17 | **merged** (d12dc10): cause = the builder volume's lazy restore from the image (first PowerShell start 34 s / 17 s, then 0.7 / 0.4 s), not PowerShell or Console; the contract harness pre-reads the shell's files once on builders only; Windows `xtask ci` passed twice; M1 fact: completion deadline must not block the loop (K.md "Cold start"); ≈$0.7. Follow-up: hydrate volumes at boot, then drop the pre-read |
| M1 | v1 retirements S4, S10–S12 (console-text, console-document-view, encoders into console-terminal, console-ui port; delete console-render, console-input, session.proto): moved to M1, mostly UI porting that needs Spike I's result | | | planned |
| M0-12 | Cleanup: delete `console-shell`, broker leftovers, hygiene rules per §14.2 | sonnet | M0-04, M0-07, M0-09 | **merged** (7c4d172): −10,600 lines; dep-direction and os-cfg rules per §14.2 with tests; Linux 898/898; Windows: only the 2 known procenv failures |
| M0-11 | `console-platform` on Linux: first runtime evidence | opus | M0-03 | **merged** (34ef5e3): cause was group-writable test roots (builder umask 002), not `/tmp`; tests use `0700` roots, no check changed, stricter assertions, new real second-user peer test (root run); arm64 cpuinfo model. Linux 444/444. Windows EC2: 2 procenv tests fail under batch logon (no USERPROFILE in `HKCU\Volatile Environment`) — pre-existing, follow-up below |

Open items and follow-ups: `docs/progress/m0-exit.md`, "Carried into M1".

Known flaky tests: `console-kernel::contract powershell::interrupt_at_the_end_of_a_run` — fixed by M1-10 round 4 (10/10 on a fresh builder; race narrowed, not closed, K.md); `consoled serving::a_full_kernel_completes_when_idle_with_history_after_its_items` — failed once under a slow Windows run (deadline-sensitive), passed on rerun; to fix in the next cleanup package.

Facts for every brief:
- Agent shells on the local PC run **elevated** (High integrity); SSM runs as SYSTEM on EC2.
  Evidence about jobs, DACLs, peer checks, and detachment counts only when run as a standard
  user (§12.4). M0-03 adds standard-user execution on builders.
- For the M1 daemon (from the M0-08 review): publish a run's pending lines before the delta
  that finishes it; publish every writer of a kernel session before `set_acked_seq`; commit a
  queued run before `submit_run`; keep one `PasteOrder` per kernel session.
- The shared `%LOCALAPPDATA%\console-dev\bin\xtask.exe` sent the main checkout's HEAD from any
  worktree until d4d5843 (2026-11-16 19:34); runs before that from worktrees are suspect.
  Rebuild and swap it (rename the old file, it may be running) after any change to
  `xtask/src/remote`.
- Agent worktrees are created from `origin/main` (`bb02d37`, the v1 briefs): every new agent
  first fast-forwards its branch to local `main`.

## Open questions for the human (default taken meanwhile)

**Answered 2026-11-21 (M3 plan) by the human:**

7. UI list: "we'll take it separately later" — M3-16 waits for that conversation.
8. WSL2 hardware: **yes** to a Windows bare-metal instance (about $8–9 an hour, at most 4 hours a
   day of WSL runs) if nested virtualization on c7i/m7i fails, "or run it locally if it works"
   (the human's PC; only if its WSL works, with the machine rules and the memory limits).
9. GPU instance for M-02/M-03/M-06: **yes** (about 3 hours in total, $3–6) — added to M3-02's farm
   work (a GPU desktop builder) and used by M3-17.
10. Linux desktop: **no, only WSL** — Linux evidence is EC2 runs and screenshots.

**Open since 2026-11-20 (M1):**

4. Spec §13.6 (accepted platform differences) rows from M1-10 (Prompt level). Default meanwhile:
   behave as described, label such runs unverified. cmd: "Console types a command only when
   cmd's prompt is the last thing shown and the terminal has been quiet for 150 ms; a program
   that prints cmd's prompt itself and then reads input without showing anything (for example
   `set /p x=` with an empty question) can receive the next queued command; a nested `cmd`'s
   prompt ends the outer run; `More?` continuation lines are typed when cmd asks for them".
   Git Bash: "boundaries are unverified (prompt markers carry a per-session code that programs
   cannot read, but no token per run)". New row: "PowerShell whose integration does not start |
   Prompt level, then Raw". From M1-02: "PowerShell cannot stop a running `TabExpansion2`; a
   stuck completion needs the kernel ended". These relax §4.9 for cmd, so they need your
   approval.
5. M-02/M-03 on a GPU instance (plan decision 5): asked at M1 exit with the EC2-desktop numbers.
6. Spec §10.2/§10.3 wording for the flood speed-up (M2-11, ADR-114, under review): output
   credit returns when lines are written to their chunk file (acknowledgement still only after
   the commit, so durability is unchanged); chunk files are appended in place and only new
   chunks are published by rename; the daemon's 1 MB tail means "not yet written". Default
   meanwhile: build and measure it behind the ADR (Proposed), and change the spec text only
   with your approval.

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

Checked by the lead 2026-11-18 22:20 local after `remote sweep --all`: **0 instances, 0 volumes,
0 open spot requests**. Kept between sessions: images `console-windows-20261118-202413`
(ami-0cf9b241fdcb3b12c, 34 GiB snapshot ≈$1.71/mo) and `console-linux-arm64-20261118-184316`
(ami-0989be5e446a4ea47, ≈$0.56/mo), the bucket (7.0 GiB, ≈$0.16/mo; transient prefixes expire
after 3 days, `cache/` after 14), IAM role, instance profile and scoped policy, security group
(no inbound), log group (7 days), default VPC.

## Cost

| Date (UTC) | Console month-to-date | Account month-to-date | Note |
|---|---|---|---|
| 2026-11-15 | $0.00 | $195 (incl. tax) | Account spend is earlier, non-Console usage (a c7a.8xlarge, ~85 h, gone); the human's own $100 budget is already exceeded by it |
| 2026-11-15 end | ≈$1.30 estimated (24 spot instances, ≈4.4 instance-h; budget figure not yet updated by AWS) | — | All from M0-03 |
| 2026-11-16 16:40 | $0.62 (budget `console-build-farm` and Cost Explorer, tag `Project=console`; 0.4 % of cap) | — | Session start; 0 instances; spot: c7g.2xlarge $0.051, c7g.4xlarge $0.067, r6i.xlarge (Win) $0.211, c6i.2xlarge (Win) $0.404 |
| 2026-11-18 22:20 local (M0 exit) | $6.37 per the budget (4.2 %; AWS lags about a day) | — | Estimated from the agents' instance-minutes, M0 in total ≈ $15–20 (today: M0-17 ≈$8, M0-24 ≈$2.5, M0-21/22/23 ≈$1–2 each, M0-25 ≈$0.7, lead runs ≈$0.5) |

Spot choice 2026-11-15: Linux arm64 c7g.4xlarge $0.0685/h; Windows m6i.2xlarge $0.409/h.

## Gates on main

| Commit | Where | Result |
|---|---|---|
| a2a60d1 (M0-06 + M0-07) | Windows 10 local (slot) | fmt ok; hygiene 0 violations; clippy `-D warnings` ok for console-pty, -platform, -client, consoled, integration-tests, xtask; nextest 1148/1148 passed (job cases print visible SKIPs inside cargo's job) |
| 4b6fb43 (after M0-18, M0-19, M0-16) | Linux arm64, EC2 | **`cargo xtask ci` PASSED**: fmt, hygiene, clippy, nextest 2,146/2,146, x86_64 Linux check, deny (Windows/Apple targets skipped with reasons) |
| be0a9c0 (after M0-17 rounds 1–2, M0-21, M0-22, hygiene fix for `vendor/`) | Linux arm64, EC2 | **`cargo xtask ci` PASSED**: nextest 2,176/2,176 (run 20261118-184738-c0ef). Windows pending M0-17 final image (aarch64 vt) and M0-25 (first completion latency on a fresh builder: powershell 5.1 fails at 32 s, pwsh passes at 46 s) |
| 6a881c3 (M0 exit: all of M0 merged) | Windows, EC2 builder image | **`cargo xtask ci` PASSED** (run 20261118-220658-c7c4): fmt, hygiene, clippy, nextest, check aarch64-pc-windows-msvc, deny; Linux at ad240b0 passed (same code apart from docs and the test-harness gate) |
| ad240b0 (after M0-17 final, M0-23, M0-24) | Linux arm64, EC2 | **`cargo xtask ci` PASSED** (run 20261118-211428-c4a7). Windows: fresh base image passes `xtask ci` (2,393 tests, M0-24); builder image waits for M0-25 |
| e0b225b (after M0-05, M0-12, lock and clippy fixes) | Linux arm64, EC2 | clippy `--all-targets -D warnings` on all default members: clean (M0-12 had left 3 xtask clippy errors; fixed by the lead). Rule from now on: every merge batch runs clippy **and** nextest on Linux |
| 1ca5cd6 (after M0-05) | Linux arm64, EC2 | nextest 2,074/2,075 (only deferred console-wsl) |
| 04439f2 (after M0-09, M0-11, M0-04) | Linux arm64, EC2 | nextest default members 2,140/2,143; failing only retiring `console-shell` (2) and deferred `console-wsl` (1) |
| 8cb2672 (after M0-02, M0-03, M0-08) | **Linux arm64, EC2 — first Linux run ever** | nextest default members: 2,444/2,511 passed, 67 failed. Clean: domain, protocol, store, terminal, xtask. Failing: v1 daemon/client/integration tests (54, being rewritten by M0-09), console-platform (9) + benchmarks (1) → M0-11, console-pty c10 → Spike K, retiring console-mux (2)/console-shell (2), deferred console-wsl (1). Common cause in sampled cases: tests put runtime dirs directly under `/tmp` (the check correctly refuses a world-writable parent). GPUI crates need Linux system libraries on the image (fontconfig etc.) — image follow-up |

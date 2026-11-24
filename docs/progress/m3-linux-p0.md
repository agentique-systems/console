# Linux P0 checklist (M3 exit)

Spec §13.1 rule 2: at M3 exit every P0 requirement that passes on Windows must pass on Linux,
with the same gates. This draft lists each P0 row of spec §16 with its Linux evidence so far and
what is still missing. M3-18 completed it at the exit (see m3-exit.md).

* **Window**: the Linux desktop driver (`apps/console/tests/linux`, AT-SPI and XTEST) on the
  farm's Xvfb desktop (Ubuntu 24.04 arm64, lavapipe, `runner` with bash as login shell), with
  the scenario list and checks of the Windows drivers (bash and PowerShell 7 for PowerShell and
  Git Bash). Named checks are in each run's `criterion/<scenario>/results.json`, screenshots in
  its `screenshots/`.
* **Headless**: `integration-tests/tests/scenarios_m1.rs` (A, C, D, E, F, G with bash on
  Linux since M3-03) and the integration and contract suites on a Linux arm64 builder.

Runs: **D1** 20261122-143228-46a0 at 3e4c99d (window: notebook A, C, D, E, F, G, O, R 49/49
checks, the daemon's copy of R's five loops whole; W 43/43, the daemon's copy of the loop whole;
workbench S, C, R, M, C2, L, P, K 93/95; Spike I first pass),
**D2** 20261122-150506-ed6e at 44b3f87 (window: workbench 95/95; Spike I 37/37, one KNOWN;
H in a debug build 16/17: typing during the flood failed, see F-020),
**H1** 20261122-152811-5a24 at 77603c7 and **H2** 20261122-173328-f238 at 462ccfd (H in the `bench` profile, 16/17 each, the same check failed; H2 measures where the time goes),
**S1** 20261122-154753-f93c at c75f03c (Scenario A on a headless sway, Wayland: 6/6 checks),
**H3** 20261122-181148-ae32 at 5239a4a (review round, `bench`: H with two floods, assistive
technology off and then on; 22/24, the two typing checks failed),
**D3** 20261122-183623-b16a at 1b813d8 (review round, `gpui_linux` patch applied: notebook A,
C, D, E, F, G, O, R, workbench S, C, R, M, C2, L, P, K, W and Spike I: 226 checks pass, one
KNOWN, one failed: Right Ctrl, which `xdotool` sent with Control_L),
**S2** 20261122-190336-fe27 at bc3efa6 (Spike I with `modifier-sides` pressed by key code through
XTEST: 41/41, one KNOWN),
**S3** 20261122-220201-0aed at ef932c6 (fix check: Spike I with the Compose key and AltGr released
as `Multi_key`: 44/44, one KNOWN),
**E1** 20261124-130352-cf0a at 96bbea22 (exit pass, arm64 X11: notebook A, C, D, E, F, G, O, R 49/49; workbench S, C, R, M, C2, L, P, K 95/95; W 43/43; J 18/18; 0 failed, 0 KNOWN),
**E2** 20261124-132128-5952 (A on sway, 6/6), **E3** 20261124-132708-e8c4 (x86_64 linux-x64: A 6/6, D E F G O R pass; one failed check in C, the window's close by itself; see m3-exit.md), **E4** 20261124-133521-5f1f (x86_64: the flood test, headless H and M-08 73.6 MB/s),
**E5** 20261124-125616-f1fa at 8714a400 (B 26/26, I 12/12, K 18/18 in the window; J 17/18, fixed and passed in E1),
gates: Windows `--gpui xtask ci --gui` 20261122-155301-ee63 at e2c14c3 (fmt, hygiene, clippy, nextest 550/550, aarch64 check, deny), Linux `xtask ci` 20261122-162912-927f at df3ed5c (fmt, hygiene, clippy, checks, deny ok; nextest 2,638/2,640: the two failures are `console-host::full` pwsh shell-start tests, known on fresh builders; headless scenarios A, C, D, E, F, G pass with bash), Linux `xtask ci --gui` 20261122-164731-0153 at 457610b (fmt, hygiene, clippy, nextest 550/550, deny ok; the x86_64 Linux and Apple cross checks of the GUI crates fail on their C dependencies, as before M3-03).

| ID | Requirement | Linux evidence | Missing for parity |
|---|---|---|---|
| F-001 | Notebook surface with a kernel from a profile | Window A (D1: the default view's bash notebook at Full level, editor focused; shot `a-1-open`); headless `scenario_a_first_notebook_runs_git_status` | — (on sway, Scenario A 6/6: S1) |
| F-002 | Input editor, multi-line, history | Window A, K walk (D1); Spike I: the editor is an AT-SPI editable text with caret and selection; dead keys, AltGr (de, pl, sv) in the editor; CLIPBOARD and PRIMARY (D1, D2) | History and completion keys not driven in the Linux window (headless `serving::history_*` covers the daemon side) |
| F-003 | Full-level bash (and pwsh) | Headless kernel contract suites (`console-host::full`, `full_kernels`) on Linux arm64; window: bash and PowerShell 7 notebooks (S, K) | — |
| F-004 | Full-level zsh, fish | zsh at Full with compsys: contract suite (M0-04, M2 run 20261121-122958-14e9), M3-05 (20261123-053738-8174: Ctrl-C ends a held completion in about 2 ms, channel copies unreachable from completion, substitutions, jobs and runs); M-05 e2e p95 zsh 7.3 ms | fish at Full: not adopted (fish 3.7 cannot keep the channel from its children; K.md "M3-05", spec §13.6 row kept); fish runs at Prompt: M3-05 type-ahead 20/20 (20261123-053738-8174), run end 15 ms after M3-19 |
| F-005 | Command cells: command, status, exit status, duration, cwd | Window A (`git status`: exact command, exit 0, duration, directory), headless A | — |
| F-006 | Live cells, interrupt, focus switching | Window E, F (D1: Ctrl+C ends `ping`, Interrupted, `$x` kept; Escape to the editor, click back), K walk (Ctrl+Shift+Up, Send the next key); Spike I `modifier-sides` (S2: Right and Left Ctrl and AltGr reach a program by side, with the physical key; `vendor/gpui_linux`) | Keypad keys are not told from the main row (GPUI's key name; the evdev code can do it) |
| F-007 | Alternate screen | Window D (nvim fills the pane, its screen readable through AT-SPI, one cell, no frames), W (nvim in a 2 × 2 layout across both restarts) | — |
| F-008 | Finished output as logical lines, reflowed per client | Window A, every output check reads the reflowed rows through AT-SPI | — |
| F-009 | Background output cells | Window G (D1: the cell finishes in 0.3 s, "done" in its own background-output cell); headless G with Full-level bash | — |
| F-010 | Kernel completion in the input editor | Headless kernel contract suites (completion) on Linux | Not driven in the Linux window |
| F-011 | Daemon-owned surfaces, documents, runs | Window C (same cells after reopen), W (daemon's copy read back), headless C | — |
| F-012 | GUI exit keeps kernels; reopen reconnects | Window C (restore 351 ms, the ping still live, the draft back), P, W (GUI closed 8 s, every process the same) | — |
| F-013 | Daemon crash keeps kernels running | Window R (D1: five kernels, daemon killed, a new one started by the window, every host and kernel the same process, each loop's 60 lines whole in the daemon's copy), W (daemon killed under four notebooks); headless `upgrade::scenario_r_…` (M2) | The update half of R (`upgrade.rs`) is headless only |
| F-014 | Workspaces, views, sidebar, splits, resize, focus navigation | Window S, R(resize), K (D1/D2), Scenario R's five-pane layout | — |
| F-015 | Layout persistence | Window P (same view, panes, widths, focused pane after a GUI restart), W | — |
| F-016 | Lifecycle actions | Window L (D1: dialog lists bash exclusive, PowerShell unaffected; Keep running → 1 detached), K (close view: 3 detached) | Kernel manager is P1 |
| F-017 | Kernel restart | Window M (D1: "Kernel restarted", run 1, last directory, earlier cells kept) | — |
| F-018 | Command palette, full keyboard operation | Window K walk (D2 all pass: palette, commands with keys, workspace and view from the palette, bash and PowerShell notebooks, split, focus moves, resize, a command, a live program entered and left, Send the next key (bash read the Escape), close view, keymap file's notice and keys) | The focused live cell has no accessible node (below) |
| F-019 | Search, including output not loaded | Window H (D2 and H1: Ctrl+F finds the line near the end of 5.2 million kept lines, "1 of 1" 0.5–0.9 s after typing, and the cell shows it) | — |
| F-020 | Output budgets, pruning, memory | Window H (H1, `bench` profile: 1,000 MB, 12,500,001 lines, the cell succeeds in 92.5 s; daemon 8 → 103 MiB, window 168 → 186 MiB; "earlier output removed" above the head, "5,264,876 lines hidden", Ctrl+Home/End; the daemon's copy: all lines counted, first kept line 7,235,025, the needle and the end there) | **Typing in another notebook during the flood (M-03 × 2) fails in the Linux window**: debug build p95 1,272 ms against 25 ms idle (D2); `bench` build: no typed glyph showed within 2 s while the flood ran (H1); in H2 the window used 267 s of CPU during the 52 s flood (about five cores: lavapipe renders on the CPU), the daemon 25 s, and typed keys reached neither the screen nor the AT-SPI text within 10 s. H3 (accessibility text refreshed at most every 250 ms): with assistive technology off (the window off the AT-SPI bus) the flood ran 49.3 s, the window used 246 s of CPU, and none of three typed glyphs showed within 3 s; with it on, 48.9 s, 245 s, none of three. Accessibility is not the cost. Headless typing (M2) is unaffected; the window's cost under a flood on Linux is M3-17's (Spike S, M-06) |
| F-021 | Daemon autostart, detachment, single instance, idle exit | The window starts its daemon (`setsid`: the builder's user has no user manager here) and starts it again after a kill (R, W); platform contract tests on Linux | Daemon and hosts in `systemd-run --user --scope` units (random names, a start marker against double starts, a logged fallback): M3-05, `xtask ci --user-manager` 20261123-055217-b577 (2,773/2,773); `docs/platform/linux.md` |
| F-022 | SSH and nested shells as live cells | Window O (D1: `ssh` to a user sshd on 127.0.0.1 stays live until the connection ends; the remote side read exactly `bye`: no title, clipboard or other answer injected); headless `ssh_stays_live…` (M2) | — |
| F-023 | Pinned ConPTY, Job Objects, named pipes | Not applicable on Linux: POSIX PTY, process groups, Unix sockets (spec §13.2), covered by `console-pty` and `console-platform` suites in the Linux gates | — |
| F-047 | Contributor workflow with cargo and xtask | Linux `xtask ci` and `xtask ci --gui` (gates above: pass but for two known pwsh start tests and the GUI crates' cross checks) | Fresh Ubuntu 24.04 README check, nine steps, the dev window opened and connected: 20261123-081647-a54b |

## What the window found on Linux (fixed in `console-ui`, M3-03)

* Output and live screens were not readable by Orca: AccessKit gives a `Terminal` node AT-SPI's
  Text interface only with text runs, and the region was one value. Each region now carries its
  text as one text run per line (`terminal/element.rs`, `text_runs`).
* The terminal font was a proportional fallback set in cells (spaced-out letters): GPUI's
  Linux text system knows no fontconfig alias, and `monospace` named no font. The Linux
  families are now named (`terminal/metrics.rs`).
* PRIMARY did not exist (spec §8.4): a selection in the editor now becomes PRIMARY, and a middle
  click pastes PRIMARY in the editor and in a live cell.
* A dead key in a live cell reached the program as a stray character before the composed one
  (GPUI's Linux compose marks the accent, then dispatches the key without a character); it now
  sends nothing (`keys/mod.rs`, Linux only, the dead key alone).
* Review round: a region's accessibility text follows streaming output at most every 250 ms,
  with a trailing refresh (`terminal/element.rs`, `A11Y_REFRESH_INTERVAL`); a drag released
  outside the editor takes PRIMARY; a middle click during a history search pastes where it was
  clicked, in the entry shown. Fix check: the keys inside a Compose key sequence reached a
  program (the composition is empty until it ends); they are kept back now (S3).
* Modifier sides, AltGr and the physical key: the `gpui_linux` patch (`vendor/gpui_linux`,
  Spike I gap L1), read in `keys/native.rs`.

## Open for parity

* Keypad keys by location on Linux (Spike I gap L2): the evdev code is there now.
* A live cell's new output is not announced (no live region in the window, all platforms;
  spec §8.5).
* The focused live cell is an element without a role: AT-SPI (and UI Automation) announce the
  whole window when it takes the focus (GUI log: "focused element … has no accessibility node").
* The window under a flood on Linux (F-020 above): typing in another notebook is not served
  while the flood runs, with or without assistive technology (H3).
* Scenario B on Linux (M3-18), the x86_64 pass (M3-18), fish Full and systemd units (M3-05).

# M3 exit report — Rich notebook, Linux window, WSL2, scale

Date: 2026-11-24. Spec: `docs/spec/Console_Specification_v2.1.md` §17 (M3), §16, §18, §1.5, §13.1.
Plan: `docs/progress/m3-plan.md` ("Exit evidence"). Work packages M3-01 … M3-19
(`docs/progress/wp/`); M3-16 (UI improvements) waits for the human's list and is not part of
this exit. **macOS is deferred entirely** (human decision 2026-11-23): there are no macOS rows.

Every result names its run. Run IDs are `xtask remote run` IDs. The exit set was run at three
commits of the `M3-18` branch, which differ from main's `336d1fdb` only in
`apps/console/tests/**`, screenshots and docs (no product code):
`8714a400` (new Linux drivers for B, I, J), `96bbea22` (Linux J waits for the plain CSV output),
`a0fd1c3c` (the same wait in the Windows driver). The gates run on the last commit (see
"Gates").

## Summary

M3 is **met with named shortfalls**. Every scenario row of the exit table has evidence on
Windows and Linux; P and Q ran on a WSL2 desktop builder; Spike S was confirmed from M3-17 and
M3-19; the P0 parity set passes in the Linux window (arm64 X11, A also on sway) and headless;
one x86_64 Linux pass passes (A in the window, H headless, M-08 73.6 MB/s). What is not met is
performance on software rendering and one WSL throughput target (see "Shortfalls").

## Exit evidence

Counts are named checks of the run's `results.json`; "ok" means 0 failed checks.

| Scenario | Windows | Linux |
|---|---|---|
| **B** Iterate | Desktop `-Scenario B` **26/26** (20261124-134121-e1cf @96bbea22); shots `b-1-history`, `b-2-compare`, `b-3-diff`, `b-4-markdown`, `b-5-notes-moved`. Headless `notebook_features::run_again_keeps_history` is in the `xtask ci` gate | Same checks through AT-SPI, new driver `tests/linux/iterate.rs`: **26/26** (20261124-125616-f1fa @8714a400), same fixture crate (`cargo test` fails, edited in place to `cargo test parser`, history, compare, notes); same shots |
| **I** Runbook | **13/13** (e1cf): 0 runs after open, confirmation lists 3 (the padded command whole), runs 1 and 2 and stops, cell 3 not run, export round trip, `console runbook` CLI; shots `i-1-open`, `i-2-confirm`, `i-3-stopped` | **12/12** (f1fa), new driver `tests/linux/runbook.rs`; the blocks are `pwsh` (PowerShell 7 of the image), the failing one is `sh -c 'exit 3'` |
| **J** Rich result | **19/19** (20261124-140437-e7c8 @a0fd1c3c; the first pass, e1cf, failed one check, the driver read the CSV output before it arrived; fixed in the driver, not the product): table attached to the run, sorted by click and key, copied as TSV, find hits the fallback text, image, three error items, over-1 MB/over-cap payloads leave GUI and daemon alive; shots `j-1`…`j-4` | **18/18** (20261124-130352-cf0a @96bbea22), new driver `tests/linux/rich.rs`, in bash; the invalid payload is sent to the CROP Unix socket by `python3`; shots `j-1`…`j-4` |
| **K** Two windows | **19/19** (e1cf); shots `k-1`…`k-3` | **18/18** (f1fa), X11 through AT-SPI, `stty size` follows the last window that typed; shots `k-1`…`k-3` |
| **P** WSL2 | **15/15** (WSL desktop builder m7i.2xlarge, 20261124-145019-8064 @ff76a311): detected "Ubuntu (WSL)" profile, Full level, WSL tag, `console show results.csv` inside the distribution, same host and agent PIDs across GUI quit and reopen, `wsl --shutdown` from a pwsh surface gives "Session ended — WSL stopped" with *Restart kernel*, daemon and native PIDs unchanged; shots `p-1-profile`, `p-2-show`, `p-3-stopped` (an earlier attempt, 20261124-141101-af5f, was lost to a spot interruption before the test started) | n/a (Windows-specific, §18) |
| **Q** Mixed environments | **5/5** (same run): root `C:\src\app`; the drop gives `'C:\src\app\file.txt'` on PowerShell and `'/mnt/c/src/app/file.txt'` on WSL bash (the drag comes from the driver's own OLE source: Explorer's synthetic drag does not reach the window on the farm); Ctrl+click on a `file://` link opens `\\wsl.localhost\Ubuntu\home\runner\notes.txt`; shots `q-1-drop`, `q-2-link` | n/a |
| **Spike S** | Not re-measured; see "Spike S" below (M3-17, M3-19) | same |
| **P0 parity** | — (M2 evidence, re-gated by the Windows gates) | A, C–H, L, M, O, R, W in the window and headless: see `m3-linux-p0.md` (window 20261124-130352-cf0a: notebook A C D E F G O R 49/49, workbench S C R M C2 L P K 95/95, W 43/43, J 18/18 with its one earlier miss fixed; H in the window: M3-17/M3-19 runs, below) |
| **Extra: x86_64** | — | `linux-x64` image `ami-0130771492cb97499`: A in the window (20261124-132708-e8c4 @96bbea22: A 6/6, C D E F G O R pass except one check, see Shortfalls), H headless and M-08 (20261124-133521-5f1f: the flood test passes, **median 73.6 MB/s**, live cell p95 during the flood 1.46 ms against 2.03 ms idle) |
| **Gates** | `xtask ci` 20261124-164442-7720 (3039/3039) and `--gpui xtask ci --gui` 20261124-170647-e3d0 (692/692) at f8e577ea; desktop A smoke 31/31 (e1cf). Two earlier gate attempts at f8e577ea (154729-5f3b, and a first GUI gate) were lost to spot interruptions and rerun unchanged | `xtask ci` 20261124-153300-0ece (2851/2851) and `--gpui xtask ci --gui` 20261124-154031-1395 (698/698) at f8e577ea (fmt, hygiene, clippy, checks, deny ok); A on X11 20261124-130352-cf0a; A on sway 20261124-132128-5952 (6/6) |

Windows desktop A smoke: 31/31 checks (e1cf). Scenario G on Windows is in `crates/console-ui/examples/m1_scenarios` (M1), unchanged.

## Shortfalls

| What | Numbers | Cause | Destination |
|---|---|---|---|
| Linux live cell during a flood | 4.5–5.6 × its idle p95 (target 2 ×) | the daemon's single thread and lavapipe; ADR-118 gave Windows two worker threads | M4: a Linux GPU desktop to separate rendering from the window's own cost; live-cell hops on Linux |
| Linux typing in another notebook during a flood (H in the window) | 2.4–2.8 × idle, 0 of 80 keys lost, p95 60–67 ms | software rendering (lavapipe: the window uses about five cores in a flood); accessibility is not the cost (H3) | M4, with the GPU run |
| Fetch latency behind store writes | a distant fetch under 20 floods waits 222 ms on the store thread's queue | the store's one writer thread serves reads in order | M4: a read path beside the writer |
| WSL M-08 | 34.8 MiB/s (target 50); the distribution's own terminal tops at 60.6 | per-frame work through the agent, not the pipe (164–265 MiB/s) | M4 / bare-metal measurement |
| x86_64, one check in C | "the window closes by itself" failed once in 20261124-132708-e8c4 (the window did not leave within 20 s of the close request); it passed on arm64 X11 (cf0a, 49/49) and A, D, E, F, G, O, R passed in the same run | not established: the check is the driver's WM close; no product failure was seen | rerun at M4's first desktop run; no change made |
| Windows M-05 end to end | p95 3.7–5.9 ms after M3-19 (was 12–23) | met | — |
| Linux P0 gaps (`m3-linux-p0.md`) | keypad keys by location, live-region announcements, the focused live cell has no accessibility node, history and completion keys not driven in the Linux window | GPUI and AccessKit limits | M4 (accessibility baseline), M3-16 for the live-cell node |
| fish at Full | not adopted: fish 3.7 cannot keep the channel from its children; fish runs at Prompt | §13.6 row kept | recorded in the spec's §13.6 |
| Deferred to M4 | Windows and Linux items listed in "Not in M3" of the plan (installers, kitty protocols, docking, kernel manager, reboot restore, accessibility baseline, settings UI, the fuzzing campaign) | scope | M4 |
| Foreign and ended CROP tokens refused | covered by `console-host` crop tests and the M3-11 review; the desktop J driver does not send them | the window cannot hold a foreign token | none |

## Spike S

Not re-measured (brief). `docs/progress/spikes/S.md` and `bench.md` (M3-17 at 0a80869a,
M3-19 at 96983775 and bdcff0bc): M-06 CPU frame p95 flat from 1k to 10k cells (Linux 3.6–5.1
ms, Windows 1.7–1.9 ms, Windows GPU 3.4–3.6 ms); M-10 met (20 × 250 MB: daemon ≤ 155 MiB, hosts
≤ 27 MiB, flat; pruning and IPC flat; distant fetches 0.2–0.5 ms single, 222 ms under 20
floods); M-08 medians Windows 57.7, Linux arm64 53.1 MB/s (targets 55 and 50); x86_64 73.6
here. H in the window passes on the Windows desktop and on the Windows GPU builder.

## Trial builds

Trials 5–8 are listed in `STATUS.md`. This one: `%LOCALAPPDATA%\console-dev\try\20261124-162146-665a\` (the exit commit f8e577ea, a release build on its own builder, 9 files verified against the list SSM reported; includes the WSL2 agent and the Linux `console` in `wsl-agent\x86_64\`). Steps:

1. Start `& "$env:LOCALAPPDATA\console-dev\try\20261124-162146-665a\console.exe" --channel try-20261124-162146-665a --data-dir "$env:LOCALAPPDATA\console-dev\try\20261124-162146-665a\data"` (its `README.txt` says how to stop it).
2. **Iterate (B):** in the PowerShell notebook run a failing command, Ctrl+Up, F2, edit, Enter: the same cell shows run 2 and "1 earlier run"; Ctrl+Shift+H lists the runs; Alt+Shift+C compares them. Alt+Shift+B adds a note.
3. **Runbook (I):** `console runbook open deploy.md` (a file with three `pwsh` blocks), Alt+Shift+R lists the commands, Enter runs them and stops at the first failure.
4. **Rich result (J):** `console show results.csv` gives a table (click a header to sort, Ctrl+C copies TSV); `console show chart.png` an image.
5. **Two windows (K):** Ctrl+Shift+P, "New window"; type in each; the terminal size follows the last window that typed.
6. **WSL2 (P, Q)** on a PC with WSL: Ctrl+Shift+N, "Ubuntu (WSL)"; `console show t.csv` inside it; drag a file onto each notebook; `wsl --shutdown` in PowerShell shows "Session ended - WSL stopped", then Restart kernel. For Full level in WSL the trial carries the agent; otherwise a labelled fallback runs.

## Evidence not run again

H in the Linux window (1 GB flood in the `bench` profile) is not rerun: its numbers are
`m3-linux-p0.md` runs H1–H3 and M3-17/M3-19; the code those runs measured changed only in
M3-19 (the pacing and the daemon's threads), whose runs are cited in the shortfalls.

# M2 exit report — Workbench (Windows)

Date: 2026-11-21, final after M2-15, M2-15b and M2-16 (lead). Spec: `docs/spec/Console_Specification_v2.1.md` §17 (M2), §16, §18, §1.5, §10.3.
Work packages M2-01 … M2-14 (`docs/progress/wp/`). Exit: *all P0 requirements pass on Windows;
Scenarios H, L, M, O, R pass; a realistic workflow (API server, tests, shell, notes) survives GUI
restart and daemon restart without losing a process.*

Every result below names its run. Run IDs are `xtask remote run` IDs; the commit is the worktree
`HEAD` the run was built from: main's `dc2c29f` plus this package's commits, which touch only
`apps/console/tests/**`, one dev-dependency (`console-domain` in `apps/console/Cargo.toml`,
`Cargo.lock`), screenshots and docs. Product code is exactly main's. Windows builders are EC2
m6i/c6i-class (Windows Server 2025, 8 vCPU); desktop builders have a basic display adapter
(800 × 600, software rendering), which is why the window screenshots are small
(`docs/progress/m2-exit-shots/`).

## Exit criteria

| Criterion | Result | Evidence |
|---|---|---|
| All P0 requirements pass on Windows | **Met.** 23 of the 24 P0 rows pass on Windows; F-004 (zsh, fish) is not Windows. F-019 and F-020 pass in the window since M2-15/M2-15b (desktop 20261121-222449-34a3) | P0 checklist below |
| Scenario L (close a view) | **Met**, headless and in the window | Headless `workbench::closing_a_view_ends_only_the_kernels_the_user_chose` (windows 20261121-122512-9e6b); window: dialog lists PowerShell with Keep running / End, Git Bash "also shown in another view, not affected", Keep running leaves it detached (`1 detached` in the status bar). Desktop 20261121-112938-a2e8, checks L 5/5, shots `l-1-dialog`, `l-2-closed` |
| Scenario M (restart kernel) | **Met**, headless and in the window | Headless `workbench::a_kernel_restarted_after_exit_starts_in_the_last_directory` (same run); window: `exit`, notebook menu, Restart kernel; a "Kernel restarted" cell, run numbers start at 1, the last working directory, earlier cells kept. M 7/7, shots `m-1-ended`, `m-3-after` |
| Scenario O (SSH and untrusted output) | **Met** on Linux with a real `sshd`; on Windows for the PowerShell kinds (see caveat) | Linux arm64 20261121-122958-14e9: `bash` and `zsh` `ssh_stays_live_and_untrusted_output_injects_nothing` — the cell stays live until the connection ends and the remote side received exactly `ESC[2;1R` (its own cursor-report request answered) and `bye\n`: the title-setting sequence and the title-report request injected nothing. Windows 20261121-122512-9e6b: PowerShell 7 and Windows PowerShell 5.1 against the builder's OpenSSH `sshd`: live until the connection ends, remote side received `bye\n`. File-based kitty graphics rejected, OSC 52 asks once: M2-08 engine tests (411/411 on both OSes) |
| Scenario R (engine crash and update) | **Met** | `upgrade::scenario_r_…` windows 20261121-122512-9e6b: `scenario R: tick lines before the crash [49, 49, 49, 49, 49], after it [201, 201, 201, 201, 201], after the upgrade [376, 389, 389, 389, 391]` (five kernels, every cell complete and in order, daemon killed, new daemon, then a newer build adopting the hosts); linux arm64 20261121-122958-14e9: `[50, 50, 50, 50, 50]`, `[204, 205, 204, 204, 204]`, `[358, 358, 358, 358, 357]`. Also in the window: scenario W's daemon kill |
| Scenario H (huge output) | **Passes, except M-08's margin.** Memory, retention, collapse with head and tail, "earlier output removed", search near the end, and typing in another surface within M-03 × 2 all pass, headless and in the window (34a3: ratio 1.79); ingestion **median 47.6 MB/s against 50** (43.7 / 52.2 / 47.6; the builder decides the spread), carried to M3 | see "Scenario H" (runs 20261121-190930-3379, -192248-dc42, -194043-5dc3, -222449-34a3) |
| Realistic workflow W | **Met** | Desktop 20261121-114545-37c6 (one test, 0 failed checks): four notebooks, GUI closed and opened, daemon killed and restarted by the window, no process lost; see "Scenario W" |

## Scenario W — the realistic workflow

`apps/console/tests/workbench.{ps1,rs}` `the_workflow_on_a_desktop` (`-Scenario W`), on an EC2
desktop builder, the real `console.exe`, real `consoled.exe`, real hosts and shells, keys and
clicks through the window, state read through UI Automation and `Get-Process`. One workspace,
one view, four PowerShell notebooks in a 2 × 2 layout (shot `w-w1-before-gui-restart`):

| Pane | What runs |
|---|---|
| top left | the API server: `python server.py`, a live cell; a small `ThreadingHTTPServer` on 127.0.0.1:8765 that answers `pid=<its pid> start=<its start time>` |
| top right | the test loop: `.\loop.ps1 200`, a live cell; `Invoke-WebRequest` to the server every two seconds, printing and appending `tick N <status> pid=… start=… loop-pid=… t=…` |
| bottom right | a plain shell: `$wstate = 'kept-across-restarts'`, `"w-shell-pid=$PID"` |
| bottom left | notes: `nvim notes.md`, insert mode, `unsaved-notes-w` typed and never saved |

Sequence: (1) the window is closed through its close message and left closed for 8 s, then opened
again; (2) the daemon (the one process of its image in that user's session, looked up by path) is
killed with `Stop-Process`, and the window is left alone; (3) the loop runs to its 200th tick;
(4) nvim is quit with `:q!` and the server with Ctrl+C. After (1) and after (2) the driver
checks the following, each as a named check:

- every `console-host` process, the Python server, and every `nvim` process of before is still
  there with the same PID **and the same start time**;
- the server answers, and its answer (its PID and start timestamp) is the same as before;
- the loop kept going while no window was open (15 → 20 tick lines during the 8 s);
- the same four panes (same pane IDs) with none "ended", "lost", or "failed";
- the shell keeps `$wstate` and answers the same `$PID`;
- the notes editor still holds its unsaved text, checked by writing a copy with
  `:silent w! file` from insert mode (the buffer stays modified; `notes.md` is never written),
  and nvim still fills its pane (shots `w-w2-after-gui-restart`, `w-w5-after-daemon-restart`:
  the same nvim screen, `-- INSERT --`, `notes.md [+]`, `unsaved-notes-w`).

At the end: the loop's file `tick.log` has ticks 1 … 200, each once, in order, every one answered
200, all from one server process, all in one kernel process, the largest gap between two ticks
2.16 s (so nothing stalled during either restart); and, **as the daemon holds it** (history
query for the loop's run, then `fetch_output` from line 0, in `workbench.rs`): 200 lines, ticks
1 to 200 each once in order, all 200. The window started its new daemon by itself within the
check's 90 s (new daemon `7572` for old `4940`, run 114545-37c6).

Not a pass of anything more than that: the window's accessible text holds only the rows shown,
so completeness is checked against the daemon's copy and the file, not through the window; the
loop's finished cell was not scrolled to its end (shot `w-w7-loop-done` shows ticks 63–64 of
200): see "Open points" 3.

Runs: 20261121-111624-1866 (first full pass of the process checks; its one failing check was the
window-text check described above, replaced), 20261121-112938-a2e8 (all three desktop tests in
one run: W 43/44, the same single check), **20261121-114545-37c6 (final, at `5d7fb61`: 1 test,
0 failed checks, 454 s)**.

## P0 checklist (spec §16, Windows)

"Pass" means the named test or run passed on Windows at a commit after the last product change
(non-GUI crates are unchanged since `f6cb5cd`: the lead's gates `windows ci 2727/2727`
(20261120-220928-6a89) and `linux-arm64 ci 2519/2519` (20261120-215925-8ea1); GUI crates were
last changed by M2-04 and gated `windows ci --gui 522/522` (20261121-100957-fdc8),
`linux-arm64 ci --gui 517/517` (20261121-102625-c8c3)). "Run 1" is windows
`direct-nextest` of `console-integration-tests`, `console-host`, `consoled` at `dc2c29f`:
**358/358, 0 failed** (20261121-103646-1aee). "Run 6" is windows 20261121-122512-9e6b (22/22 with
output shown). "Desktop 4" is 20261121-112938-a2e8 at `b587b69`: notebook window A, C, D, E, F
**31/31 checks**; workbench S, C, R, M, C2, L, P, K **94/94 checks**.

| ID | Requirement | Evidence on Windows | Result |
|---|---|---|---|
| F-001 | Notebook surface with a kernel from a profile | Scenario A headless (`scenarios_m1::scenario_a_…`, run 1, run 6); window A 6/6 (desktop 4, shot `a-2-git-status`) | Pass |
| F-002 | Input editor, multi-line, history | A; `serving::history_is_filtered_by_directory_and_paged` (run 1); window: K walk types and runs commands (desktop 4); text input M1-09 desktop 19/19 (dead keys, IMEs) | Pass |
| F-003 | Full-level pwsh 7, Windows PowerShell 5.1, bash; Prompt cmd | `console-host::full` (pwsh, powershell, bash on Windows where Full applies; zsh skipped on Windows), `console-host::prompt` (cmd, Git Bash, pwsh prompt-level), `console-integration-tests::full_kernels` (run 1: all pass) | Pass. Bash on Windows is Prompt level only (spec §13.6, Git Bash) |
| F-004 | Full-level zsh, fish | P0 on their platforms | **Not Windows.** Linux: zsh passes the contract suite (run 14e9 above: `zsh::ssh_stays…`; M0-04: 269/269); fish is not at Full level yet (lead decision, M0-04): named gap for M3, not a Windows gap |
| F-005 | Command cells with command, status, exit status, duration, cwd | Scenario A (`git status`: exact command, exit 0, duration, cwd); `full_kernels::a_full_kernel_queues_numbers_and_records_its_runs` (run 1) | Pass |
| F-006 | Live cells, interrupt, focus switching | Scenarios E, F headless (run 6) and window (E 8/8, F 7/7; shots `f-2-after`); K walk (Escape, Ctrl+Shift+Up, palette over a running program) | Pass |
| F-007 | Alternate screen | Scenario D headless (run 6) and window (D 4/4); W: nvim in a pane of a 2 × 2 layout | Pass |
| F-008 | Finished output as immutable logical lines, reflowed per client | A; `serving::a_run_of_100000_lines_is_fetched_in_pages`; sync property tests in the gates | Pass |
| F-009 | Background output cells | Scenario G headless (run 6: `scenario_g_background_output_lands_in_its_own_cell`, `…fifty_git_bash_runs_back_to_back`) | Pass (window G: M1-11 `git_bash.ps1`, not re-run) |
| F-010 | Kernel completion in the input editor | `serving::completion_answers_within_its_deadline_from_history_and_paths` (run 1); kernel contract suites; M1-09 desktop (completion list, UIA) | Pass |
| F-011 | Daemon-owned surfaces, documents, runs in the store | Scenario C (run 6; window C 6/6); storage tests in the gates; W's history query reads the run back from the daemon | Pass |
| F-012 | GUI exit or crash keeps kernels running; reopen reconnects | Scenario C; **W**: GUI closed, open again, same four notebooks and processes | Pass |
| F-013 | Session hosts; daemon crash and upgrade keep kernels running | Scenario R (run 6) and the three further upgrade tests; **W**: the daemon killed under a running window | Pass |
| F-014 | Workspaces, views, sidebar, splits, resize, focus navigation | `workbench::*` (6 scenarios, run 6); window S 13, R 1, K 35 checks (desktop 4; shots `k-3-three-panes`); `console-ui` GUI tests in the gates (522) | Pass |
| F-015 | Automatic layout persistence | `workbench::surfaces_with_kernels_in_two_views_survive_a_daemon_restart` (run 6); window P 6/6 (same panes, widths, focused pane, shot `p-2-restored`); W: the 2 × 2 layout returns twice | Pass |
| F-016 | Lifecycle actions (§3.10) | Scenario L; `workbench::{closing_a_view…, deleting_a_workspace…, a_deleted_surface…, a_view_archived…}`; the §3.10 property test (96 cases) in `consoled` (run 1) | Pass. The kernel manager is P1: "visible in the kernel manager" is shown by the status bar's "1 detached" count (`l-2-closed`) |
| F-017 | Kernel restart on the same surface | Scenario M (above) | Pass |
| F-018 | Command palette and full keyboard operation | Window K 35/35 (palette, 53 commands with keys, workspace and view from the palette, notebooks, split, focus, resize, running program entered and left, keymap file; shots `k-1-palette`) | Pass on Windows. macOS keys untested (M4); no key leaves a pass-through program (spec silent) |
| F-019 | Search in a cell and a surface, including output not loaded | Store and daemon: `hub::search_tests`, store search tests (M2-05); `console-client::find` tests on 5,000,000 lines (M2-15, M2-15b); window: desktop 20261121-222449-34a3 — Ctrl+F finds the line near the end of 5.3 M kept lines in 0.6 s and shows it | **Pass** |
| F-020 | Output budgets, pruning, memory model | Store budget tests; headless flood (kept 476 MB under 500 MB, daemon 14 → 25 MiB); a subscribed, fetching or never-reading client costs ingestion −5 % to +4 % (`console-client/tests/flood.rs`, Linux 20261121-183153-f081); window flood 34a3: daemon 15 → 89 MiB (the 64 MB chunk cache), "earlier output removed" and "5,297,298 lines hidden" shown | **Pass** |
| F-021 | Daemon autostart, detachment, single instance, idle exit | `scenarios::*` platform contract tests (run 1: sixteen daemons leave one, crashed daemon replaced, detachment from a job with and without breakaway, idle exit, 2,000 connect cycles leak nothing); W (the window starts the daemon again) | Pass |
| F-022 | SSH and nested shells as live cells | Scenario O (above) | Pass; the injection proof is Linux (Windows' ConPTY swallows input sequences, M2-08) |
| F-023 | Pinned ConPTY, Job Object containment, named-pipe IPC | Windows jobs run with `CONSOLE_REQUIRE_PINNED_CONPTY=1`: `console-pty`, `console-session`, `console-host` suites and the platform tests (run 1, `windows ci 2727/2727`); every desktop and headless scenario runs through the pinned ConPTY | Pass |
| F-047 | Contributor workflow: native build and test with `cargo` and `cargo xtask` only | `cargo xtask ci` on Windows and Linux (2727 / 2519 tests); fresh Windows Server following the README unmodified (M0-24) | Pass |

## Scenario H — huge output

Headless flood, Windows c7i.2xlarge reference builder, `bench` profile, run 20261121-151300-ea10 at `c0df6a0` (M2-14 merged): passes the test's functional assertions (12,500,001 lines, oldest 7,265,296 removed while it ran, 476 MB of chunk files kept under the 500 MB surface budget).

| Item | Result |
|---|---|
| M-08 ingest, end to end | **Median 47.6 MB/s** of three confirming runs (43.7, 52.2, 47.6: 20261121-190930-3379, -192248-dc42, -194043-5dc3; shipped build, scratch volume, exclusive c7i.2xlarge) against 50: **at the target on a typical builder, ~5 % short in the median** (was 38.0). M2-16 made the session host's engine faster (host stage 47.5 → 53–61 MB/s); every stage moves ~15 % with the builder. Now bounded by the daemon's credit round trip; margin carried to M3 (Spike S) |
| Memory (§10.3) | daemon 14 MiB before, 25 MiB peak during the flood (met) |
| Typing in another surface during the flood (headless, no GUI) | live cell p95 0.74 ms during, 0.25 ms idle (ratio 2.96); within M-03 x 2 less one frame (23.3 ms): met |
| Index steps | slowest idle step 8.94 ms (target 25 ms): met |

No slow-flush distortion in this run (chunk files durable 4.9 ms per commit), so no rerun.

Window part, desktop run 20261121-152535-cd58 at `c0df6a0` (`the_flood_on_a_desktop`, 1000 MB, m6i.2xlarge desktop, software rendering). 6 checks failed; each stands on its own:

| Item | Result |
|---|---|
| Flood finishes, cell succeeded | pass, but **489.8 s, about 2 MB/s through the window** (headless: 38). The window, not the daemon, was the limit: the daemon logged only 15 commit warnings of 100–135 ms (not the 150–900 ms lazy-volume pattern), so no rerun. Cause not isolated (software rendering and the driver's UI Automation polling are both in play) |
| Daemon holds the output | pass: `12500001 lines counted (12500001 written), 987500013 bytes, first kept line 7299641: the needle and the closing line are there` |
| Memory | pass: daemon 18 to 94 MiB peak (limit I set: under 128 MiB growth), window 62 to 133 MiB |
| Typing elsewhere during the flood | **FAIL**: p50 330 ms, p95 567 ms (n 60) against idle p50 22 ms, p95 35 ms (UI Automation polling). The window is sluggish under a flood on this display adapter; M-03 x 2 is not met in the window |
| Collapsed with head and tail | the cell's accessible label says "output collapsed, 5,200,360 lines" and its tail shows `flood-done 12500000` (`h-3-collapsed`); the driver's check for the "N lines hidden" notice and the head **failed**: the pane was at the end of the cell, so those rows were off screen. Head and notice not verified in the window |
| "Earlier output removed" | **not verified in the window** (the row is at the top of the cell, off screen); the daemon removed 7,299,641 lines |
| Search finds a line near the end | **FAIL**: after 120 s the find bar said "No match in the last 3 pages" (paused; "Keep searching" would continue) on 5.2 million kept lines (`h-4-search`). The daemon-side search test on a 16 MB flood passes (M2-05); on a full flood the window gives up before the end |

Screenshots: `h-1-flood-running`, `h-2-flood-done`, `h-3-collapsed`, `h-4-search`.

### The window under a flood again (M2-15)

**The 2 MB/s above was a debug build.** Run 152535-cd58 built `console`, `consoled` and
`console-host` in the `test` profile (its log: "Finished `test` profile [unoptimized +
debuginfo]"); the headless 38.0 MB/s is the `bench` profile. The two are not comparable, and
nothing showed that a subscribed window costs ingestion 19×.

**A client never slows ingestion, measured headless.** `crates/console-client/tests/flood.rs`
(feature `flood`) floods 1 GB against a fresh daemon per phase, with headless phases first,
between, and last. `window` is a stand-in for a pane on `console-client` and
`console-document-view`: the document followed, the running run's live screen subscribed, a
frame every 16.7 ms whose fetches go one at a time to a request thread, as `console-ui` does;
`fetch-only` and `screens-only` split it; `unread` subscribes and never reads.

Linux arm64 reference builder (c7g.4xlarge, exclusive, `bench`), the phases' stores in
`/dev/shm` so that no disk stalls them, run **20261121-183153-f081** (at `42d8bad`): every phase
finished its 12,500,001 lines without a stall, and the test's check passed (a client costs at
most 10 % of the median headless rate, 41.6 MB/s):

| Phase, in order | MB/s | Against headless | Daemon peak | The client |
|---|---|---|---|---|
| headless | 42.8 | | 14 MiB | |
| window | 39.4 | −5.4 % | 89 MiB | 1,522 frames, 4,300 deltas, 6,293 screen updates, 1,520 fetches (p50 0.9 ms, p95 1.6 ms) |
| headless | 41.4 | | 13 MiB | |
| window | 42.4 | +2.0 % | 88 MiB | 1,412 frames, 1,410 fetches (p50 1.2 ms, p95 2.3 ms) |
| fetch-only | 43.3 | +4.0 % | 92 MiB | 1,404 fetches |
| screens-only | 40.4 | −2.9 % | 13 MiB | 6,123 screen updates |
| unread (never reads) | 43.0 | +3.4 % | 14 MiB | |
| headless | 41.6 | | 13 MiB | |

The spread of the headless phases (41.4–42.8) is as large as any client's difference: a
subscribed window, fast or never reading, does not slow ingestion. Nothing in the daemon's
client path needed a change for it.

On the Windows reference builder (c7i.2xlarge, `bench`, run 20261121-162059-dc77, before the
fetch change below) the disk decided every rate: commits waited 0.1 to 5.6 s for their chunk
files in every phase, headless included (the volume restored lazily from its image, M2-14), so
headless itself gave 28.0 and 11.6 MB/s and the window 20.7 (fetch-only 34.1). The daemon's CPU
for the whole flood: 13.0 s headless, 14.5 s with the window. The window's daemon working set
peaked at 91 MiB (the 64 MB chunk cache its fetches fill, spec §10.3) against 25 MiB headless;
the never-reading client's at 19 MiB.

What the window does less per frame now (spec §8.2): a collapsed output fetches its head and
tail only when they are in the window (a pane at the end of a flood no longer fetches its head
again each time retention moves it); an output stretch's accessibility text is built again only
when its text changes (it was every frame); a live screen's updates go only to the panes that
watch its run (the other notebook was notified up to 250 times a second).

What a pane does now (each with unit or GPUI tests in the gates): a find starts where the user
is, in a pane that follows output at the end and backward, over the daemon's forward pages in
windows of 4,096, 16,384, … lines before the end, so a line near the end of a long output is
found by the first page (`console-client::find`: on 5,000,000 lines); F3 and Shift+F3 go on in
their directions; the pause after three empty pages stays and says which lines it searched
("No match in lines 913,985–1,000,000, paused"). Ctrl+Home and Ctrl+End go to the start and end
of the cell at the top of the pane (again: the cell before, the next one), and "Go to the
start/end of the notebook" joined them in the palette (`console-ui` model tests: the head and
the "hidden lines" row at the top after Ctrl+Home; following again after Ctrl+End at the end). A
followed output whose lines wrap shows its last line (`console-document-view`: 200 lines of three
rows each), the cause of Scenario W's `w-w7-loop-done`.

**The window part, run again by the lead** (desktop 20261121-200143-8a3c at `c0b3215` = main +
M2-15 + M2-16, `bench` profile, m6i.2xlarge desktop with the Basic Render Driver; the command:
`xtask remote run --os windows --desktop --direct-nextest --prepare "build --profile bench -p
consoled -p console-host" -- nextest run --cargo-profile bench --config-file
apps/console/tests/scenarios.nextest.toml -p console --run-ignored only --no-capture
the_flood_on_a_desktop`):

| Check | Result |
|---|---|
| The flood (1000 MB, 12,500,000 lines) runs and its cell succeeds | ok (82.1 s, 12.2 MB/s through the window: the desktop's root volume is restored lazily and cannot take a scratch volume, so this is not an ingestion number; the client's cost is measured headless above) |
| Typing in the other notebook during the flood within M-03 × 2 (screen probe) | **ok**: p95 111.6 ms against 62.9 ms idle, ratio 1.77, 0 lost (was 567 against 35 ms) |
| The daemon within its memory model | ok: 15 → 89 MiB (the 64 MB chunk cache); the window 52 → 88 MiB |
| The finished cell shows its end | **ok** (was Scenario W's open point 3) |
| Ctrl+Home: "earlier output removed" above the head, and the head (first kept line 7,286,295) | **ok** |
| Ctrl+Home: the "N lines hidden" row | FAIL: the head is taller than the narrow pane, the row lies below the view (driver; M2-15b) |
| Ctrl+End: the end again | ok |
| Find: the line near the end | **ok**: "1 of 1" 0.6 s after typing |
| … and the cell shows the line | FAIL: in a pane 290 px wide the find bar wraps its query a character per line and grows to ~200 px; the match is counted but its line is not in view (M2-15b) |

**After M2-15b, every check passes** (desktop 20261121-222449-34a3 at `65626aa` = the above plus
M2-15b's find fixes and its narrow-pane find bar; the first builder was lost to a spot
interruption and the run continued on a second): typing during the flood p95 111.6 ms against
62.5 ms idle (ratio 1.79); daemon 15 → 89 MiB, window 53 → 93 MiB; the finished cell shows its
end; Ctrl+Home shows "earlier output removed" above the head (first kept line 7,202,603) and,
below the head, "5,297,298 lines hidden, show all lines"; Ctrl+End; find "1 of 1:
needle-near-the-end 00012499900" 0.6 s after typing, and the cell shows that line. Gates at
`65626aa`: Linux `xtask ci` 2,554/2,554 (20261121-222449-1ac2), Windows `--gpui xtask ci --gui`
528/528 (20261121-223138-67d6).

Gates at `9979cc3`: Linux `xtask ci` 2,535/2,535 (20261121-183822-efdd); Linux `--gpui xtask ci
--gui` fmt, hygiene, clippy, nextest 520/520 (20261121-184428-a15c; its cross checks fail as on
every Linux GUI gate, the image lacks the other platforms' libraries); Windows `xtask ci`
2,743/2,743 (20261121-184944-5709); Windows `--gpui xtask ci --gui` 525/525, passed
(20261121-190927-df7d).

## Metrics against targets

| Metric | Target | Measured | Status |
|---|---|---|---|
| M-05 submit → run started, p95 (PowerShell 7 / Windows PowerShell 5.1 / Git Bash) | ≤ 15 ms | 5.3–6.6 ms end to end (M1-11 numbers 5.71 / 5.79 / 5.24 ms, baselines re-saved from one commit after M2 phase 2, `docs/progress/bench.md`) | Met. The kernel-level `M-05.pwsh` was re-measured (p95 0.40 ms, gate passed against its baseline, run 20261121-125655-2247, built from the lead's checkout `73af240`, which has the same non-GUI code); the end-to-end numbers are not re-measured at this commit |
| M-03 key → echo in a live cell (Python prompt), p95 | ≤ 20 ms at 60 Hz | p50 46.9 / **p95 63.0** / max 78.5 ms, n = 100 (desktop 20261121-123336-8d18, `bench` profile, at `664dd81`); M-02 in the input editor 46.9 / 63.9 / 78.4 ms | **Inconclusive, as in M1.** Identical to M1-11's 46.9 / 62.5 ms: the number is the basic display adapter's frame floor (≈ 47 ms, steps of ≈ 16 ms; Windows reports 1 Hz), not Console's. The workbench (sidebar, panes) did not move it. A real answer needs a GPU instance (the question for the human, M1 plan decision 5) or an in-process frame-presented timestamp |
| M-08 output flood | ≥ 50 MB/s; typing elsewhere within M-03 x 2 | **Median 47.6 MB/s** (43.7 / 52.2 / 47.6, scratch volume, exclusive c7i.2xlarge); headless live cell p95 ≤ 1.21 ms during the flood (met); in the window typing p95 111.6 ms against 62.5 ms idle, ratio 1.79 (met, 34a3) | Rate ~5 % short in the median, at the target on a typical builder; margin carried to M3 (performance package, Spike S). Linux: 32.3 MB/s (pty reader) |

## What M2 gives the human

Trial build 3 (`%LOCALAPPDATA%\console-dev\try\20261120-223228-f047\`) and what has merged since:
a window with workspaces and views in a sidebar, several notebooks side by side with any detected
shell, split panes with keyboard resize and focus movement, close-view dialogs that never end a
kernel unasked (Keep running leaves it detached), Restart kernel, find (Ctrl+F in a surface,
Ctrl+Shift+F in a cell, also in output the window has not loaded), the command palette
(Ctrl+Shift+P, 53 commands with their keys) and a `keymap.toml`, the clipboard question for a
program's OSC 52 write, output budgets, Git Bash that no longer shows `[200~` after a resize,
and shells that survive a daemon crash or an update. The realistic workflow above is something a
person can do now: an API server, a test loop, a shell and an editor in one view, and the
window can be closed and opened, even the engine killed, with all four still running.

## Open points

1. **M-08's margin.** Median 47.6 of 50 MB/s on Windows (best 52.2); the daemon's credit round trip bounds it, and the host has ~25 % between its engine alone and its stage. Linux 32.3 MB/s (the pty reader and one message per small read). Both go to M3's performance package and Spike S. M-03 is inconclusive, as in M1 (a GPU instance is approved for M3).
2. **Kernel manager (F-034) is P1**; Scenario L's "visible in the kernel manager" is the
   status bar's "N detached" count.
3. **A finished cell does not scroll to its end** — fixed in M2-15 (the pane's height estimate),
   verified in the window by desktop H 8a3c ("the finished cell shows its end").
4. **Window text for assistive technology holds the rows shown only** (so a finished long cell
   is not readable in full through UI Automation); F-042 accessibility baseline is P1.
5. **Windows ConPTY swallows input sequences**, so Scenario O's strongest injection proof (the
   remote side reads exactly what was typed) holds on Linux only (M2-08).
6. **fish at Full level** (F-004, Linux) was not adopted in M0-04 and has not been done since.
7. **Windows `bash` is Prompt level** (Git Bash, spec §13.6).
8. The Linux arm64 builder lacks `nvim` and `python`, so scenarios D and E (M1) fail there
   (20261121-122958-14e9: 2 of 22); they pass on Windows. Linux joins the gates in M3.
9. **Clipboard and other P0 items on macOS and Linux GUI** are not part of this exit.

## Carried into M3

Run again in place, history and compare (B), Markdown and runbooks (I), rich results (J), two
windows (K), WSL2 (P, Q), profile detection, Linux in the gates, fish at Full, the kernel manager
and notifications (M4), the open points above.
## Verdict

M2 exit **met, with one named shortfall**: all P0 requirements pass on Windows (23 of 24 rows;
F-004 is not Windows); Scenarios L, M, O, R and the realistic workflow W pass; Scenario H passes
headless and in the window (desktop 20261121-222449-34a3, every check), except that ingestion
measures a median of **47.6 MB/s against M-08's 50** (best 52.2; about 5 % short, and the
reference builders themselves differ by about 15 %). The lead accepts M2 on that basis (spec §1.5:
targets are engineering goals) and carries the margin into M3, where Spike S must meet M-08 on
Windows and Linux.

# M1 exit report — Notebook vertical slice (Windows)

Date: 2026-11-20. Spec: `docs/spec/Console_Specification_v2.1.md` §17 (M1), §18, §1.5.
Work packages M1-01 … M1-11 (`docs/progress/wp/`). Exit: *Scenarios A, C, D, E, F, G pass on
Windows; M-02, M-03, M-05 measured.*

## Exit criteria

| Criterion | Result | Evidence |
|---|---|---|
| Scenario A (first notebook, `git status`) | **Met**, headless and in the window | Headless: `integration-tests/tests/scenarios_m1.rs` `scenario_a_…` (fresh store, first GUI client, default PowerShell 7 kernel at Full, exact command, output equal to `git status`'s, exit 0, duration within the wall time, cwd, next command runs as run 3). Window: `apps/console/tests/scenarios.ps1` checks A (all but one pass; see "Open points", item 1); screenshots `a-1-open`, `a-2-git-status` |
| Scenario C (close and return) | **Met** | Headless: the run goes on while the client is away; the next client finds the same document, the run `Running`, ticks produced meanwhile on the screen, and every tick once and in order in the finished output. Window: GUI closed and reopened in 460–484 ms (window start included), same cells, ping still live, draft restored, replies from the closed time in the output (`c-1…c-3`) |
| Scenario D (`nvim notes.txt`) | **Met** | Headless: alternate screen seen, `:q` typed as keys, `interactive` recorded, exactly one new cell, no stored editor frame. Window: pane filled by nvim, one cell, output holds no frame (`d-1`, `d-2`) |
| Scenario E (Python REPL) | **Met** | Headless: `print(6*7)` answered, a command submitted meanwhile is `Queued`, runs after `exit()` starts after Python ended. Window: Escape to the editor, queued, click back, `exit()`, queued command runs (`e-1…e-3`) |
| Scenario F (interrupt) | **Met after M1-10** | Headless: `ping -t localhost`, Ctrl-C **as a key event** → `Interrupted`; the daemon's interrupt request → `Interrupted`; `$marker` and the directory intact. Window: Ctrl+C in the live cell → "interrupted", `$x` still 42 (`f-1`, `f-2`). Before M1-10 the key variant ended `Failed(0xC000013A)`; the test `scenario_f_ctrl_c_in_the_live_cell_shows_interrupted` failed on three runs and passes on the merged main |
| Scenario G (Git Bash background output) | **Met** | Headless: `(sleep 2; echo done) &` finishes in under 1.5 s, run unverified, "done" lands in an `Output` cell and not in the command cell. Window (`git_bash.ps1`, a Git Bash notebook seeded into the store, kernel started through the daemon): cell finished after 1.18 s labelled unverified, "done" in another cell (`g-1…g-3`) |
| M-05 measured | **Met** (end to end) | Table below |
| M-02, M-03 measured | **Measured, indicative; floor-limited** (see the caveat under the table) | Table below |

## Metrics against targets

Windows, c7i.2xlarge reference builder (Windows Server 2025, Xeon Platinum 8375C, 8 logical
cores), `bench` profile, 3 × 40 samples, one run each (`docs/progress/bench.md`):

| Metric | Target | Measured p50 / p95 |
|---|---|---|
| M-05 PowerShell 7, `submit_command` → run started, through daemon and host | p95 ≤ 15 ms | 4.72 / **5.71 ms** |
| M-05 Windows PowerShell 5.1 | p95 ≤ 15 ms | 4.90 / **5.79 ms** |
| M-05 Git Bash (Prompt level) | p95 ≤ 15 ms | 4.30 / **5.24 ms** |

M-02 and M-03 (`latency.ps1`, EC2 desktop builder, software rendering, no GPU, `bench`
profile; method and caveats in `docs/progress/bench.md`):

| Metric | Target | Measured p50 / p95 / max | n |
|---|---|---|---|
| M-02 input editor, key → glyph visible on the composed desktop | p95 ≤ 16.7 ms (60 Hz) | 46.9 / **62.6** / 77.9 ms | 100 |
| M-03 live cell (Python prompt), key → echo visible | p95 ≤ 20 ms (60 Hz) | 46.9 / **62.5** / 91.1 ms | 100 |

Hardware: EC2 m6i/c6i-class builder (Xeon Platinum 8375C, 8 logical cores), Windows Server 2025
10.0.26100, Microsoft Basic Display Adapter 800 × 600 (Windows reports a refresh rate of 1 Hz),
software rendering, `bench` profile. **These do not show whether the targets are met.** M-02 and
M-03 agree to 0.1 ms with a floor of 46.6 ms and steps of about 16 ms: the number is set by how
the basic display adapter composes and exposes frames to a screen copy (about three 15.6 ms
timer ticks), not by Console, so the probe cannot tell the editor from a live cell. Reading them
as "Console adds nothing above the floor" is as far as they go; a real answer needs a GPU instance
with a real refresh rate (the question for the human, M1 plan decision 5) or an in-process
frame-presented timestamp, which no code of M1 has yet.

## What M1 gives the human

A window with a PowerShell 7 notebook, Windows PowerShell, Git Bash, and cmd kernels in session
hosts; command cells with status and exact text; live cells; the alternate screen; background
output cells; closing and reopening the window loses nothing (Trial 1 on the human's PC).

## Open points

1. **Scenario A in the window, one check fails** (`scenarios.ps1`, `git status: all of its output
   is in the cell`): UI Automation shows only the first line ("On branch") of the cell's output
   element a moment after the cell finished, while the daemon holds all 9 lines (the headless test
   compares them all). It is the window's accessible output text (M1-08, `console.cell.<id>.output.0`)
   or the driver's read of it; not fixed here.
2. **Back-to-back commands wait up to 100 ms.** `kernel.ps1` (`SettleMs`, M1-10 round 4) says
   "ready" 100 ms after a run ended. A command submitted sooner waits for the rest: with that wait
   inside the sample M-05 was p50 104 ms, p95 112 ms. M-05 is for an idle kernel and is measured
   after the settle; the cost for typing fast (or runbooks, §3.7) remains.
3. **Windows `cargo bench` cannot start hosts detached** (cargo's job forbids breakaway), so the
   end-to-end M-05 is a nextest target that `cargo xtask bench` runs as a second remote command.
4. **M-02/M-03 on a GPU** need the human's approval (M1 plan, decision 5); this report puts the
   question with the numbers in hand.
5. **The three M-05 end-to-end baselines are not stored.** All committed baselines must come from one
   commit (`compare_cli`), so they need one full `cargo xtask bench --os windows --save-baseline`;
   my run ended on an expired AWS SSO session. Until then `xtask bench` reports them as without
   baseline. They are `NOT_GATED` (spread unknown).
6. Known flaky under load (not ours): `serving::a_full_kernel_completes_when_idle_with_history_after_its_items`.

## Carried into M2

Run history and compare (Scenario B), runbooks (I), rich results (J), two windows (K), close a
view (L), restart kernel UI (M); the numbers above on a GPU instance if the human approves; M-06,
M-08, M-09, M-10 benchmarks; three-run spreads for the new baselines; the output-text exposure
in item 1.

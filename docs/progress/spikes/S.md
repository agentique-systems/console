# Spike S — Scale

Spec: §1.5 M-06, M-08, M-10; §8.2; §10.2–§10.4; §19.1 D-06, D-08; §19.2 Spike S · Work package
M3-17 · Plan: `docs/progress/m3-plan.md` decisions 3 and 12 · Suites: `benchmarks/tests/scale.rs`,
`benchmarks/tests/flood.rs`, `apps/console/tests/scale.rs` (`the_scale_on_a_desktop`),
`apps/console/tests/workbench.rs` (`the_flood_on_a_desktop`).

Status: **mostly met.** M-06 (CPU frame time) met and flat from 1,000 to 10,000 cells on both
platforms and on a Windows GPU; M-10, pruning, IPC volume and distant fetches met on both; H in
the window passes on the Windows GPU builder and shows typed glyphs promptly on the Linux
desktop, but not within twice its idle p95 there (software rendering); a click on another
notebook during a flood is undone by the window's root (KNOWN); M-08 holds on both (58 MB/s at
the final commit; one earlier Windows run was below its target on a slow builder). See "What
fails, and why".

## Method

### Fixtures

| Fixture | How | Used for | Why this way |
|---|---|---|---|
| 10,000 cells, 1,000,000 lines (and 1,000 cells, 100,000 lines) | `console_benchmarks::fixture::write_notebook`: the store's own write path (output writer, chunk files published durably, rows, size deltas, runs finished), written before the daemon starts; each cell `cat part-NNNNN.log` with one finished run of 100 lines of 79 characters | M-06 in the window, the document model's frame, the snapshot, fetch latency by distance | 10,000 commands through a kernel take minutes of submit-to-idle round trips; what is measured here starts where the store holds the document, and the daemon serves the fixture exactly as output it ingested. The fixture's kernel session is left live without a host: the daemon ends it with a "Session ended" notice on start (spec §10.4), one more cell |
| 20 surfaces × 250 MB | 20 Raw-level kernels (the test binary in its `flood` role) printing 80-byte lines in 64 KiB writes at once, through the real daemon and session hosts | M-10, pruning, IPC volume, fetch latency in a run cut by retention | Memory and pruning are the daemon's and the hosts' behaviour under real ingestion; 5 GB passes the 4 GB total budget (spec §10.3) |
| 1 GB in one cell | Scenario H's `flood.py` (window) and M-08's flood kernel (headless) | Flood behaviour in the window; M-08 | As M3-07 left them |

### Measurements

* **M-06 (decision 12).** The window's frame timer (`console_ui::profile`, feature `profile`,
  written to `CONSOLE_FRAME_LOG`): per frame, the CPU time of the window's thread from the first
  pane's `render` to the last pane's `paint` (`span`), split into `render` (the panes' element
  trees), `layout` (the panes' `request_layout` and the window's layout pass), `prepaint`
  (shaping the rows that changed), `paint`; with the rows shaped and the daemon events the
  thread applied since the frame before. GPUI's own draw-and-present duration
  (`ZED_MEASUREMENTS=1`) beside it on Linux. On the desktop builders without a GPU the frame is
  CPU time next to a software rasterizer (lavapipe on Linux, the Basic Render Driver on
  Windows): **indicative**. The screen probe (one wheel notch to the pane's pixels changing)
  covers the rasterizer and the display from outside.
* **The document model's frame**, headless (`benchmarks/tests/scale.rs`): what a pane computes
  every frame (`DocumentView::frame` and the visible cells' rows), at the end, middle, and start
  of each fixture, a row down and up 2,000 times.
* **M-10**: the daemon's working set, every session host's resident memory (Linux `VmRSS`,
  Windows `tasklist`), the chunk files' bytes, sampled every 500 ms through the twenty floods.
* **IPC volume**: the bytes the following client received (stream messages, encoded, and the
  fetched lines' text) per quarter of the output ingested.
* **Fetch latency**: 64 lines (a viewport) of runs 0 to 9,980 runs back from the newest, the
  first time (the daemon's chunk cache cold, the system's file cache warm from the fixture) and
  again; and the first kept line of a run that retention cut, against its end.


## Results

### Runs

| Run | Commit | Where | What |
|---|---|---|---|
| L-D2 `20261123-104925-fc44` | 48eb80dc | Linux desktop builder (c6g.4xlarge, Xvfb, lavapipe), `bench` + `profile` | H with the frame log (the scale fixture failed: fixture bug) |
| L-D3 `20261123-110453-5c75` | 8f0f95f9 | same | M-06 scroll; H (the prompt clicked twice: both failed, see "the click") |
| L-D5 `20261123-120012-9ced` | ff710314 | same | M-06 scroll; H with the keyboard moved by Alt+Right |
| L-R4 `20261123-113924-52c5` | c082648a | Linux reference builder (c7g.4xlarge, exclusive, scratch volume), `bench` | history: model frame, snapshot, fetch by distance (the twenty floods: see "what fails") |
| L-R6 `20261123-121257-12e1` | 390a6a7d | same | history again (same figures within noise); the twenty floods ran, their tracking failed |
| L-R7 `20261123-123451-a320` | f21c052e | same | history again; the twenty floods (M-10, pruning, IPC): **passed** |
| W-R14 `20261123-173358-7d65` | c76f053f | Windows reference builder (c7i.2xlarge, exclusive, scratch volume), `bench` | history and the twenty floods: **passed** (three earlier tries, `20261123-125908-5732` and `-142856-2e27` twice, lost to spot interruptions) |
| M-08 `20261123-152858-468f` (Linux), `20261123-163329-1acc` (Windows) | 6219e46f | reference builders, exclusive, scratch volume | M-08 before the review's fixes |
| M-08 `20261123-192927-3d86` (Linux), `20261123-211931-20ea` (Windows) | 0a80869a | same | M-08 at the final code commit; baselines of both platforms from it (`bench.md`, "M3-17") |
| W-G12 `20261123-135340-f722` | f2aa44b0 | Windows GPU desktop (g4dn.2xlarge, NVIDIA T4, on demand), `bench` + `profile` | M-06 scroll and H: **both passed** |
| W-D11 `20261123-131505-95ff` | f21c052e | Windows desktop builder (m7i.2xlarge spot, Basic Render Driver), `bench` + `profile` | M-06 scroll (complete); H lost to a spot interruption |
| W-D15 `20261123-184419-8c6c` | b8f609b6 (the review's fixes) | same | H: **passed**, the click reported as `KNOWN` in `results.json` |
| `20261123-124229-a36e`, `-125218-539f`, `-125908-5732` | f21c052e | Windows (desktop twice, reference once) | lost to spot interruptions before or during the test |

### M-06: scrolling 1,000 and 10,000 cells in the window (Linux, indicative)

CPU frame time of the window's thread (`span`), the wheel turned 200 notches one every 25 ms
(L-D5; L-D3 within 0.9 ms of it):

| Notebook, part | Frames | p50 | p95 | max | render / layout / prepaint / paint p95 | Rows shaped a frame |
|---|---:|---:|---:|---:|---|---:|
| 1,000 cells, up from the end | 158 in 5.1 s | 3.23 ms | 4.54 ms | 5.09 ms | 2.17 / 1.04 / 0.93 / 0.85 | 3.6 |
| 1,000 cells, down from the start | 158 in 5.1 s | 3.34 ms | 5.12 ms | 6.61 ms | 2.85 / 1.03 / 1.02 / 0.83 | 3.7 |
| 10,000 cells, up from the end | 159 in 5.1 s | 3.23 ms | 3.61 ms | 3.71 ms | 1.03 / 1.05 / 0.95 / 0.84 | 3.6 |
| 10,000 cells, down from the start | 159 in 5.1 s | 3.27 ms | 3.69 ms | 3.78 ms | 1.06 / 1.10 / 0.99 / 0.85 | 3.6 |

* **M-06 on the CPU frame time: met** (p95 ≤ 16.7 ms, no frame over 50 ms), and **flat from
  1,000 to 10,000 cells** (the 10,000-cell p95 is within the 1,000-cell one).
* "Go to the start of the notebook" (distant history) showed the first cell's output 1.45 s
  (1,000 cells) and 1.50 s (10,000 cells) after the command, AT-SPI polling of the whole tree
  included; its frames p95 4.84 and 4.14 ms.
* GPUI's own draw-and-present duration (`ZED_MEASUREMENTS`) over the run: p50 17.3 ms, p95
  19.1 ms: on lavapipe the software rasterizer's share is about 14 ms a frame, which caps the
  window at one frame every two refresh intervals (31 frames a second while scrolling). The
  frame's own CPU time is a fifth of it.
* The window's resident memory: 175 MiB at the start, 177 MiB after the 1,000-cell notebook,
  187 MiB after the 10,000-cell one (the fetched-lines cache is bounded, spec §10.3).
* The screen probe (a wheel notch to the pane's pixels changing): not usable in these runs.
  GPUI takes the wheel from XInput 2's scroll valuators; a single XTEST notch after a pause
  scrolled in 4 of 20 samples (103 ms each). It now sends a flick of three notches.

### The document model's frame, headless (M-06's per-frame work, both notebook sizes)

`DocumentView::frame` and the visible cells' rows, a row down and up 2,000 times (L-R4; L-R6
within 5 %):

| Place | 1,000 cells p50 / p95 / max | 10,000 cells p50 / p95 / max |
|---|---|---|
| end | 0.041 / 0.044 / 0.055 ms | 0.044 / 0.051 / 0.064 ms |
| middle | 0.072 / 0.076 / 0.091 ms | 0.078 / 0.086 / 0.183 ms |
| start | 0.038 / 0.040 / 0.048 ms | 0.043 / 0.050 / 0.060 ms |

The snapshot installs in 0.5 ms (1,000 cells) and 6.5 ms (10,000 cells). A cell found by ID:
0.02 µs through the view's index at both sizes; `Document::cell` (a search of the cells in
order) 0.90 µs at 1,000 cells and **12.1 µs at 10,000**, which every frame paid dozens of times
before this package (see "What was fixed").

### Fetch latency of distant history (Linux reference builder)

The daemon's snapshot of the 10,000 cells: 28 pages, 1.7 MB, 26 ms. A viewport (64 lines) of
the run N runs back from the newest, the first time (the daemon's chunk cache cold) and again,
p95 (L-R4):

| Runs back | 0 | 10 | 100 | 1,000 | 5,000 | 9,980 |
|---|---:|---:|---:|---:|---:|---:|
| first | 0.316 ms | 0.204 ms | 0.211 ms | 0.212 ms | 0.213 ms | 0.216 ms |
| again | 0.195 ms | 0.185 ms | 0.185 ms | 0.189 ms | 0.189 ms | 0.185 ms |

Flat with distance: a run's lines are found by its stream and chunk, not by walking history
(D-08). L-R6: 0.219 ms newest, 0.213 ms 9,980 back.

### Scenario H in the Linux window (the window under a flood)

Two 1 GB floods in one notebook, typing into a Python prompt in the other (screen probe; L-D5;
idle p50 22.9, p95 23.8 ms):

| Phase | Flood | Window CPU (main thread) | Frames | Frame CPU p95 | GPUI draw+present p50 | Events | Typing during the flood |
|---|---|---|---|---:|---:|---|---|
| assistive technology off | 39.0 s, 25.7 MB/s | 192 s (6.1 s) | 33.6/s | 3.24 ms | 18.8 ms | 315/s, 7.2 ms/s | p50 39.4, p95 59.5, max 68.9 ms, 0 lost (2.50 × idle) |
| AT-SPI on | 39.5 s, 25.3 MB/s | 197 s (7.1 s) | 33.6/s | 3.54 ms | 19.3 ms | 312/s, 8.6 ms/s | p50 40.0, p95 67.4, max 72.1 ms, 0 lost (2.83 × idle) |

* **Typed glyphs show promptly during the flood** (0 of 80 lost, p95 under 70 ms), where M3-03
  saw none within 3 s.
* **The window's own work under the flood is small:** 3.1–3.5 ms of CPU a frame (17.6 rows
  shaped a frame: only the rows that are new; no history is shaped), 0.02 ms per daemon event
  (315 a second), the main thread 16–18 % busy. The 5 cores the window uses are lavapipe's
  rasterizer threads (192 s of 197 s).
* **Not met: "within twice the idle p95"** (2.5 and 2.8 times). Each frame takes 19 ms of the
  main thread's wall time on lavapipe (12 ms idle), frames follow the 16 ms refresh ticks two at
  a time, and a key's echo waits for the frame in progress, the next tick, and its own frame.
* **The click (KNOWN).** A click on the other notebook during the flood does not give it the
  keyboard (both phases, both runs that tried it). `Root::receive` runs `after_change` →
  `sync_focus` on every daemon message (315 a second): the pane holding GPUI's focus differs
  from the workbench's focused pane until a frame has run the focus-in listener that tells the
  workbench, so the root moves the focus back first. M3-03's H3 (no glyph within 3 s) clicked;
  L-D2's first phase happened to win the race (p95 43.6 ms, 1.82 × idle) and its second did not.
  The drivers now move the keyboard with Alt+Right, as a person can, and try the click first
  thing in each flood (the flood runs for tens of seconds, so it is sure to be running): a
  `KNOWN` result in `results.json` on both platforms when the glyph does not show, `ok` when it
  does, and `KNOWN` with "not run: …" and the reason when it could not be tried. Package M3-19
  makes it a check.
* Memory: the daemon 9 → 99 MiB, the window 159 → 175 MiB (spec §10.3).

### M-10: twenty surfaces of 250 MB, pruning, IPC volume (Linux reference builder)

L-R7 `20261123-123451-a320` at f21c052e (c7g.4xlarge, exclusive, scratch volume, `bench`): 20
Raw-level floods of 250 MB at once, a client following every document and, as a window with four
panes, watching four screens and fetching their last 64 lines every 16.7 ms.

| Time | Ingested | Chunk files | Daemon | Session hosts, all (largest) | IPC |
|---:|---:|---:|---:|---:|---:|
| 4 s | 0 MB | 167 MB | 41 MiB | 313 MiB (16) | — |
| 14 s | 431 MB | 487 MB | 108 MiB | 322 MiB (17) | 196 KB/s |
| 50 s | 1,420 MB | 1,612 MB | 128 MiB | 328 MiB (17) | 192 KB/s |
| 100 s | 2,819 MB | 3,204 MB | 143 MiB | 331 MiB (17) | 191 KB/s |
| 125 s | 3,505 MB | 3,984 MB (total budget reached) | 151 MiB | 334 MiB (17) | 213 KB/s |
| 150 s | 4,179 MB | 3,948 MB | 152 MiB | 334 MiB (17) | 195 KB/s |
| 176 s | 4,855 MB | 3,939 MB | 155 MiB | 280 MiB (17; floods ending) | 55 KB/s |

* **Within §10.3:** the daemon 8 → peak 155 MiB (growth 146 MiB against the bound the test
  states up front: 128 MiB for one session's tail and the 64 MB chunk cache, as the flood test
  allows, plus 2 MiB for each further session's tail and credit window); every session host
  16–18 MiB, at most 8 MiB above its start (emulator state plus unacknowledged lines, 8 MB).
* **Flat once the budgets are reached:** the hosts are flat throughout; the daemon is 151 MiB
  when the total budget is reached (125 s) and 155 MiB at the end, after climbing about
  0.25 MiB/s before that. Reported as met (second half's peak within 10 % + 8 MiB of the
  first's); the slow climb before the budget is reached is worth a look by the daemon's owner.
* **Pruning under budget:** the chunk files never pass the 4 GB total (peak 3,993 MB); after the
  floods 3,982 MB in all, each surface at most 284 MB (budget 500 MB), the oldest surfaces'
  output removed first (6 of 20 runs lost their oldest lines, some surfaces down to nothing).
  Every flood's 3,125,000 lines were counted.
* **IPC volume does not grow with history:** 194.6, 194.4, 186.0, 163.8 KB/s per quarter of
  the output ingested (the last quarter as floods end).
* **Fetch latency for distant history in a run that retention cut:** 64 lines at a flood's first
  kept line p95 0.096 ms, at its end 0.069 ms (after the floods).
* **What the twenty floods cost:** 5,000 MB in 180 s, 27.8 MB/s together (one flood: 50–55 MB/s,
  M3-07). **During them the window stand-in's fetches waited p50 220 ms, p95 243 ms** (0.2 ms
  idle): every client request queues behind twenty sessions' host messages on the daemon's one
  thread. A window would show the panes' tails a fifth of a second late. A key into a live cell
  under twenty floods was not measured; it passes the same thread (measure, don't change: the
  follow-up package takes host-message decoding off the daemon's thread).

### Windows

**M-06 in the window** (W-D11 `20261123-131505-95ff` at f21c052e: Windows desktop builder,
m6i/m7i.2xlarge, the Basic Render Driver, `bench` + `profile`; the same scripted scroll through
`workbench.ps1 -Scenario S`, SendInput wheel notches):

| Notebook, part | Frames | p50 | p95 | max | render / layout / prepaint / paint p95 | Rows shaped a frame |
|---|---:|---:|---:|---:|---|---:|
| 1,000 cells, up from the end | 233 in 5.0 s | 1.50 ms | 1.94 ms | 3.11 ms | 0.45 / 0.77 / 0.54 / 0.38 | 1.6 |
| 1,000 cells, down from the start | 236 in 5.0 s | 1.46 ms | 1.75 ms | 2.51 ms | 0.36 / 0.67 / 0.43 / 0.35 | 1.3 |
| 10,000 cells, up from the end | 223 in 5.0 s | 1.49 ms | 1.83 ms | 2.61 ms | 0.35 / 0.73 / 0.51 / 0.36 | 1.7 |
| 10,000 cells, down from the start | 239 in 5.0 s | 1.41 ms | 1.67 ms | 2.35 ms | 0.33 / 0.66 / 0.39 / 0.35 | 1.2 |

* **M-06 on the CPU frame time: met, and flat** from 1,000 to 10,000 cells (p95 1.83 against
  1.94 ms, 1.67 against 1.75 ms). The window drew 45–48 frames a second while the wheel turned.
* "Go to the start of the notebook": the first cell's output 2.78 s (1,000 cells) and 2.01 s
  (10,000 cells) after the command, UI Automation polling included; its frames p95 2.7 ms.
* The screen probe (one wheel notch to the pane's pixels changing on the composed desktop):
  p50 46.8 ms, p95 62.5 and 62.9 ms, none lost. As M1-11 found for M-02/M-03, the Basic Display
  Adapter's composition sets these figures (steps of about 16 ms from a floor of 46 ms); the idle
  typing probe of the same builder is p50 46.9, p95 78.3 ms.
* The window's working set: 62 MiB at the start, 64 MiB (peak 66) after the 1,000-cell notebook,
  73 MiB (peak 87) after the 10,000-cell one.

**On a GPU** (W-G12 `20261123-135340-f722` at f2aa44b0: Windows GPU desktop builder,
g4dn.2xlarge, NVIDIA T4, on demand; `bench` + `profile`; both desktop tests **passed**):

| Notebook, part | Frames | p50 | p95 | max |
|---|---:|---:|---:|---:|
| 1,000 cells, up from the end | 252 in 5.0 s (50/s) | 3.08 ms | 3.56 ms | 5.21 ms |
| 1,000 cells, down from the start | 253 in 5.0 s | 3.14 ms | 3.52 ms | 4.62 ms |
| 10,000 cells, up from the end | 257 in 5.0 s | 3.10 ms | 3.50 ms | 4.81 ms |
| 10,000 cells, down from the start | 278 in 5.0 s (56/s) | 3.08 ms | 3.40 ms | 3.77 ms |

* **M-06 met and flat** with real graphics hardware (the window keeps up with 40 notches a
  second at 50–56 frames a second; the g4dn's older CPU makes each frame's CPU time about 1.7 ms
  longer than the m7i's). "Go to the start": 2.69 s and 1.57 s, UI Automation included. Working
  set 80 → 90 MiB (peak 103).
* The screen probe caught 4 of 20 notches (p50 33–34 ms, p95 64–66 ms); 16 changes did not show
  in the desktop copy within 2 s. Not explained; the frame log shows the frames.

**Scenario H in the Windows window, on the GPU** (W-G12): the flood 50.8 s (19.7 MB/s through
the window); typing into the other notebook's Python prompt during it p50 65.9, p95 97.4,
max 114 ms, 0 of 40 lost, **1.95 × the idle p95** (49.9 ms): **met**. The daemon 13 → 89 MiB, the
window 65 → 85 MiB; find "1 of 1" 0.4 s after typing; every check of H passed (`bench`). The
window drew **62–63 frames a second** during the flood (CPU p95 5.6 ms, 17.9 rows shaped a
frame, 250 daemon events a second taking 11–12 ms/s): the root redraws for every message, so the
panes' 33 ms coalescing of streamed output does not show. The click on the other notebook
during the flood did not give it the keyboard here either (KNOWN).

**Scenario H in the Windows window without a GPU** (W-D15 at b8f609b6, the review's fixes;
m7i.2xlarge, the Basic Render Driver): the flood 39 s (25.6 MB/s through the window); typing
into the other notebook's Python prompt during it p50 78.1, p95 109.4, max 110.8 ms, 0 of 40
lost, **1.41 × the idle p95** (77.8 ms; the composition's floor, as above): **met**. The daemon
16 → 91 MiB, the window 64 → 81 MiB; find "1 of 1" 0.6 s after typing; every check of H passed.
The window drew 53–62 frames a second during the flood (CPU p95 2.6–2.8 ms, 8.3 rows shaped a
frame, 210–270 daemon events a second taking 7–9 ms/s). The click, tried first thing in the
flood, did not give the other notebook the keyboard: `KNOWN` in `results.json`.

**M-10, pruning, IPC volume and history on the Windows reference builder** (W-R14
`20261123-173358-7d65` at c76f053f: c7i.2xlarge, exclusive, scratch volume, `bench`; **passed**):

* History: the fixture written in 163 s; the model's frame p95 at the end, middle, start 0.044 /
  0.085 / 0.045 ms with 1,000 cells and 0.045 / 0.085 / 0.045 ms with 10,000 (flat);
  `Document::cell` 6.35 µs at 10,000 cells, the index 0.02 µs; the snapshot 28 pages, 1.7 MB,
  56 ms; a viewport's first fetch p95 0.490 ms for the newest run and 0.388 ms 9,980 runs back
  (again: 0.342 and 0.244 ms).
* Twenty floods of 250 MB: 5,000 MB in 298 s (16.8 MB/s together, 8 vCPUs and twenty
  pseudoconsoles); the daemon 10 → peak 133 MiB (growth 123 MiB, limit 166), 118–130 MiB from
  37 s on; the session hosts 16–27 MiB each (most growth 2 MiB), 441–465 MiB in all while the
  floods ran; chunk files never over 4,000 MB (3,952 MB after; each surface at most 284 MB;
  7 of 20 runs lost their oldest lines); IPC 120.3, 126.9, 129.7, 130.0 KB/s per quarter (no
  growth); every line arrived. The window stand-in's fetches during the floods: p50 348 ms,
  p95 472 ms (the daemon's one thread, as on Linux). After the floods, 64 lines at a flood's
  first kept line p95 0.367 ms.

### M-08 at the final code commit (0a80869a)

`cargo xtask bench --os <os> --metric M-08 --save-baseline` (exclusive reference builders,
scratch volume, `bench`; details in `docs/progress/bench.md`, "M3-17"):

| OS | Run | End to end (quarters) | Live cell p95 idle / flood |
|---|---|---|---|
| Linux c7g.4xlarge | 20261123-192927-3d86 | **58.1 MB/s** (56.9, 58.7, 58.8, 58.1) | 0.13 / 0.72 ms (5.5 ×) |
| Windows c7i.2xlarge | 20261123-211931-20ea | **58.3 MB/s** (57.9, 60.0, 57.9, 57.6) | 0.46 / 0.88 ms (1.9 ×) |

**Both hold** (target 50 MB/s; M3-07's medians 52.5 and 62.9). The first runs, at 6219e46f, gave
Linux 56.9 and Windows **49.2 MB/s** (20261123-163329-1acc): that builder was slower in every
stage, the pinned ConPTY alone 136 against 154 MB/s here, so the builder set it, as the second
run on a fresh builder shows. The headless live cell during the flood stays within M-08's bound
(23.3 ms) by far, and within twice its idle p95 on Windows in this run (1.9 ×) but not on Linux
(5.5 ×; M3-07 left Linux 4.6–5.5 ×, Windows 1.8–2.8 ×): measured, not changed, as the brief
asks.

## What was fixed

* **A search of every cell, dozens of times a frame** (`console-document-view`, `console-ui`
  `notebook/model.rs` and `notebook/pane.rs`). `Document::cell` finds a cell by searching the
  document's cells in order: 12.1 µs for the newest cell of 10,000 (0.9 µs at 1,000), and the
  frame looked cells up through it for every visible cell many times over (the cell's shape, its
  output, whether its output is hidden — itself a lookup inside every other —, its chrome, its
  header's commands). The document view now keeps every cell's position, in step with each
  delta (cells appended cost their own number; a move or a deletion finds every position again)
  and each snapshot, and every lookup of the frame goes through it: 0.02 µs at any size.
* **A pass over every run, several times a frame and on every daemon event** (`running()`,
  behind the running run, the full-screen run, the screens to subscribe). The document view
  keeps the running runs as a set, in step with the deltas.
* **Streamed output drawn as fast as it arrives** (`notebook/pacing.rs`, used by
  `notebook/pane.rs`). A pane is drawn again at most every 33 ms for output that streams in (a
  running run's lines, a run's growth and items, a live screen that is not echoing a key), by
  one timer when the last frame was sooner; anything else by the next frame: a key's echo, and
  lines fetched for a finished run or an output cell (a scroll, "go to the start", a find), so
  history is never held back. The decision has no GPUI in it and is unit-tested (the trailing
  redraw and its one timer, a frame drawn for another reason taking the timer's place, fetched
  history at once, the echo exempt, an idle pane starting no timer); the pane reads the
  executor's clock, so GPUI tests drive it. While the window's root still redraws the window for
  every daemon message (below), this changes nothing measurable: 33 frames a second under the
  flood on lavapipe (its limit), 62 on the GPU.
* **The window's frame timer** (`console-ui` feature `profile`, linted by `xtask ci --gui` with
  that feature), the frame log reader of the desktop drivers, and the drivers' fixes (pointer
  moves that waited 15 s; H moves the keyboard by Alt+Right and reports the click).
* **The index guards itself:** a lookup whose indexed position holds another cell trips a debug
  assertion before the fallback search (the property test of random deltas runs with it).

The frame never shapes history: rows are shaped once, by content, and only the visible ones
(17.6 a frame under the flood, 3.6 while scrolling).

## M3-19: the window and the daemon under floods

What changed (package M3-19; `docs/progress/bench.md`, "M3-19", has the headless figures):

* **The window's root** (`crates/console-ui/src/root.rs`). It redraws the window and looks at
  the focus only for messages that change its own state (the workbench, kernel sessions,
  clipboard questions, a notice); a document's deltas, streamed lines, live screens and answers
  to a pane's requests go to the panes, which draw themselves (`root.rs` `changes_root`). And a
  pane that holds the keyboard while the workbench still names the pane it had before (a click,
  before the next frame told the workbench) becomes the focused pane, instead of the keyboard
  going back (`adopt_focus`); a key that moves the keyboard, a closed or new pane, or another
  view still win.
* **The panes' pacing** (`notebook/pacing.rs`). Now that it takes effect, a run that starts or
  ends and a live screen's first state draw by the next frame (keys reach only what was drawn,
  and the keyboard moves to a run's live cell when it starts); streamed output draws at most
  every 33 ms in the pane with the keyboard and every 100 ms in the others.
* **The H drivers** click the other notebook's prompt during the flood and type there; the click
  is a check again (`workbench.ps1`, `linux/workbench.rs`), and the keyboard moves by Alt+Right
  only when the click failed, so that the typing is still measured.

**Scenario H on the Linux desktop** (c6g.4xlarge, Xvfb, lavapipe; `bench` + `profile`; idle
typing p95 23.9-25.3 ms):

| Run (commit) | Phase | Click | Typing during the flood p50 / p95 | × idle p95 | Frames during the flood | GPUI draw+present p50 (idle → flood) |
|---|---|---|---|---:|---|---|
| L-D5, M3-17 (ff710314) | AT off / on | KNOWN (no glyph in 3 s) | 39.4 / 59.5, 40.0 / 67.4 ms | 2.50, 2.83 | 33.6/s | 12 → 18.8 ms |
| `20261124-022925-378c` (e50b1db7: root, focus, pacing of starts) | AT off / on | **ok**: 62.9, 38.8 ms | 42.8 / 60.2, 41.8 / 59.8 ms | 2.38, 2.36 | 23.0/s, 24.4/s | |
| `20261124-023910-1c76` (eb1d8f91: + 100 ms for panes without the keyboard) | AT off / on | **ok**: 39.5, 43.0 ms | 31.3 / 58.4, 34.1 / 58.8 ms | 2.44, 2.46 | 12.4/s, 14.8/s | 12.3 → 20.1 ms |

The click takes the keyboard in every phase. The window draws a third as often during the flood
(the window's CPU 124 → 64 s over a 36 s flood) and the typing's median is a fifth lower, but
the p95 stays at 58-60 ms, 2.4 × idle: on lavapipe every frame is the whole window rasterized on
the CPU, and during the flood a frame takes 20 ms (12 ms idle; the flood's processes take the
cores the rasterizer uses). A key's echo waits for the frame in progress, the next refresh tick,
and its own frame. Not met on the Linux software-rendering desktop; the farm has no Linux GPU
desktop (`remote run --gpu` is Windows only).

**Scenario H on the Windows desktop** (`20261124-024826-7168` at eb1d8f91; m6i.2xlarge spot, the
Basic Render Driver, `bench` + `profile`; the first builder was lost to a spot interruption and
the run went on on a second): every check passed. The click on the Python prompt during the
flood took the keyboard (its glyph in 143 ms); typing there afterwards p50 94.3, p95 125.1, max
174.2 ms, 0 of 40 lost, **1.6 × the idle p95** (78.4 ms; the composition's floor); the window
drew 16 frames a second during the flood (M3-17's W-D15: 53-62), 267 daemon events a second
taking 15.6 ms/s. M3-17's run moved the keyboard by Alt+Right and measured 1.41 ×.

**The document's index** (`console-domain` `Document`): cells by ID, the runs of each cell, runs
by kernel session and number, and the running runs, kept with every change, so `Document::cell`
and `Document::apply` no longer search the cells (decision 1's follow-up). At 10,000 cells
(`20261124-065902-b2ad`, c7g.4xlarge) `Document::cell` takes 0.02 µs (12 µs before) and
`Document::apply` is flat: p95 1.84, 1.31, 1.24 and 1.15 µs for a command appended, a run
started, lines grown and a run finished, against 1.58, 1.16, 1.11 and 1.02 µs at 1,000 cells.

**Twenty floods again** (same run, the daemon on worker threads, ADR-118): the window
stand-in's fetches waited p50 222 ms, p95 247 ms, as before (220 / 243 ms). So the daemon's
one thread was not their cause: a fetch of output lines is a read on the store thread, queued
in order behind every write before it (`consoled` `seam.rs`, `hub/serving.rs` `fetch_output`;
up to 64 jobs), and the twenty floods together move 27.7 MB/s, the store stage's own rate
(25.4 MB/s): the store thread is the bottleneck and its queue stays full. M-10 and the budgets
as before (the daemon 8 → 150 MiB, every line arrived). Windows not re-run: the same path. Linux then went back to
the one-thread daemon (ADR-118); the fetch takes the store thread either way.

## What fails, and why

| Item | Result | Cause | Where it is fixed |
|---|---|---|---|
| A click on another notebook during a flood | **Fixed (M3-19)**: the click takes the keyboard in H on the Linux desktop (both phases) and the Windows desktop; a check again | `Root::receive` ran `after_change` → `sync_focus` on every daemon message and moved the focus back before the frame that told the workbench of the click | `root.rs`: messages for panes only leave the root alone; `adopt_focus` (section "M3-19") |
| H on Linux: typing within twice its idle p95 | 2.36-2.46 × idle after M3-19 (p95 58-60 ms against 24-25 ms; 0 lost; was 2.50 and 2.83) | lavapipe: a frame rasterizes the whole window on the CPU, 12 ms idle and 20 ms during the flood (its processes take the rasterizer's cores); a key's echo waits for the frame in progress, a tick, and its own frame. The root no longer redraws for every message (frames 33.6 → 12-15 a second during the flood) | A GPU Linux desktop does not exist on the farm (`remote run --gpu` is Windows only); the Windows desktop meets it (1.6 ×) |
| Client requests during twenty floods | A window's fetch waits p50 222 ms on Linux after M3-19 too (220 before), 348 ms on Windows (0.2-0.5 ms idle) | **Not the daemon's thread** (M3-19 took host messages off it and the wait stayed): a fetch is a read on the store thread, queued behind every write before it, and twenty floods keep that queue full (together they move the store stage's own 25-28 MB/s) | A read beside the store thread for lines already durable (SQLite's write-ahead log allows readers), keeping "a read sees every delta before it" for the rest; a follow-up package |
| Windows M-05 end to end, p95 (the baselines at 0a80869a) | **Fixed (M3-19)**: PowerShell 7 4.57, Windows PowerShell 4.99, Git Bash 4.84 ms on the reference builder | The store's idle checkpoint, 250 ms after a command's output, met the next submit, whose commit waited for it; and the scenario's stores on the builder's root volume, restored lazily from its image (commits up to 140 ms) | `consoled` `storage.rs` `CHECKPOINT_PAUSE`; the scenario on the scratch volume (`bench.md`, "M3-19") |
| Linux GPU desktop (M-06 "real frame time", H "on a GPU Linux desktop") | Not run | The farm's GPU builders are Windows only | Farm (`xtask/src/remote`), not this package |

## Proposed decision

**D-06 and D-08 hold at Spike S's scale.** Finished output as immutable logical lines fetched by
range and wrapped by each client, a height index over the cells, and chunk files per run keep
every frame's work and every fetch independent of history: the window's CPU frame time and the
document model's frame are the same with 1,000 and with 10,000 cells; a viewport of a run 9,980
runs back comes as fast as the newest; IPC volume does not grow with the output behind it; the
budgets hold with twenty sessions of 250 MB. Decisions for the ADR:

1. **Nothing on the frame path searches the document.** The GUI's document view indexes the
   cells' positions and keeps the running runs (`DocumentView::cell`, `running_runs`); new
   per-frame code uses them. `Document::cell` stays a search of the cells in order (12 µs at
   10,000 cells) and is for off-frame use; indexing it in `console-domain` too would also take
   it off every delta the daemon and the window apply (`Document::apply` looks cells up the same
   way; a follow-up). M3-19: `Document` keeps that index.
2. **Streamed output is drawn at most every 33 ms per pane; a key's echo by the next frame.**
   The window's root must not redraw the window for messages that only concern panes, and must
   not move the keyboard back from a pane the user clicked (both in `root.rs`, requested).
3. **M-06 on the farm's desktops is the CPU frame time** (decision 12), measured by `console-ui`'s
   frame timer (feature `profile`); GPU frame times on Windows only, until the farm has a Linux
   GPU desktop.
4. **The store thread is the limit under many sessions** (corrected by M3-19), not memory: with twenty floods
   a client's fetch waits about 220 ms on Linux and 350 ms on Windows, behind the store thread's
   queue of writes (M3-19: taking host messages off the daemon's thread left it at 222 ms).

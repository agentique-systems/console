# Spike S — Scale

Spec: §1.5 M-06, M-08, M-10; §8.2; §10.2–§10.4; §19.1 D-06, D-08; §19.2 Spike S · Work package
M3-17 · Plan: `docs/progress/m3-plan.md` decisions 3 and 12 · Suites: `benchmarks/tests/scale.rs`,
`benchmarks/tests/flood.rs`, `apps/console/tests/scale.rs` (`the_scale_on_a_desktop`),
`apps/console/tests/workbench.rs` (`the_flood_on_a_desktop`).

Status: see "Results" and "What fails, and why".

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

(Filled in from the runs below.)

## What was fixed

## What fails, and why

## Proposed decision

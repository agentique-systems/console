# Spike M1-05: terminal grid element on the Windows DirectX 11 backend — frame time, idle, memory

Date: 2026-11-14 · GPUI: Zed v1.28.1, commit `e8bc16ac` (ADR-016) · WP M1-05 ·
code: `crates/console-ui/src/terminal/` · harness: `crates/console-ui/examples/grid_demo.rs`
and `grid_demo_measure.ps1` · screenshot: `M1-05-grid.png` (133 KB).

## Result in one paragraph

**Every number here is indicative only.** The machine was in use by a person and by other
builds during all runs, and the build is the dev profile. Nothing below is a pass or a fail of
M-04 or M-07; those need a release build on a quiet reference machine, and M-04 also needs the
block list (it is defined for scrolling a 1M-line history).

The element paints an 80×24 grid in a p50 of 1.4–1.8 ms and a 200×60 grid in a p50 of
6.9–9.2 ms of UI-thread time per frame (every row full of content, one row changing per
frame). With no change the element draws nothing: 0 repaints in 8 s. Idle CPU was 0.6–1.9 % of
one core in seven samples and 11.5 % in one that did not repeat; the element does not run
while idle, so that cost is not the element's.

## Conditions

| | |
|---|---|
| Machine | AMD Ryzen 5 5600X (6 cores, 12 threads), 16 GB RAM, Windows 10 Home 22H2 (19045) |
| GPU, renderer | NVIDIA GeForce RTX 3060 Ti, driver 32.0.16.1692; GPUI DirectX 11 backend, DirectWrite |
| Displays | primary 1920×1080 at **165 Hz** (period 6.06 ms); secondary 1920×1080 at 60 Hz; scale factor 1.0 on both. GPUI paces frames with `DwmFlush`, which follows the compositor, not the display a window is on. |
| Build profile | **dev**: `console-ui` at `opt-level = 0`, dependencies including GPUI at `opt-level = 1`. Release builds are not allowed in a work package. |
| Font | Cascadia Mono 13 px (first installed family of the default list), cell 7.617 × 16 px, ligatures off |
| Machine load | **Not idle, and it cannot be made idle.** Ten other agents were compiling (machine CPU load 28–91 % when sampled before each run), and from the second session on a full-screen game was running on the primary display, on the same GPU. Every number below includes that. |
| Dataset | `grid_demo`: every row has content; ten row kinds repeat. One row (a spinner, a counter and a moving progress bar) and the block cursor change on every frame; 120 warm-up frames, then 600 recorded. |

The ten row kinds: a coloured prompt; plain ASCII; **a different 256-colour background in every
cell**; **a 24-bit gradient with a different foreground and background in every cell**; box
drawing and block elements; CJK wide text; emoji sequences, combining marks, right-to-left
letters and fallback symbols; every attribute (bold, italic, underline, strikethrough, dim,
inverse, hidden); a full line of words in 14 colours; a blank row. Two rows in ten have one
rectangle per cell, which is much denser than ordinary terminal output. Per frame the scene
holds 404 rectangles and 172 shaped pieces of text at 80×24, and 2412 and 940 at 200×60.

Two quantities are reported. **Frame interval** is the time between the starts of two
consecutive frames, taken in `render` with `request_animation_frame` driving the next frame:
it includes waiting for the compositor, so it cannot be shorter than the refresh period.
**Frame build** is the time from the start of `render` to the end of the grid's paint: the
UI-thread work for a frame, without GPUI's scene submission and present (GPUI has no
presentation-complete callback at this revision).

## Frame time

All values in milliseconds, p50 / p95 / max.

| Run | Grid | Frames | Frame interval | Over 16.7 / over 50 | Frame build | of which prepaint | of which paint |
|---|---|---:|---|---|---|---|---|
| **D** (`90f3203`) | 80×24 | 600 | 6.04 / 7.51 / 14.13 | 0 / 0 | 1.41 / 2.08 / 2.63 | 0.42 / 0.63 / 1.09 | 0.80 / 1.23 / 1.76 |
| **D** (`90f3203`) | 200×60 | 600 | 10.21 / 13.30 / 24.74 | 10 / 0 | 9.17 / 11.76 / 23.35 | 0.92 / 1.28 / 2.83 | 7.93 / 10.20 / 22.14 |
| **C** (`84ebb68`) | 80×24 | 600 | 6.55 / 10.00 / 45.21 | 4 / 0 | 1.83 / 2.45 / 3.02 | 0.54 / 0.73 / 1.24 | 1.09 / 1.33 / 2.00 |
| **C** (`84ebb68`) | 200×60 | 600 | 7.93 / 12.56 / 33.71 | 2 / 0 | 6.89 / 11.22 / 13.53 | 0.68 / 1.25 / 2.67 | 5.93 / 9.57 / 11.88 |
| B — before the scene statistics | 80×24 | 600 | 6.92 / 9.04 / 10.94 | 0 / 0 | 1.52 / 2.45 / 3.50 | 0.47 / 0.72 / 1.26 | 0.87 / 1.36 / 1.84 |
| B | 200×60 | 600 | 12.04 / 18.22 / 59.61 | 39 / 3 | 10.91 / 15.60 / 57.82 | 1.04 / 1.46 / 7.18 | 9.40 / 13.87 / 56.33 |
| A3 — first build (`da49249`) | 80×24 | 300 | 6.05 / 6.33 / 6.93 | 0 / 0 | 1.49 / 2.34 / 2.80 | 0.79 / 1.24 / 1.52 | 0.58 / 0.91 / 1.09 |
| A3 | 200×60 | 300 | 8.93 / 11.88 / 15.01 | 0 / 0 | 8.31 / 11.27 / 14.35 | 3.27 / 5.14 / 5.95 | 4.73 / 7.20 / 8.25 |
| A2 — first build | 80×24 | 300 | 6.05 / 6.63 / 12.19 | 0 / 0 | 1.45 / 2.34 / 2.80 | — | — |
| A2 | 200×60 | 300 | 14.94 / 16.88 / 19.50 | 21 / 0 | 14.03 / 15.97 / 18.52 | — | — |
| A4 — first build | 200×60 | 300 | 12.32 / 19.03 / 36.51 | 55 / 0 | 11.52 / 18.22 / 33.41 | 4.40 / 7.09 / 15.59 | — |

How the runs differ:

- **A** (three sessions): window focused on the primary display. The frame interval of the
  80×24 grid sits on the 165 Hz period (p50 6.05 ms), so no refresh was missed.
- **B**: same, but a full-screen game was in front of the demo window at least part of the
  time (a screen capture taken during the idle part showed the game where the window should
  have been; the capture was discarded) and machine CPU load was 56–91 %. GPUI limits an
  inactive window to about 30 frames per second (`WindowOptions::inactive_frame_interval`);
  whether the window was inactive during the two bench parts was not recorded.
- **C** and **D**: the window was opened on the secondary display without taking the focus
  (`--display 1 --focus no`), so the measurement no longer interrupts the person at the
  machine; the demo switches the inactive-window limit off for that. Machine CPU load 28–87 %.
  The interval does not sit cleanly on a refresh period (C: p50 6.55 and 7.93 ms; 13 to 50
  frames per run longer than 1.5 periods): with a game on the same GPU the compositor's pacing
  is irregular. The frame build column does not depend on that and is the number to compare
  between runs. D differs from C by one lint fix in the demo.
- **Not measured:** the review round after run D (`d5e790d`: cursor lookup in `u32`, bounded
  and cached accessibility text, and the demo's new defaults — unfocused, off the primary
  display, no console window, never activating itself). No window was opened for it, because
  the machine was in use; it is covered by the headless tests only.

Next to the M-04 thresholds (p95 ≤ 16.7 ms, no frame > 50 ms), as an indication and not as a
verdict:

- 80×24: p95 between 6.3 and 10.0 ms in the five runs of the table; longest frame 45.2 ms.
- 200×60: p95 11.9, 12.6 and 13.3 ms in runs A3, C and D, and 16.9, 19.0 and 18.2 ms in A2, A4
  and B, with three frames over 50 ms in B. The spread between A2, A3 and A4 — the same
  binary, minutes apart, build p50 14.0, 8.3 and 11.5 ms — and between C and D (6.9 and
  9.2 ms) is the load of the machine, not the code.

Where the time goes at 200×60 (run C, p50): prepaint 0.7 ms (60 cache lookups, one row shaped,
the cursor) and paint 5.9 ms (2412 `paint_quad` calls and 940 `ShapedLine::paint` calls; most
of the 12,000 cells hold a glyph) out of 6.9 ms; the remainder is the rest of the frame (the
demo's `render`, layout). Paint is spent inside GPUI, per primitive; the element can only
lower it by emitting fewer primitives.

One defect was found by measuring and fixed: in the first build prepaint took 3.3–4.4 ms at
200×60, of which 0.4 ms was shaping. The rest was the cache hashing every style run of every
row three times per frame. A row now hashes its text and run count only (equality still
compares everything) and is looked up once: prepaint p50 0.68 ms.

In every run exactly one row was shaped per frame and all others came from the cache
(`rows_shaped_per_paint=1.00`, `rows_reused_per_paint=23.00` and `59.00`), and no
`force_width` run failed the grid check (`regridded_runs=0`).

## Idle (spec §2.4 M-07)

Static content, cursor visible and not blinking. The demo reads its paint counter 1 s after
start and again 8 s later. CPU time is read from outside the process over 5 s inside that
window; the scheduler tick is 15.6 ms, so 5 s resolves steps of 0.3 % of one core.

| Run | Grid | Repaints in 8 s | Renders in 8 s | CPU, % of one core (CPU time / window) | Working set | Private bytes |
|---|---|---:|---:|---|---:|---:|
| D, unfocused | 80×24 | **0** | 0 | **11.53 (578.1 ms / 5.01 s)**, see below | 53.6 MB | 81.9 MB |
| D, unfocused | 200×60 | **0** | 0 | 1.87 (93.8 ms / 5.01 s) | 59.3 MB | 111.1 MB |
| D2, D3 — repeats of the 80×24 idle run | 80×24 | 0, 0 | 0, 0 | 1.25 and 0.62 (62.5 and 31.2 ms / 5 s) | — | — |
| C, unfocused | 80×24 | **0** | 0 | 1.87 (93.8 ms / 5.02 s) | 53.7 MB | 81.7 MB |
| C, unfocused | 200×60 | **0** | 0 | 0.94 (46.9 ms / 5.01 s) | 59.1 MB | 110.9 MB |
| A2 — first build, focused | 80×24 | 0 | 0 | 1.25 (62.5 ms / 5.00 s) | 56.1 MB | 82.6 MB |
| A2 — first build, focused | 200×60 | 0 | 0 | 0.94 (46.9 ms / 5.01 s) | 64.0 MB | 115.6 MB |
| B — focused, focus taken away during the run | 80×24 | 3 | 3 | 2.49 (125.0 ms / 5.02 s) | 56.4 MB | 83.8 MB |
| B — focused, focus taken away during the run | 200×60 | 1 | 1 | 0.94 (46.9 ms / 5.00 s) | 67.1 MB | 117.4 MB |
| Baseline: `console.exe` (placeholder shell, no grid) | — | — | — | 0.62 (31.2 ms / 5 s) | 49.0 MB | — |

- The element requests no frames: with nothing changing there were no renders and no paints
  (runs A2, C, D, D2, D3). The headless test
  `an_unchanged_grid_requests_no_frame_and_is_not_painted_again` asserts over 5 s of simulated
  time that no next-frame callback is pending and nothing is rendered or painted; it cannot
  see the platform's own frame source, which is what the CPU numbers here show.
- **One outlier, not explained:** the 80×24 idle sample of run D used 578 ms of CPU in 5 s
  (11.5 % of one core) while the demo counted 0 renders, 0 repaints and 0 activation changes.
  Two repeats straight after (D2, D3) used 62.5 and 31.2 ms, all of it kernel time on one or
  two threads. Machine CPU load was 87 % when run D's idle part started. A guess, not tested:
  the process was still starting up 2.5 s after launch, when the outside sampling begins (the
  demo's own counters start 1 s after its first frame). The script should take per-thread
  times and start sampling on a signal from the demo before this number is used as a gate.
- The repaints in run B (3 and 1) have a likely cause that was **not isolated**: another
  application was in front of the window during that run, and GPUI redraws a window when its
  activation changes. The demo did not count activation changes yet. From run C on it does:
  0 activation changes and 0 repaints in every later run.
- Apart from that outlier, idle CPU is 0.6–1.9 % of one core with zero repaints, and 0.6 % for
  the placeholder shell without any grid (one sample; the script option that took it was
  removed afterwards, because `console.exe` activates itself when it starts). The pinned GPUI runs a vsync thread that wakes on
  every compositor frame and invalidates every window (`gpui_windows/src/platform.rs`,
  `begin_vsync_thread`; comment at `events.rs:1361`), 165 times per second here. That is a
  cost of the backend in this build, measured too coarsely to be a verdict on M-07 (which
  asks for a 10-minute trace).
- Peak working set while animating: 56.4–56.6 MB (80×24), 67.7–70.5 MB (200×60).
- After every run no `grid_demo` process was left (`processes_left_running=0`).

## What was seen

`M1-05-grid.png` is the 80×24 window, read with `PrintWindow` (so nothing else on the screen
can be in it). Checked by eye on the screenshot and an enlargement of it:

- Colours: ANSI, the 256-colour cube and 24-bit backgrounds all appear, one rectangle per
  cell where every cell differs, with no gaps between adjacent rectangles.
- Attributes: bold, italic, underline, strikethrough, dim and inverse are distinct; `hidden`
  shows an empty bracket.
- CJK characters take two cells and the text after them stays aligned with the rows above.
- The family emoji (three people joined by ZWJ), thumbs-up with skin tone, heart and rocket
  are single colour glyphs in two cells. The flag is drawn as the letters "SE": Segoe UI Emoji
  has no flag glyphs. That is the platform, not the grid.
- Combining marks sit on their base letter; the Thai cluster is one cell.
- Hebrew and Arabic letters stand in logical order from left to right, each in its own cell
  and unjoined: shin is the leftmost Hebrew letter, seen the leftmost Arabic one.
- The block cursor is on the first cell of row 22 with the digit under it in the cursor-text
  colour.
- Not right yet: the half-block row (`▄`) shows faint vertical seams between cells. The font's
  block glyph is antialiased at a fractional cell width (7.617 px). Terminals usually draw box
  and block elements as rectangles instead of glyphs; the grid does not do that yet.

Accessibility, read from another process with UI Automation while the demo was running:
`AutomationId` `grid-demo.screen`, control type Document, name `Terminal output`, no child
nodes, ValuePattern available and read-only, value 1686 characters in 24 lines, the first being
`philip@console:~/src/console (main) $ cargo nextest run -p console-ui  # line 0`. Since the
review round the value is bounded (500 rows and 64 KiB of row text, then a line with `…`) and
built once per snapshot revision; that version was not read through UI Automation.

## Facts about the pinned GPUI that later work needs

- **`force_width` counts glyphs, not cells.** `shape_line(.., force_width)` puts the n-th base
  glyph on the n-th cell (`line_layout.rs`, `apply_force_width_to_layout`). A wide character
  would get one cell and shift everything after it, and a fallback glyph narrower than half a
  cell is taken for a combining mark. The grid therefore shapes with `force_width` only runs
  of single-cell characters from ranges a terminal font covers, checks the result, and shapes
  every other cluster alone at its own column.
- **`force_width` only corrects drift above 1 px**, so the cell width must be the font's own
  advance (7.617 px here, not rounded); with a rounded cell width glyphs would be unevenly
  spaced.
- **DirectWrite positions glyphs in the order it draws runs** and the backend ignores the bidi
  level, so right-to-left text shaped together with other text cannot be trusted to keep its
  byte indices. Shaping each such cluster alone avoids the question.
- **A fallback font changes the ascent and descent of a shaped line**, and `ShapedLine::paint`
  centres by them. The grid moves every piece so that all baselines coincide.
- **An inactive window is limited to about 30 frames per second** by default
  (`WindowOptions::inactive_frame_interval`). Any frame-time measurement has to say whether the
  window was active.
- **The headless test platform** gives every character an advance of 0.6 em and every font the
  same metrics, so headless tests can assert layout, caching and repaint counts but not glyph
  positions from real fonts.

## Not measured, pending

- Release profile and a quiet machine. The script is committed for that; it opens the demo
  unfocused, off the primary display when there is a second one, without a console window,
  and reads only the demo's own window. Its `-NoNewWindow` start and the demo's automatic
  choice of display have not been run on a real window yet.
- M-04 as specified: scrolling a 1M-line, 10k-block history. That needs the block list.
- macOS (Metal) and Linux (Vulkan): the default-font selection is written and compile-gated,
  nothing was run. Pending CI.
- Golden-image tests (spec §14.1), scale factors other than 1.0 on a real display, GPU memory.
- A 10-minute idle trace for M-07.

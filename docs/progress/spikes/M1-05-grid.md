# Spike M1-05: terminal grid element on the Windows DirectX 11 backend — frame time, idle, memory

Date: 2026-11-14 · GPUI: Zed v1.28.1, commit `e8bc16ac` (ADR-016) · WP M1-05 ·
code: `crates/console-ui/src/terminal/`, harness: `crates/console-ui/examples/grid_demo.rs` and
`grid_demo_measure.ps1`.

## Conditions

| | |
|---|---|
| Machine | AMD Ryzen 5 5600X (6 cores, 12 threads), 16 GB RAM, Windows 10 Home 22H2 (19045) |
| GPU, renderer | NVIDIA GeForce RTX 3060 Ti, driver 32.0.16.1692; GPUI DirectX 11 backend, DirectWrite |
| Display | 1920×1080 at **165 Hz** (frame period 6.06 ms), scale factor 1.0 (96 DPI) |
| Build profile | **dev** (`console-ui` at `opt-level = 0`, dependencies including GPUI at `opt-level = 1`). Release builds are not allowed in a work package. |
| Font | Cascadia Mono 13 px (first installed family of the default list), cell 7.617 × 16 px, ligatures off |
| Machine load | **Not idle.** Ten other agents were compiling on the same machine. The load of the whole machine is printed next to each run. |
| Dataset | `grid_demo`: every row of the grid has content; ten row kinds repeat (see below). One row and the cursor change on every frame. |

The ten row kinds: a coloured prompt; plain ASCII; **a row with a different 256-colour background
in every cell**; **a 24-bit gradient with a different foreground and background in every cell**;
box drawing and block elements; CJK wide text; emoji sequences, combining marks, right-to-left
letters and fallback symbols; every attribute (bold, italic, underline, strikethrough, dim,
inverse, hidden); a full line of words in 14 colours; a blank row. Two rows in ten therefore
have one rectangle per cell, which is far denser than ordinary terminal output.

MEASUREMENTS_PLACEHOLDER

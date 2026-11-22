# Spike V — the emulator library (spec §19.2, D-03)

Date: 2026-11-15; round 4, the Linux round, and round 5 on 2026-11-16 · WP M0-05 · Spec: §5 (all), §7.4,
§10.3, §12.2, §13.5, §14.2, §14.3, §15.1.
Machines: rounds 1–4 on a Windows 10 desktop (12 cores, 16 GB, MSVC, Rust 1.97.1) shared with
other agents' builds, so those timings are indicative only. The Linux round ran on EC2 builders
(`cargo xtask remote`): Linux arm64 (c7g.4xlarge, Graviton3, 16 vCPU) and Windows x64
(c7i.2xlarge and c6i.2xlarge, 8 vCPU); see "Linux and EC2". Linux x86_64: the library is
cross-built and `console-terminal` compile-checked, not run. macOS: not built (the default
build compiles for `aarch64-apple-darwin`).

Lead decision (2026-11-15): libghostty-vt accepted provisionally, on two conditions: (a) the
output path stops being the M-08 bottleneck, (b) the suite passes on Linux through EC2.
Round 2 (bulk read) met (a) for plain text; round 3 built the three styled-path steps the lead
asked for (end of "Throughput"). Round 4 fixed the nine follow-ups of the independent FFI review
(see "Round 4"). (b) met: the suite passes on Linux arm64 and on EC2 Windows. (a) is met for
plain text everywhere, but not for SGR-heavy text on the EC2 machines (38–46 MiB/s, on a par
with `alacritty_terminal`); the profile says where that time goes (see "Linux and EC2").

## Result

Both libraries run behind one adapter API (`console_terminal::Emulator`) and one conformance
suite of 70 cases, on Windows MSVC and on Linux arm64.

| | `alacritty_terminal` 0.26.0 | libghostty-vt 1.0.1 (Console's own binding) |
|---|---|---|
| Conformance (70 cases, same suite) | **66** | **69** |
| Grapheme clustering (§5.7 requirement) | no: a ZWJ family emoji takes 6 cells | yes: 2 cells |
| Idle 80×24 instance: process resident / commit | +101 KiB / 2,143 KiB Rust heap | +17 KiB / 1,552 KiB reserved, 0.3 KiB Rust heap |
| After a 48-line command, 80×24: process resident (Windows working set / Linux VmRSS) | +2,033 KiB / +2,023 KiB | +172 KiB / +30 KiB |
| Parser and screen alone (plain text, alternate screen), final code on EC2 | 90–114 MiB/s | 658–886 MiB/s |
| Whole emulator stage, plain text 80×24 (optimized package), final code on EC2 | 40–49 MiB/s | 87–101 MiB/s |
| Whole emulator stage, SGR-heavy text, final code on EC2 | 40–47 MiB/s | 38–46 MiB/s |
| Whole emulator stage, plain / SGR-heavy, desktop, round 3 (before round 4's parser follow) | 45–46 / 54 MiB/s | 126–129 / 58–59 MiB/s |
| `cargo deny check licenses` | ok | ok (`--all-features`) |
| Extra toolchain | none | Zig 0.17.1 (399 MB), one 3–7 minute library build per target |

**Proposed decision: libghostty-vt**, through Console's own binding. Details, the remaining
output-path cost, and follow-ups below.

## What was built

| Part | Where | What it does |
|---|---|---|
| Pin | `crates/console-terminal/vt_pin.rs` | Versions, URLs, SHA-256 of Zig 0.17.1 (six hosts) and the libghostty-vt 1.0.1 source and deps tarballs; cache layout; the stamp text. Read by xtask and by `build.rs` |
| `cargo xtask vt` | `xtask/src/vt.rs` | Downloads into `%LOCALAPPDATA%\console-dev\vt` (`$XDG_CACHE_HOME`/`$HOME/.cache` elsewhere), verifies SHA-256 before extracting, runs `zig build -Demit-lib-vt -Doptimize=ReleaseFast --system <deps>` (Zig fetches nothing), installs `lib/`, `include/`, and a stamp. `--target` (repeatable), `--print-dir`, `--zig-only`; for single-use builders `--then "<cargo args>"`, `--bench`, `--profile-sgr` (see "Linux and EC2") |
| Bootstrap | `xtask/src/bootstrap.rs` | Item `zig 0.17.1 (libghostty-vt)`: present, or downloaded and verified |
| Link step | `crates/console-terminal/build.rs` | Feature `ghostty` only: links the stamped library; never downloads. Missing library: fails with "Run `cargo xtask vt --target <t>` once" |
| Binding | `src/ghostty/ffi.rs` | Hand-written from the pinned headers: 29 functions and the structs. Tests check every struct size and field offset, every enum value, and the style-flag bits against the linked library's type manifest (`ghostty_type_json`) |
| Cell layout | `src/ghostty/layout.rs` | Reads the packed `GhosttyCell` layout from the manifest at run time and refuses one it does not understand; a test pins the 1.0.1 layout so a moved pin fails loudly |
| Backend | `src/ghostty/mod.rs` | `VtScreen` over the C ABI. Rows are read in bulk: one render-state update captures the screen and, with an overscan request, the scrolled-off rows; each row is one array of packed cells decoded in Rust. Only styles and multi-codepoint clusters need extra calls; a style is read once per id and row, and a row's fields come from one `ghostty_render_state_row_get_multi` call. Scrollback is read in batches within one `feed` call and always before a sequence that can change it or the active screen; a size the program changed (DECCOLM) is put back; the library stores no kitty image and buffers no APC payload. XTVERSION answers `Console 0.1.0` |
| Parser follower | `src/parse.rs` | Follows the DEC parser state as libghostty-vt implements it (8-bit C1 controls act inside sequences and SOS/PM/APC strings, are data at ground and in OSC/DCS data), with a `ParserDialect` per library for what differs in vte (no 8-bit controls; `CSI … J` parameter rules). The adapter finds ED 2/ED 3 with it, the backend the sequences that change the scrollback and DECCOLM |
| Adapter | `src/emulator.rs` | `Emulator<S>`: feed in order (in slices of up to 64 KiB, split only around ED 2/ED 3); output as logical lines with style runs; `Cleared` markers for ED 2/ED 3 on the primary screen; `finish_run` (leaves the alternate screen, outputs the primary rows, resets protection, origin mode, margins, scroll region, and the active display, clears, checks the screen is blank; modes, pen, character sets, keyboard stack kept); screen updates with changed rows, held during DEC 2026; feeding bounded by rows and bytes; lines split at 64 KiB, also within one row |
| Reply filter | `src/replies.rs` | Allow-list of reply shapes (CPR, DSR, DA1/2/3, DECRQM, kitty flags, numeric size reports, XTVERSION). Drops every OSC reply, DECRQSS, XTGETTCAP, ENQ answerback |
| Suite | `src/conformance.rs` | 70 cases through the adapter, run for both libraries; property tests |
| Measurements | `examples/vt_bench.rs` | Memory, throughput, screen-update cost through the adapter, plus one diagnostic (the backend alone) |

The pre-existing `VtScreen` API, which `console-blocks`, `console-mux`, and `consoled` use, is
unchanged apart from additions: an associated constant `EIGHT_BIT_CONTROLS` (default `false`),
`MAX_PENDING_BYTES`, and `Row::output_bytes`. The adapter is additive.

### Clean-cache build on Windows (`cargo xtask vt`, cache directory did not exist)

| Step | Time |
|---|---|
| Download and verify Zig zip (100 MB), source (4.5 MB), deps (5.9 MB); extract | 17.1 s |
| `zig build` for `x86_64-windows-msvc` (`-j7`, below-normal priority) | 212.7 s |
| Whole command incl. compiling xtask | 267.9 s |

Result: `ghostty-vt-static.lib` 13.2 MB. Cache after the build: Zig 399 MB, source 25 MB, deps
25 MB, installed library 24 MB, downloads 10 MB (the Zig archive is deleted after extraction;
Zig's build caches are deleted after the build). SHA-256 values: the release `SHA256SUMS` on
`release.files.ghostty.org` (matches the third-party crate's lock file) and
`ziglang.org/download/index.json`.

## Conformance (spec §15.1)

Same 70 cases for both libraries, all through `Emulator`. A library lists the cases it is known
to fail; the tests assert exactly those fail.

| Failing case | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| `emoji_zwj_width` | FAIL: no grapheme clustering, ZWJ family = 6 cells | pass |
| `origin_mode_cursor_report` | FAIL: CPR absolute in origin mode | pass |
| `reflow_keeps_rows_on_screen` | FAIL: narrowing scrolls rows off although blank rows are free | pass |
| `replies_that_are_answered` | FAIL: XTVERSION not implemented | pass |
| `mouse_modes` | pass | FAIL: resetting 1003 leaves 1002 on (xterm: off) |
| **Total** | **66 of 70** | **69 of 70** |

New or changed against the earlier suite (M0-03, spec v1.2): output as logical lines
(`output_lines_in_order`, `wrapped_line_leaves_as_one_line`, `long_lines_are_output_in_parts`,
`no_line_lost_in_100k_lines`); §5.3 clears (`erase_display_during_run`,
`clear_scrollback_during_run`); run end (`finish_run_outputs_the_screen`,
`finish_run_clears_and_keeps_modes`); live screen (`screen_updates_carry_changed_rows`,
`synchronized_update_holds_screen`); allowed replies (`replies_that_are_answered`). The three
no-echo cases that libghostty-vt failed in M0-03 (DECRQSS, colour query after a set, XTGETTCAP)
now pass for both through the reply filter. Round 4 added seven, all passing for both:
`finish_run_clears_protected_cells`, `finish_run_resets_origin_mode`,
`finish_run_leaves_the_alternate_screen`, `eight_bit_erases_are_recorded`,
`program_cannot_change_the_size`, `long_rows_are_output_in_parts`,
`pending_output_is_bounded_by_bytes`.

Property tests (300 random VT streams each unless noted; since round 4 the streams also contain
8-bit controls, mode save and restore, SPA/EPA and DECSCA, origin mode and margins, DECCOLM): any
split gives the same screen, output, and replies, and after `finish_run` the screen is blank, the
cursor home, the primary screen shown, without the full-reset fallback (both libraries); after
every piece that ends in an ASCII byte, the backend's followed parser state equals the library's
(`GHOSTTY_TERMINAL_DATA_VT_GROUND`); marker-scanner transparency (600, alacritty);
libghostty-vt incremental row conversion equals a full re-read; the bulk decoding equals
`ghostty_cell_get` field by field for every visible cell; scrollback rows read in bulk equal the
same rows read cell by cell, and so do the visible rows. Further libghostty-vt tests: styled
output whose scrollback spans several pages reads the same in bulk as cell by cell; a
10,000-row reflow (beyond the overscan limit) keeps every row in order; rows waiting in the
library equal exactly the rows that left, across RIS, ED 2, ED 3, screen switches, the same
introduced by 8-bit controls, and a mode restore that switches screens; a row read that fails
(test hook, at five positions) falls back to per-cell reads with nothing lost or repeated; a
4 MiB kitty APC payload grows the library's allocations (counted through a custom allocator) by
less than 64 KiB, while a terminal with the library's defaults grows by at least 4 MiB;
XTVERSION. `windows nextest -p console-terminal --all-features`: 215 passed, 0 failed (128 with
default features). The direct dependents (`console-blocks`, `console-mux`,
`consoled`): 588 tests passed; `xtask`: 153.

### Probes (differences without a wrong answer)

| Probe | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| DA1 / DA2 | `CSI ? 6 c` / `CSI > 0;2600;1 c` | `CSI ? 62;22 c` / `CSI > 1;0;0 c` |
| XTVERSION | none | `DCS > \| Console 0.1.0 ST` (callback) |
| DECRQM 2027 | 0 (not recognised) | 1 (set: Console turns it on, the library's default is off) |
| `CSI 18 t` | answered | not answered (no size callback set) |
| Library reply to DECRQSS SGR, before the filter | none | `DCS 1 $ r 0;1 m ST` |
| Library reply to OSC 4 query after a set, before the filter | none | the colour that was set |
| Rows the library moves to its scrollback on ED 2 | 4 (adapter drops them) | 0 |
| Cells: U+2764 U+FE0F / flag / U+00AD | 1 / 2 / 0 | 2 / 2 / 1 |

## Measurements

`vt_bench` through `Emulator`, 200 instances per size, inputs fed in 64 KiB writes. Inputs and
profiles are the same as in the first measurement; the diagnostic line (the backend alone) is new.

### Memory per instance (spec §10.3), final code

| | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| Idle 80×24: Rust heap / process resident | 2,142.6 KiB / +101 KiB | 0.3 KiB / +16.6–17.8 KiB |
| Idle 200×50: Rust heap / process resident | 2,523.7 KiB / +489–491 KiB | 0.3 KiB / +12.0–12.6 KiB |
| After 48 lines (80×24): Rust heap / resident | 4,048.8 KiB / +2,033 KiB | 1.8 KiB / +171.1–172.3 KiB |
| After 100 lines (200×50): Rust heap / resident | 7,242.4 KiB / +5,340 KiB | 3.2 KiB / +635.2–637.6 KiB |
| Library's own report (pages, both screens) | — | 1,552 KiB reserved, 388 KiB "resident" (counts whole pages) |
| Flat under sustained output | yes (`tests/bounded.rs`) | yes: pages unchanged after 50,000 more lines |
| 4 MiB kitty APC payload | not buffered (vte drops APC) | < 64 KiB with Console's settings; ≥ 4 MiB with the library's defaults (65 MiB APC limit, 10 MB image store) |

The bulk read costs memory: with per-cell reads the libghostty-vt instance was +33.7 KiB after
48 lines and +134.5 KiB after 100 lines at 200×50; the render state's row copies raise that to
the figures above. Process resident: Windows working set from `tasklist`.

### Throughput (spec M-08 needs ≥ 50 MB/s through the whole pipeline)

This section is the desktop, up to round 3; round 4 did not re-run `vt_bench` there. The final
code's numbers on EC2 (Linux arm64, Windows x64) are in "Linux and EC2". Round 4 removed the cross-row style cache, which the A/B below
showed to be worth nothing measurable, and added a parser follow for each piece that starts
with `ESC` (text pieces return at the first byte).

"dev": the workspace dev profile (`console-terminal` at opt-level 0, which is also where
`alacritty_terminal`'s generic parser is compiled), inputs of 16 MiB plain / 8 MiB others.
"optimized package": the same dev build with
`--config profile.dev.package.console-terminal.opt-level=3` (debug assertions and overflow checks
off for that package) and `--config 'profile.dev.package."*".opt-level=3'`, 32 MiB / 16 MiB; not
`--release`. libghostty-vt itself is always Zig `ReleaseFast`. Pairs are two runs; the
machine's load changed between runs (see the alacritty spread).

| Input | Profile | `alacritty_terminal` first / round 2 / round 3 | libghostty-vt first / round 2 / round 3 |
|---|---|---|---|
| Plain text, 80×24, output taken | dev | 4.9 / 5.4, 5.6 / 5.4, 5.5 | 5.2 / 30.9, 30.7 / 34.7, 33.6 |
| SGR-heavy lines | dev | 5.3 / 7.2, 7.0 / 7.0, 6.3 | 6.4 / 15.7, 15.8 / 15.0, 14.9 |
| TUI frames, 120×40, alternate screen | dev | 11.1 / 13.2, 13.4 / 12.9, 12.5 | 76.6 / 125.1, 125.4 / 123.2, 126.6 |
| Plain text, 80×24, output taken | optimized | 34.0, 42.2 / 23.1, 35.2 / 45.5, 46.1 | 23.4, 23.4 / 109.7, 108.8 / **126.3, 127.7** |
| SGR-heavy lines | optimized | 41.1, 42.2 / 34.4, 50.3 / 53.6, 53.8 | 27.0, 29.6 / 47.4, 51.7 / **57.9, 57.7** |
| TUI frames | optimized | 74.8, 80.8 / 64.3, 87.2 / 91.9, 93.0 | 175.5, 177.6 / 188.7, 219.4 / 228.2, 231.1 |
| Plain text on the alternate screen (parser and screen only) | optimized | 94.4, 107.9 / 74.5, 102.9 / 109.3, 107.5 | 915.7, 935.5 / 830.8, 756.1 / 984.1, 992.0 |
| Diagnostic: plain text, backend alone | optimized | — / 41.5, 44.4 / 49.5, 49.2 | — / 112.6, 109.0 / 131.5, 126.9 |

The dev-profile "first" numbers are one run (the alternate-screen input did not exist yet).
Dev profile, alternate screen: alacritty 11.7, 11.4 (round 2), 11.3, 11.5 (round 3);
libghostty-vt 891.4, 907.5 (round 2), 955.1, 964.0 (round 3) MiB/s. `alacritty_terminal`'s code
did not change in round 3, yet its numbers rose 12–30 %: the machine was quieter.

How libghostty-vt's plain-text number moved, optimized package, two runs per step (all changes
are in Console's code; inputs unchanged):

| Step | Plain | SGR-heavy | Resident after 48 lines |
|---|---|---|---|
| Per-cell reads through grid references (first report) | 23.4, 23.4 | 27.0, 29.6 | 33.7 KiB |
| Bulk read of packed cells, harvest after every piece | 42.1, 38.9 | 24.5, 19.6 | 751 KiB (fixed 4096-row overscan request) |
| Batched harvest; adapter feeds 64 KiB slices; overscan only as needed | 38.4, 38.5 | 36.0, 39.9 | 172 KiB |
| One-pass row conversion; one-row lines moved, not copied | 41.2, 50.6 | 40.6, 42.2 | 172 KiB |
| Runs of narrow one-codepoint cells appended at once | 91.0, 83.4 | 54.4, 53.1 | 172 KiB |
| Characters appended in place; masks hoisted; ASCII shortcut (round 2) | 109.7, 108.8 | 47.4, 51.7 | 172 KiB |
| Styles cached across rows of a page; one call per row; scratch reused (round 3; the cross-row cache was removed again in round 4) | 126.3, 127.7 | 57.9, 57.7 | 171–172 KiB |

Because the machine's load moved between those runs, round 3 was also measured as an
interleaved A/B in one session (round-2 code, round-3 code, round-2, round-3; only
`src/ghostty/` differs):

| Code | Plain | SGR-heavy | TUI | `alacritty_terminal` plain in the same run |
|---|---|---|---|---|
| Round 2 (b715e2e) | 118.9, 130.0 | 53.8, 58.5 | 219.7, 233.6 | 42.3, 44.2 |
| Round 3 (47064b3) | 128.7, 127.6 | 57.9, 59.0 | 235.7, 227.9 | 45.6, 46.2 |

The three styled-path steps change the numbers by a few percent at most, inside the spread of
the runs. Most of the standalone round-2 → round-3 gain was the quieter machine. In the dev
profile the cross-row cache costs slightly more than it saves for SGR-heavy text (15.7/15.8 →
15.0/14.9). The later failure-path change (1c88a04) touches only the error path.

Where the time goes, from a timed run of the bulk path before the fast paths (plain text,
637 ms in all): the library's render-state updates 17 ms, `vt_write` 56 ms, Console's row
conversion 499 ms. The fast paths cut the conversion. After round 3 a row costs three calls
(next row, one multi-field read, the wrap flag) plus its two output allocations; styled text adds
one style read per style id and row (round 4; round 3 had a page lookup and a style read per
page and id). The A/B shows that the per-row calls and
style reads were not what bounds SGR-heavy text in this build; that remaining cost was not
located further (no profiler on this machine, and further timing was out of this round's scope).

**Condition (a), measured:** in the optimized-package profile the emulator stage runs plain text
at 126–129 MiB/s (about 2.5× M-08's 50 MB/s, about 2.8× `alacritty_terminal` in the same runs) and
SGR-heavy text at 58–59 MiB/s (just above M-08, 1.1× `alacritty_terminal`). A release build (LTO, one
codegen unit) was not allowed here and would change all numbers.

### Live screen updates (spec §7.4 kind 3), optimized package, round 3

| | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| 80×24: full / one changed row | 28.2–30.3 µs / 20.8–21.5 µs | 15.9–16.2 µs / 5.0 µs |
| 200×50: full / one changed row | 113.9–116.7 µs / 102.3–102.8 µs | 46.6–46.8 µs / 11.4–11.9 µs |

libghostty-vt's render state reports changed rows, so an update converts only those; the
`alacritty_terminal` backend reads every row (its damage tracking is not used).

### Build cost

| | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| Rust crates in the graph (`cargo tree -e normal`, all targets) | 55 | 7 (thiserror, memchr, proc-macro helpers), plus serde_json for the layout manifest |
| Clean Rust build of `console-terminal` + example, fresh target dir | 48.3 s, 157 MiB | 16.1 s, 110 MiB (links the 13.2 MB static library; measured before serde_json was added) |
| Non-Rust step | none | `cargo xtask vt` once per target: 17 s download, 213 s Zig build, 483 MB cache |
| Linux / macOS cross `check` from Windows (default features) | pass / pass | Linux: stops at `build.rs` asking for `cargo xtask vt --target x86_64-unknown-linux-gnu` (expected; the library must be built on or for that target) |

### Licences of everything in each build graph (spec §14.3)

- `alacritty_terminal` path: all Rust; MIT, Apache-2.0, MIT OR Apache-2.0, Unlicense OR MIT,
  MIT OR Apache-2.0 OR Zlib, Apache-2.0 WITH LLVM-exception (rustix), Unicode-3.0
  (unicode-ident). Includes PTY and event-loop crates Console does not use (`miow`, `polling`,
  `signal-hook`, `rustix-openpty`, ...).
- libghostty-vt path, from the release's `deps/libghostty-vt-third-party.json` and the package
  licence files: libghostty-vt (MIT); linked: highway 1.2.0 (Apache-2.0 OR BSD-3-Clause), simdutf
  9.0.0 (Apache-2.0 OR MIT), uucode 0.2.0 (MIT AND Unicode-3.0), wuffs 0.4.0-alpha.10 (Apache-2.0
  OR MIT), translate_c 2.0.0 (MIT); build only: aro (MIT AND Unicode-3.0), Zig 0.17.1 (MIT).
  Rust side: thiserror, memchr, serde_json (MIT/Apache-2.0, Unlicense OR MIT).
- `cargo deny --all-features check licenses`: **licenses ok** (the M0-03 failure came from the
  third-party binding's downloader, `ureq` → `webpki-roots`, which is gone).

## Findings

libghostty-vt 1.0.1 through its C ABI:

- The C ABI is complete for Console's needs and documented in the headers: replies by callback;
  title reports, clipboard read, ENQ, size reports, and checksum reports are off by default;
  a resize option that never pulls output back; per-row dirty flags; overscan rows in the render
  state; bulk packed cells with a machine-readable layout; memory introspection; a
  custom-allocator hook; an XTVERSION callback; kitty graphics (compiled in; Console turns the
  image store off and buffers no APC payload, since it handles the protocol itself, §5.6).
- It does not hand out rows as they scroll off (neither library does) and does not report ED 2
  or ED 3; the adapter recognizes those two sequences itself (`EraseScanner`).
- It answers DECRQSS and reports colours the program set; the reply filter drops both.
- Grapheme clustering (mode 2027) is off by default; Console makes it the reset default.
- Style ids are page-local, and the render state does not rebuild its copy of a row that moved
  in memory without being dirty, so a cache keyed by page across rows is not safe (review); round
  4 caches styles within one row only.
- Its parser follows the DEC state table: an 8-bit C1 control inside an escape sequence, a
  control sequence, a DCS header, or an SOS/PM/APC string acts like its 7-bit form (`ESC 0x9B 3 J`
  is ED 3); at ground and inside OSC/DCS data it is data. `alacritty_terminal` (vte 0.15) ignores
  8-bit controls everywhere. A restore of saved private modes (`CSI ? Pm r`) can switch screens;
  DECCOLM with mode 40 resizes the terminal (to 80 or 132 columns), then erases the screen.
- ED 2 moves the screen into the scrollback when the last non-blank row is a shell prompt marked
  with OSC 133 (the adapter drops such rows), and `CSI 22 J` (a kitty extension) always does.
- The handle is a raw pointer, so the backend is not `Send`; the headers describe use from
  another thread under a lock, so `Send` could be asserted after review.
- No defect found by this suite, the property tests, or the bounded-memory test.

`alacritty_terminal` 0.26.0: unchanged from M0-03 (six upstream defects worked around in the
adapter, no grapheme clustering, about 2 MiB of commit per instance and 2 MiB resident after
scrolling). It moves the erased screen into its scrollback on ED 2 (the adapter drops those
rows, §5.3), and it has no XTVERSION. Its row conversion did not get the fast paths above.

## Round 4: follow-ups of the FFI review

For items 1, 2, 3, and 7 the fix was reverted and the tests run: each named test failed. Item 4's
test measures a terminal with the library's defaults as well (it buffers the payload). Items 5,
6, and 9 change nothing a test can observe: 5 removes code, 6 is about Rust's aliasing rules
(Miri cannot run the C library), 9 is a comment.

| # | Finding | Fix | Test |
|---|---|---|---|
| 1 | `finish_run`'s clear could be defeated: SPA-protected cells survive ED, origin mode homes to the region top, a run ending on the alternate screen left its primary rows for the next run | CAN; leave the alternate screen (`CSI ? 1049 l`, as the program's exit would) and output the primary rows with this run; then DECSCA 1/0, origin mode off, DECLRMM off, `CSI r`, `CSI H`, ED 0; check the screen is blank (fallback: RIS and the tracked modes set again) | three `finish_run_*` cases; every random stream checks the blank screen and that the fallback was not needed; a unit test drives the fallback |
| 2 | Rows lost or stranded: 8-bit C1 introducers and `CSI ? Pm r` went unnoticed | `parse.rs` follows the parser; C1 bytes outside ground and the restore count as "may change scrollback"; `EraseScanner` honours C1 where the library does | `waiting_rows_survive_scrollback_changes` (exact rows, C1 and restore variants), `eight_bit_erases_are_recorded`, scanner unit tests, the follower-equals-library check |
| 3 | DECCOLM resized the library behind the backend | after a mode change, compare the library's size and resize back, reading moved rows first | `program_cannot_change_the_size`; random streams with DECCOLM keep the size |
| 4 | Kitty graphics inside the library | image store 0, `APC_MAX_BYTES` 0 | the APC allocation test above |
| 5 | Cross-row style cache unsafe for moved rows | removed; per-row cache kept; module doc fixed | the bulk-versus-per-cell property tests |
| 6 | Callback userdata taken from a `Box` that moved later | `Box::into_raw` before the address is handed out; freed after the terminal | existing reply tests (moved screen) |
| 7 | No byte bound on pending output | `MAX_PENDING_BYTES` (2 MiB, a quarter of the host's 8 MB) in the adapter and both backends; one-row lines over 64 KiB are split at cluster boundaries | `pending_output_is_bounded_by_bytes`, `long_rows_are_output_in_parts`, split unit test |
| 8 | Test gaps | failure hook for the bulk-read fallback; exact equality; new fragments; blank screen after every run | as listed |
| 9 | `Drop` SAFETY comment | says the render state holds page pins it does not dereference after the terminal is freed | — |

## Linux and EC2 (2026-11-16)

**How.** A Linux builder serves one run, so the library must be built in the run that tests
it. `cargo xtask vt` gained four options (all in `xtask/src/vt.rs`): `--target` may repeat;
`--then "<cargo args>"` runs cargo commands after the build (each runs even if one before
failed; the task fails if any did); `--bench` runs `vt_bench` with the profiles of this report
(dev once with 16, optimized package twice with 32); `--profile-sgr` profiles the SGR-heavy
input on Linux. One run did everything for Linux:

```text
cargo xtask vt --target aarch64-unknown-linux-gnu --target x86_64-unknown-linux-gnu \
  --then "clippy -p console-terminal -p xtask --all-features --all-targets -- -D warnings" \
  --then "nextest run --no-fail-fast -p console-terminal -p console-blocks -p console-mux -p consoled -p xtask --features console-terminal/ghostty" \
  --then "check -p console-terminal --features ghostty --all-targets --target x86_64-unknown-linux-gnu" \
  --bench --profile-sgr
```

**Runs** (first line of each log: `run <id>: <os> at <sha>`). One earlier run sent main's `HEAD`
(8cb2672) because of the shared `xtask.exe` checkout bug; it stopped at "unrecognized subcommand
'vt'" and is not used.

| Run | OS, instance | Commit | Result |
|---|---|---|---|
| 20261116-180452-0b40 | Linux arm64, c7g.4xlarge | de06cd5 (round 4) | library 232 s (arm64), 233 s (x86_64, cross); clippy ok; one `console-terminal` property case failed (below); x86_64 check ok; bench; profile |
| 20261116-180504-9971 | Windows, c7i.2xlarge | de06cd5 | library 191 s; `console-terminal` + `xtask`: 446 of 447 (xtask's `hygiene::tests::this_repository_passes_hygiene` timed out at 120 s on the builder); bench |
| 20261116-183209-4bee | Linux arm64, c7g.4xlarge | 5e3ad79 (fixes below) | library 295 s / 298 s; clippy ok; `console-terminal` (all 219), `console-blocks`, `xtask`: no failure; x86_64 check ok; bench; profile |
| 20261116-183209-1464 | Windows, c6i.2xlarge | 5e3ad79 | library 407 s (63 s extraction); `console-terminal`: 219 of 219; bench |
| 20261116-184948-41db | Linux arm64, c7g.4xlarge | 5e3ad79 | the two regression tests below, 12 terminals each |

Dependents on Linux arm64 (run 4bee): `console-blocks` and `xtask` pass. `console-mux` fails
two live-shell tests in both Linux runs (`a_forced_end_takes_the_shell_and_what_it_started`:
"the output was read to its end"; `two_clients_typing_at_once_never_interleave_inside_a_line`:
timed out at 60 s). `consoled` fails 38 tests, all with "/tmp/.tmp… is not a private directory of
the current user; refusing to use it" (its own temp-directory check on the builder). This WP
changes neither crate; `console-terminal` changes for them are additions (`VtScreen::
EIGHT_BIT_CONTROLS`, `MAX_PENDING_BYTES`, `Row::output_bytes`) and the byte bound.

**Found and fixed in this round** (5e3ad79):

- Text written in the same piece as DECCOLM was printed at 132 columns before the backend put
  the size back, so the result depended on how the stream was split (the property test found
  it on Windows). The sequence is now written, the size kept, then the text. Regression test
  `text_after_deccolm_does_not_depend_on_the_split` (fails without the fix).
- On Linux arm64 one property case (2×1 screen, DECCOLM with text in the same write) gave two
  different observations for the same input in one process. The text fix above removes the
  132-column reflow involved; in addition the backend now starts a new render state after each
  library resize, because the render state decides what to copy again by comparing with its
  last update. In isolation (12 terminals, with and without the new render state, Windows and
  Linux arm64) the case did not reproduce, so which change removed it is not shown; the case's
  seed replays and passes on Linux. Regression tests `a_size_round_trip_reads_the_same_twice`,
  `rows_after_a_size_round_trip_are_read_fresh`.
- The one-line fix the profile pointed to: `Follower::step` and its helpers are `#[inline]`
  (the dev profile's codegen units kept every byte of every escape sequence a function call).

**Throughput, optimized package, MiB/s, two runs each** (same inputs as before):

| Machine, commit | libghostty-vt plain / SGR / TUI / alt. screen | `alacritty_terminal` plain / SGR / TUI / alt. screen |
|---|---|---|
| Linux arm64 c7g.4xlarge, de06cd5 | 100.2, 100.7 / 38.2, 38.3 / 138.3, 138.8 / 663.0, 663.1 | 45.8, 45.2 / 40.3, 40.3 / 76.1, 75.1 / 97.3, 95.8 |
| Linux arm64 c7g.4xlarge, 5e3ad79 | 88.0, 86.8 / 39.2, 40.8 / 161.4, 161.8 / 670.4, 658.2 | 41.6, 42.3 / 42.7, 42.7 / 79.3, 79.1 / 97.1, 97.2 |
| Windows c7i.2xlarge, de06cd5 | 93.5, 100.5 / 45.3, 45.8 / 173.5, 164.9 / 882.4, 885.8 | 48.0, 48.7 / 46.5, 45.2 / 90.1, 86.0 / 113.7, 111.6 |
| Windows c6i.2xlarge, 5e3ad79 | 88.0, 88.7 / 43.5, 43.5 / 160.4, 159.9 / 710.8, 721.5 | 40.5, 40.6 / 44.0, 44.0 / 79.9, 78.8 / 91.9, 90.1 |

Dev profile (one run, 16 MiB plain): Linux 5e3ad79 libghostty-vt 14.8 / 4.6 / 16.3 / 103.1,
`alacritty_terminal` 3.3 / 3.4 / 6.2 / 7.0. Screen updates, final code, Linux arm64: libghostty-vt
80×24 full 23.4 µs, one row 6.3 µs, 200×50 69.9 / 16.0 µs; `alacritty_terminal` 27.5 / 22.6 µs,
115.6 / 105.4 µs. Memory per instance on Linux (VmRSS, 200 instances): libghostty-vt +13–14 KiB
idle, +30 KiB after 48 lines; `alacritty_terminal` +100 KiB idle, +2,023 KiB after 48 lines.

The two Linux runs used the same instance type but different hosts: `alacritty_terminal`, whose
code did not change, moved by −8 % (plain) and +6 % (SGR) between them, so differences of that
size between the rows are not attributable to the code. Against the desktop's round-3 numbers
the EC2 machines are slower per core, and round 4 added the parser follow (below).

**Where the SGR-heavy time goes** (Linux arm64). `perf` cannot sample as the builder's user
(`kernel.perf_event_paranoid` is 4 on the Ubuntu 7.0 AWS kernel, and runs do not get root), so
`--profile-sgr` uses Valgrind's callgrind (fetched from the apt sources and unpacked without
root): instructions, not time, for vt_bench's timed part only (2 MiB of SGR-heavy lines,
libghostty-vt, optimized package), grouped by component from the exclusive costs:

| Component | de06cd5 | 5e3ad79 |
|---|---|---|
| Library: parsing and terminal (`vt_write`, SGR, print, style set) | 178 M | 165 M (35.5 %) |
| Console: parser follow, round 4 (adapter erase scan; backend scrollback check, with the feed loop it is inlined into) | 203 M | 135 M (29 %) |
| Console: row conversion (styles, decode, runs) | 81 M | 79 M (17.0 %) |
| Allocation and copies (libc, Rust) | 24 M | 25 M (5.3 %) |
| Library: render state | 21 M | 21 M (4.5 %) |
| Library: erasing the scrollback after each harvest | 10 M | 9 M (2.0 %) |
| Console: splitting pieces (memchr) | 7 M | 8 M (1.7 %) |
| Total of the timed part | 557 M | 465 M |

Console's own code is about half of the instructions on SGR-heavy text. Its largest part is
round 4's parser follow, which steps through every byte of every escape sequence twice (once in
the adapter for ED 2/ED 3, once in the backend for the scrollback hazards), and SGR-heavy text is
mostly escape sequences. Inlining cut that part by a third (17 % fewer instructions in all); the
wall-clock SGR numbers moved by +3 to +6 %, within the host spread. Not done this round (no
optimisation was asked for): one shared pass instead of two, and a fast path over parameter
bytes. The row conversion is the next 17 %.

## Round 5: follow-ups of the re-review (2026-11-16)

The re-review (APPROVE_WITH_FOLLOWUPS) asked for five things; each fix has a test.

| # | Finding | Fix | Test |
|---|---|---|---|
| 1 | `CSI 1 $ }` (DECSASD: the status line is the active display) makes libghostty-vt discard printed text until RIS or DECSTR; the clear after a run did not undo it, so one program blanked every later run | `CSI 0 $ }` in the clear after a run | `finish_run_returns_to_the_main_display` (without the fix the next run's text is discarded: `Terminal.print` returns early off the main display; not run without the fix); `CSI 1 $ }` and `CSI 0 $ }` in the random streams, which check the blank screen after every run |
| 2 | Rows dropped around ED 2 when control characters sit inside the sequence (`ESC [ 2 LF LF J`): the rows the line feeds scrolled were dropped with the erased ones | the sequence without its final byte is fed and collected first, then the final byte with the erase | `controls_inside_an_erase_keep_their_rows` (output `l0`, `l1`, then the marker) |
| 3a | Clear markers did not follow the libraries' parameter rules | `VtScreen::PARSER` (`ParserDialect`, replacing round 4's `EIGHT_BIT_CONTROLS`): libghostty-vt reads exactly one parameter (`CSI 3;J` is ED 3, a trailing `;` adds none; `CSI 3;5J`, `CSI ;3J`, and `:` are no erase) and `CSI ? Ps J`; vte reads the first parameter (`CSI 3;5J` is ED 3) and no `?` | `erase_markers_follow_the_librarys_parameter_rules` (for ED 2 variants: a marker exactly when the screen was erased; ED 3 variants per dialect); unit tests of both dialects |
| 3b | DECCOLM's erase was not marked | the backends report it (`VtScreen::take_display_erased`) and return right after the sequence, so the marker lands before the rows of the text after it. libghostty-vt: recognised from the followed parameters (mode 3 while mode 40 allows it, in parameter order, also across writes); `alacritty_terminal`: its `ColumnMode` handler (it clears without resizing) | `deccolm_erase_is_marked`; unit tests; the property test found the first, byte-based version missing a DECCOLM split across writes |
| 4 | Replay the Linux case under Valgrind memcheck with the fresh render state off | `cargo xtask vt --memcheck "<filters>"`; a test-only switch (`CONSOLE_VT_TEST_ROUND4_RESIZE`) restores round 4's resize behaviour | see below |
| 5 | Decisions | see "Spec points" 4 and "Limits" | — |

MEMCHECK_RESULT

## Spec points (lead decisions, 2026-11-15)

1. §5.3: rows ED 2 erases are not output; `Cleared` is recorded ("affects only the run's
   screen"). Confirmed.
2. §12.2: XTGETTCAP and colour replies stay dropped. Answering OSC 10/11/4 with Console's theme
   defaults needs a host-protocol change and is a later work package.
3. §5.7 asks for "a way to obtain rows as they leave the screen": neither library has one; both
   backends read and empty the library's scrollback.
4. §5.3, the pen (lead decision, round 5): it persists across runs, as the spec says. A run that
   ends with a background colour set leaves the cells the clear erases in that colour; such
   coloured blank cells are accepted, and they count as blank in the check after a run.

## Limits of this spike

- macOS not built or run. Linux x86_64: library cross-built and compile-checked, not run.
- Linux profile in instructions (callgrind), not time: `perf` is not available to the builder's
  user.
- §13.5 gap, diagnostics only: `--profile-sgr` and `--memcheck` fetch Valgrind (and `libc6-dbg`)
  from the builder's apt sources at whatever version they hold; these packages are not pinned or
  checked against a SHA-256. No build or test result depends on them.
- vttest and esctest not run (they need a PTY harness).
- Throughput and update costs were taken while other agents built on the machine; no release
  build (not allowed); pairs show the run-to-run spread.
- Hyperlinks (OSC 8): both libraries expose a per-cell URI; `OutputLine` does not carry them yet.
- Kitty graphics and kitty keyboard encoding: not exercised beyond the flag stack and the APC
  memory test.
- Not marked as `Cleared`: the erase DECCOLM performs, ED 22 (its rows are output as lines, as
  if scrolled), and selective erase (`CSI ? 2 J`, `CSI ? 3 J`; rows waiting are still read
  before them). The rows of one harvest batch (up to 1,024) can come on top of the 2 MiB pending
  bound; the test stays within the host's 8 MB.

## Proposed decision

**Use libghostty-vt 1.0.1 behind `console-terminal`, through Console's own binding, built by
`cargo xtask vt`; remove `alacritty_terminal` once the lead confirms after Linux.**

Why: it meets §5.7's grapheme-clustering requirement; more of the suite passes (69 vs 66, on
Windows and Linux arm64) with
no library defect found; memory per instance is an order of magnitude lower; its parser is about
9× faster and its dirty rows make live-screen updates cheap; the build is one pinned, verified,
offline step, and the licence gate passes. With the bulk read its plain-text output path is
about 2.8× faster than `alacritty_terminal`'s in the same runs, and its styled-text path is on
par (1.1× on the desktop; 0.92–1.0× on EC2 with round 4's parser follow).

Open before M1 relies on it: SGR-heavy output is below M-08 on the EC2 machines (38–46 MiB/s
for the emulator stage alone), as it is for `alacritty_terminal` (40–47 MiB/s); the library is a
third of that cost, Console's parser follow and row conversion about half (see "Linux and EC2"),
so the fix is in Console's code whichever library is chosen; macOS; a Zig toolchain and a 3.5-minute library build per target and
machine (CI needs the Zig pin or a prebuilt library via `CONSOLE_VT_LIB_DIR`); `unsafe` blocks in
one module (38 in production code, each with its SAFETY comment), reviewed once
(APPROVE_WITH_FOLLOWUPS, follow-ups done in round 4).

If Linux shows a blocker, the fallback stays `alacritty_terminal` (D-03), which still builds and
passes 66 of 70 behind the same adapter.

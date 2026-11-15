# Spike V — the emulator library (spec §19.2, D-03)

Date: 2026-11-15 · WP M0-05 · Spec: §5 (all), §7.4, §10.3, §12.2, §13.5, §14.2, §14.3, §15.1.
Machine: Windows 10 Home 22H2 (19045), 12 cores, 16 GB, MSVC host, Rust 1.97.1. Other agents
were building on the same machine throughout: **every timing below is indicative only**.
Linux arm64 and x86_64: **pending** (`cargo xtask remote` not announced yet). macOS: the Zig
build is pending; the default build compiles for `aarch64-apple-darwin`.

Lead decision (2026-11-15): libghostty-vt accepted provisionally, on two conditions: (a) the
output path stops being the M-08 bottleneck, (b) the suite passes on Linux through EC2.
Round 2 (bulk read) met (a) for plain text; round 3 built the three styled-path steps the lead
asked for (end of "Throughput"). (b) pending.

## Result

Both libraries run behind one adapter API (`console_terminal::Emulator`) and one conformance
suite of 59 cases on Windows MSVC.

| | `alacritty_terminal` 0.26.0 | libghostty-vt 1.0.1 (Console's own binding) |
|---|---|---|
| Conformance (59 cases, same suite) | **55** | **58** |
| Grapheme clustering (§5.7 requirement) | no: a ZWJ family emoji takes 6 cells | yes: 2 cells |
| Idle 80×24 instance: process resident / commit | +101 KiB / 2,143 KiB Rust heap | +17 KiB / 1,552 KiB reserved, 0.3 KiB Rust heap |
| After a 48-line command, 80×24: process resident | +2,033 KiB | +171–172 KiB |
| Parser and screen alone (plain text, alternate screen) | 75–111 MiB/s | 756–961 MiB/s |
| Whole emulator stage, plain text 80×24 (optimized package, round 3) | 45–46 MiB/s | 126–129 MiB/s |
| Whole emulator stage, SGR-heavy text (optimized package, round 3) | 50–54 MiB/s | 58–59 MiB/s |
| `cargo deny check licenses` | ok | ok (`--all-features`) |
| Extra toolchain | none | Zig 0.17.1 (399 MB), one 213 s library build per target |

**Proposed decision: libghostty-vt**, through Console's own binding. Details, the remaining
output-path cost, and follow-ups below.

## What was built

| Part | Where | What it does |
|---|---|---|
| Pin | `crates/console-terminal/vt_pin.rs` | Versions, URLs, SHA-256 of Zig 0.17.1 (six hosts) and the libghostty-vt 1.0.1 source and deps tarballs; cache layout; the stamp text. Read by xtask and by `build.rs` |
| `cargo xtask vt` | `xtask/src/vt.rs` | Downloads into `%LOCALAPPDATA%\console-dev\vt` (`$XDG_CACHE_HOME`/`$HOME/.cache` elsewhere), verifies SHA-256 before extracting, runs `zig build -Demit-lib-vt -Doptimize=ReleaseFast --system <deps>` (Zig fetches nothing), installs `lib/`, `include/`, and a stamp. `--target`, `--print-dir`, `--zig-only` |
| Bootstrap | `xtask/src/bootstrap.rs` | Item `zig 0.17.1 (libghostty-vt)`: present, or downloaded and verified |
| Link step | `crates/console-terminal/build.rs` | Feature `ghostty` only: links the stamped library; never downloads. Missing library: fails with "Run `cargo xtask vt --target <t>` once" |
| Binding | `src/ghostty/ffi.rs` | Hand-written from the pinned headers: 29 functions and the structs. Tests check every struct size and field offset, every enum value, and the style-flag bits against the linked library's type manifest (`ghostty_type_json`) |
| Cell layout | `src/ghostty/layout.rs` | Reads the packed `GhosttyCell` layout from the manifest at run time and refuses one it does not understand; a test pins the 1.0.1 layout so a moved pin fails loudly |
| Backend | `src/ghostty/mod.rs` | `VtScreen` over the C ABI. Rows are read in bulk: one render-state update captures the screen and, with an overscan request, the scrolled-off rows; each row is one array of packed cells decoded in Rust. Only styles and multi-codepoint clusters need extra calls; a style is read once per page and id within one update (the page is a grid reference's `node`, looked up only on a cache miss), and a row's fields come from one `ghostty_render_state_row_get_multi` call. Scrollback is read in batches within one `feed` call and always before a sequence that can change it. XTVERSION answers `Console 0.1.0` |
| Adapter | `src/emulator.rs` | `Emulator<S>`: feed in order (in slices of up to 64 KiB, split only around ED 2/ED 3); output as logical lines with style runs; `Cleared` markers for ED 2/ED 3 on the primary screen; `finish_run` (screen rows out, screen cleared, modes kept); screen updates with changed rows, held during DEC 2026; bounded feeding and line length |
| Reply filter | `src/replies.rs` | Allow-list of reply shapes (CPR, DSR, DA1/2/3, DECRQM, kitty flags, numeric size reports, XTVERSION). Drops every OSC reply, DECRQSS, XTGETTCAP, ENQ answerback |
| Suite | `src/conformance.rs` | 59 cases through the adapter, run for both libraries; property tests |
| Measurements | `examples/vt_bench.rs` | Memory, throughput, screen-update cost through the adapter, plus one diagnostic (the backend alone) |

The pre-existing `VtScreen` API, which `console-blocks`, `console-mux`, and `consoled` use, is
unchanged; the adapter is additive.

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

Same 59 cases for both libraries, all through `Emulator`. A library lists the cases it is known
to fail; the tests assert exactly those fail.

| Failing case | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| `emoji_zwj_width` | FAIL: no grapheme clustering, ZWJ family = 6 cells | pass |
| `origin_mode_cursor_report` | FAIL: CPR absolute in origin mode | pass |
| `reflow_keeps_rows_on_screen` | FAIL: narrowing scrolls rows off although blank rows are free | pass |
| `replies_that_are_answered` | FAIL: XTVERSION not implemented | pass |
| `mouse_modes` | pass | FAIL: resetting 1003 leaves 1002 on (xterm: off) |
| **Total** | **55 of 59** | **58 of 59** |

New or changed against the earlier suite (M0-03, spec v1.2): output as logical lines
(`output_lines_in_order`, `wrapped_line_leaves_as_one_line`, `long_lines_are_output_in_parts`,
`no_line_lost_in_100k_lines`); §5.3 clears (`erase_display_during_run`,
`clear_scrollback_during_run`); run end (`finish_run_outputs_the_screen`,
`finish_run_clears_and_keeps_modes`); live screen (`screen_updates_carry_changed_rows`,
`synchronized_update_holds_screen`); allowed replies (`replies_that_are_answered`). The three
no-echo cases that libghostty-vt failed in M0-03 (DECRQSS, colour query after a set, XTGETTCAP)
now pass for both through the reply filter.

Property tests (300 random VT streams each unless noted): any split gives the same screen,
output, and replies (both libraries); marker-scanner transparency (600, alacritty);
libghostty-vt incremental row conversion equals a full re-read; the bulk decoding equals
`ghostty_cell_get` field by field for every visible cell; scrollback rows read in bulk equal the
same rows read cell by cell, and so do the visible rows. Further libghostty-vt tests: styled
output whose scrollback spans two or more pages in one update reads the same in bulk (styles
cached across rows) as cell by cell; a 10,000-row reflow (beyond the overscan
limit) keeps every row in order; rows waiting in the library survive RIS, ED 2, ED 3, and screen
switches within one feed call; XTVERSION. `windows nextest -p console-terminal --features
ghostty`: 193 passed, 0 failed. The direct dependents (`console-blocks`, `console-mux`,
`consoled`), which use the unchanged `VtScreen` API: clippy clean, 588 tests passed (one earlier
run had one failure, `console-mux` `concurrent_clients_are_written_whole_and_in_sequence_order`;
it passed four times alone and in the full rerun; it uses none of the code changed here).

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

The bulk read costs memory: with per-cell reads the libghostty-vt instance was +33.7 KiB after
48 lines and +134.5 KiB after 100 lines at 200×50; the render state's row copies raise that to
the figures above. Process resident: Windows working set from `tasklist`.

### Throughput (spec M-08 needs ≥ 50 MB/s through the whole pipeline)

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
| Styles cached across rows of a page; one call per row; scratch reused (round 3) | 126.3, 127.7 | 57.9, 57.7 | 171–172 KiB |

Because the machine's load moved between those runs, round 3 was also measured as an
interleaved A/B in one session (round-2 code, round-3 code, round-2, round-3; only
`src/ghostty/` differs):

| Code | Plain | SGR-heavy | TUI | `alacritty_terminal` plain in the same run |
|---|---|---|---|---|
| Round 2 (0028fba) | 118.9, 130.0 | 53.8, 58.5 | 219.7, 233.6 | 42.3, 44.2 |
| Round 3 (9659cac) | 128.7, 127.6 | 57.9, 59.0 | 235.7, 227.9 | 45.6, 46.2 |

The three styled-path steps change the numbers by a few percent at most, inside the spread of
the runs. Most of the standalone round-2 → round-3 gain was the quieter machine. In the dev
profile the cross-row cache costs slightly more than it saves for SGR-heavy text (15.7/15.8 →
15.0/14.9). The later failure-path change (d7c55e6) touches only the error path.

Where the time goes, from a timed run of the bulk path before the fast paths (plain text,
637 ms in all): the library's render-state updates 17 ms, `vt_write` 56 ms, Console's row
conversion 499 ms. The fast paths cut the conversion. After round 3 a row costs three calls
(next row, one multi-field read, the wrap flag) plus its two output allocations; styled text adds
a page lookup and a style read only on a cache miss. The A/B shows that the per-row calls and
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
  custom-allocator hook; an XTVERSION callback; kitty graphics (not tested here).
- It does not hand out rows as they scroll off (neither library does) and does not report ED 2
  or ED 3; the adapter recognizes those two sequences itself (`EraseScanner`).
- It answers DECRQSS and reports colours the program set; the reply filter drops both.
- Grapheme clustering (mode 2027) is off by default; Console makes it the reset default.
- Style ids are page-local. The render-state row id contains the page internally, but the
  header declares its contents opaque, so Console identifies a row's page by the `node` of a
  grid reference (documented as "the internal storage page that holds the cell"), compared for
  equality only and only within one update.
- The handle is a raw pointer, so the backend is not `Send`; the headers describe use from
  another thread under a lock, so `Send` could be asserted after review.
- No defect found by this suite, the property tests, or the bounded-memory test.

`alacritty_terminal` 0.26.0: unchanged from M0-03 (six upstream defects worked around in the
adapter, no grapheme clustering, about 2 MiB of commit per instance and 2 MiB resident after
scrolling). It moves the erased screen into its scrollback on ED 2 (the adapter drops those
rows, §5.3), and it has no XTVERSION. Its row conversion did not get the fast paths above.

## Spec points (lead decisions, 2026-11-15)

1. §5.3: rows ED 2 erases are not output; `Cleared` is recorded ("affects only the run's
   screen"). Confirmed.
2. §12.2: XTGETTCAP and colour replies stay dropped. Answering OSC 10/11/4 with Console's theme
   defaults needs a host-protocol change and is a later work package.
3. §5.7 asks for "a way to obtain rows as they leave the screen": neither library has one; both
   backends read and empty the library's scrollback.

## Limits of this spike

- Windows only. Linux arm64/x86_64 (EC2) pending; macOS Zig build pending.
- vttest and esctest not run (they need a PTY harness).
- Throughput and update costs were taken while other agents built on the machine; no release
  build (not allowed); pairs show the run-to-run spread.
- Hyperlinks (OSC 8): both libraries expose a per-cell URI; `OutputLine` does not carry them yet.
- Kitty graphics and kitty keyboard encoding: not exercised beyond the flag stack.

## Proposed decision

**Use libghostty-vt 1.0.1 behind `console-terminal`, through Console's own binding, built by
`cargo xtask vt`; remove `alacritty_terminal` once the lead confirms after Linux.**

Why: it meets §5.7's grapheme-clustering requirement; more of the suite passes (58 vs 55) with
no library defect found; memory per instance is an order of magnitude lower; its parser is about
9× faster and its dirty rows make live-screen updates cheap; the build is one pinned, verified,
offline step, and the licence gate passes. With the bulk read its plain-text output path is
about 2.8× faster than `alacritty_terminal`'s in the same runs, and its styled-text path is on
par (1.1×).

Open before M1 relies on it: styled output just above M-08 (58–59 MiB/s, condition (a) above);
Linux evidence (condition (b)); a Zig toolchain and a 3.5-minute library build per target and
machine (CI needs the Zig pin or a prebuilt library via `CONSOLE_VT_LIB_DIR`); `unsafe` blocks in
one module (38 in production code, each with its SAFETY comment), under independent review.

If Linux shows a blocker, the fallback stays `alacritty_terminal` (D-03), which still builds and
passes 55 of 59 behind the same adapter.

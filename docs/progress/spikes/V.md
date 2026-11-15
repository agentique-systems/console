# Spike V — the emulator library (spec §19.2, D-03)

Date: 2026-11-15 · WP M0-05 · Spec: §5 (all), §7.4, §10.3, §12.2, §13.5, §14.2, §14.3, §15.1.
Machine: Windows 10 Home 22H2 (19045), 12 cores, 16 GB, MSVC host, Rust 1.97.1. Other agents
were building on the same machine throughout: **every timing below is indicative only**.
Linux arm64 and x86_64: **pending** (`cargo xtask remote` not announced yet). macOS: the Zig
build is pending; the default build compiles for `aarch64-apple-darwin`.

## Result

Both libraries run behind one adapter API (`console_terminal::Emulator`) and one conformance
suite of 59 cases on Windows MSVC.

| | `alacritty_terminal` 0.26.0 | libghostty-vt 1.0.1 (Console's own binding) |
|---|---|---|
| Conformance (59 cases, same suite) | **55** | **58** |
| Grapheme clustering (§5.7 requirement) | no: a ZWJ family emoji takes 6 cells | yes: 2 cells |
| Idle 80×24 instance: process resident / commit | +101 KiB / 2,143 KiB Rust heap | +17 KiB / 1,552 KiB reserved, 0.3 KiB Rust heap |
| After a 48-line command, 80×24: process resident | +2,033 KiB | +34 KiB |
| Parser and screen alone (plain text, alternate screen) | 94–108 MiB/s | 916–936 MiB/s |
| Whole output path, plain text 80×24 | 34–42 MiB/s | 23 MiB/s |
| `cargo deny check licenses` | ok | ok (`--all-features`) |
| Extra toolchain | none | Zig 0.17.1 (399 MB), one 213 s library build per target |

**Proposed decision: libghostty-vt**, through Console's own binding, with the follow-ups listed
at the end. Details and reasons below.

## What was built

| Part | Where | What it does |
|---|---|---|
| Pin | `crates/console-terminal/vt_pin.rs` | Versions, URLs, SHA-256 of Zig 0.17.1 (six hosts) and the libghostty-vt 1.0.1 source and deps tarballs; cache layout; the stamp text. Read by xtask and by `build.rs` |
| `cargo xtask vt` | `xtask/src/vt.rs` | Downloads into `%LOCALAPPDATA%\console-dev\vt` (`$XDG_CACHE_HOME`/`$HOME/.cache` elsewhere), verifies SHA-256 before extracting, runs `zig build -Demit-lib-vt -Doptimize=ReleaseFast --system <deps>` (Zig fetches nothing), installs `lib/`, `include/`, and a stamp. `--target`, `--print-dir`, `--zig-only` |
| Bootstrap | `xtask/src/bootstrap.rs` | Item `zig 0.17.1 (libghostty-vt)`: present, or downloaded and verified |
| Link step | `crates/console-terminal/build.rs` | Feature `ghostty` only: links the stamped library; never downloads. Missing library: fails with "Run `cargo xtask vt --target <t>` once" |
| Binding | `src/ghostty/ffi.rs` (403 lines) | Hand-written from the pinned headers: 28 functions, the structs with layout tests. The third-party `ghostty-vt` crate is no longer used |
| Backend | `src/ghostty/mod.rs` | `VtScreen` over the C ABI: replies through the write-PTY callback, scrollback rows read through grid references, visible rows through the render state (only rows the library marks dirty are converted), library memory report |
| Adapter | `src/emulator.rs` | `Emulator<S>`: feed in order; output as logical lines with style runs; `Cleared` markers for ED 2/ED 3 on the primary screen; `finish_run` (screen rows out, screen cleared, modes kept); screen updates with changed rows, held during DEC 2026; bounded feeding and line length |
| Reply filter | `src/replies.rs` | Allow-list of reply shapes (CPR, DSR, DA1/2/3, DECRQM, kitty flags, numeric size reports, XTVERSION). Drops every OSC reply, DECRQSS, XTGETTCAP, ENQ answerback |
| Suite | `src/conformance.rs` | 59 cases through the adapter, run for both libraries; property tests |
| Measurements | `examples/vt_bench.rs` | Memory, throughput, screen-update cost through the adapter |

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

Property tests: random VT streams, 300 per library, any split gives the same screen, output,
and replies; marker-scanner transparency, 600 streams (alacritty); libghostty-vt incremental row
conversion equals a full re-read, 300 streams. `windows nextest -p console-terminal --features
ghostty`: 181 passed, 0 failed. The direct dependents (`console-blocks`, `console-mux`,
`consoled`), which use the unchanged `VtScreen` API: clippy clean, 588 tests passed.

### Probes (differences without a wrong answer)

| Probe | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| DA1 / DA2 | `CSI ? 6 c` / `CSI > 0;2600;1 c` | `CSI ? 62;22 c` / `CSI > 1;0;0 c` |
| XTVERSION | none | `DCS > \| libghostty ST` (a callback can make it "Console") |
| DECRQM 2027 | 0 (not recognised) | 1 (set: Console turns it on, the library's default is off) |
| `CSI 18 t` | answered | not answered (no size callback set) |
| Library reply to DECRQSS SGR, before the filter | none | `DCS 1 $ r 0;1 m ST` |
| Library reply to OSC 4 query after a set, before the filter | none | the colour that was set |
| Rows the library moves to its scrollback on ED 2 | 4 (adapter drops them) | 0 |
| Cells: U+2764 U+FE0F / flag / U+00AD | 1 / 2 / 0 | 2 / 2 / 1 |

## Measurements

`vt_bench` through `Emulator`, 200 instances per size, inputs fed in 64 KiB writes.

### Memory per instance (spec §10.3)

| | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| Create, 80×24 / 200×50 | 41 / 163 µs | 10.6 / 8.5 µs |
| Idle 80×24: Rust heap / process resident | 2,142.6 KiB / +101 KiB | 0.3 KiB / +16.9 KiB |
| Idle 200×50: Rust heap / process resident | 2,523.7 KiB / +491 KiB | 0.3 KiB / +11.8 KiB |
| After 48 lines (80×24): Rust heap / resident | 4,048.8 KiB / +2,033 KiB | 0.3 KiB / +33.7 KiB |
| After 100 lines (200×50): Rust heap / resident | 7,242.4 KiB / +5,341 KiB | 0.3 KiB / +134.5 KiB |
| Library's own report (pages, both screens) | — | 1,552 KiB reserved, 388 KiB "resident" (counts whole pages) |
| Flat under sustained output | yes (`tests/bounded.rs`) | yes: pages unchanged after 50,000 more lines (new test) |

Process resident: Windows working set from `tasklist`. The Rust heap covers everything
`alacritty_terminal` allocates (2 MiB of it is the parser's synchronized-update buffer) and
nothing libghostty-vt allocates.

### Throughput (spec M-08 needs ≥ 50 MB/s through the whole pipeline)

| Input | Profile | `alacritty_terminal` | libghostty-vt |
|---|---|---|---|
| Plain text, 80×24, output taken | dev (workspace default) | 4.9 MiB/s | 5.2 MiB/s |
| SGR-heavy lines | dev | 5.3 MiB/s | 6.4 MiB/s |
| Cursor-addressed TUI frames, 120×40, alternate screen | dev | 11.1 MiB/s | 76.6 MiB/s |
| Plain text, 80×24, output taken | optimized package | 34.0–42.2 MiB/s | 23.4 MiB/s |
| SGR-heavy lines | optimized package | 41.1–42.2 MiB/s | 27.0–29.6 MiB/s |
| TUI frames | optimized package | 74.8–80.8 MiB/s | 175.5–177.6 MiB/s |
| Plain text on the alternate screen (parser and screen only) | optimized package | 94.4–107.9 MiB/s | 915.7–935.5 MiB/s |

"dev": the workspace dev profile (`console-terminal` at opt-level 0, which is where
`alacritty_terminal`'s generic parser is compiled). "optimized package": the same dev build with
`--config profile.dev.package.console-terminal.opt-level=3` (debug assertions and overflow checks
off for that package) and `--config 'profile.dev.package."*".opt-level=3'`; not `--release`.
libghostty-vt itself is always Zig `ReleaseFast`. Ranges are two runs.

Reading: libghostty-vt's parser is about 9× faster, but Console's binding reads every scrolled-off
cell through three FFI calls (about 22 ns per cell here), which caps its output path at about
23 MiB/s; `alacritty_terminal` reads its grid directly. Two attempts did not move it: erasing the
library's scrollback less often (22.8 MiB/s) and one `ghostty_cell_get_multi` call instead of
four `ghostty_cell_get` (23.4 MiB/s). The C API has a bulk path for exactly this
(`GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW`, decoded with the bit layout from
`ghostty_type_json`); it is not built. Neither library reached 50 MiB/s for plain text in this
build on this machine.

### Live screen updates (spec §7.4 kind 3), optimized package

| | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| 80×24: full / one changed row | 30–32 µs / 21–23 µs | 69–77 µs / 9.6–10.5 µs |
| 200×50: full / one changed row | 119–123 µs / 104–139 µs | 319–393 µs / 24 µs |

libghostty-vt's render state reports changed rows, so an update converts only those; the
`alacritty_terminal` backend reads every row (its damage tracking is not used).

### Build cost

| | `alacritty_terminal` | libghostty-vt |
|---|---|---|
| Rust crates in the graph (`cargo tree -e normal`, all targets) | 55 | 7 (thiserror, memchr, proc-macro helpers) |
| Clean Rust build of `console-terminal` + example, fresh target dir | 48.3 s, 157 MiB | 16.1 s, 110 MiB (links the 13.2 MB static library) |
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
  Rust side: thiserror, memchr (MIT/Apache-2.0, Unlicense OR MIT).
- `cargo deny --all-features check licenses`: **licenses ok** (the M0-03 failure came from the
  third-party binding's downloader, `ureq` → `webpki-roots`, which is gone).

## Findings

libghostty-vt 1.0.1 through its C ABI:

- The C ABI is complete for Console's needs and documented in the headers: replies by callback;
  title reports, clipboard read, ENQ, size reports, and checksum reports are off by default;
  a resize option that never pulls output back; per-row dirty flags; memory introspection;
  a custom-allocator hook; tracked grid references; kitty graphics (not tested here).
- It does not hand out rows as they scroll off (neither library does) and does not report ED 2
  or ED 3; the adapter recognizes those two sequences itself (`EraseScanner`, 40 lines).
- It answers DECRQSS and reports colours the program set; the reply filter drops both.
- Grapheme clustering (mode 2027) is off by default; Console makes it the reset default.
- The handle is a raw pointer, so the backend is not `Send`; the headers describe use from
  another thread under a lock, so `Send` could be asserted after review.
- No defect found by this suite, the property tests, or the bounded-memory test.

`alacritty_terminal` 0.26.0: unchanged from M0-03 (six upstream defects worked around in the
adapter, no grapheme clustering, about 2 MiB of commit per instance and 2 MiB resident after
scrolling). New here: it moves the erased screen into its scrollback on ED 2 (the adapter drops
those rows, §5.3), and it has no XTVERSION.

## Spec points to confirm

1. §5.3 does not say whether the rows ED 2 erases are output. The adapter does not output them
   ("affects only the run's screen") and records `Cleared`; `alacritty_terminal` alone would
   output them.
2. §12.2: XTGETTCAP is not named; its replies echo the names the program sent, so the filter
   drops them. Colour queries are dropped even for colours the program did not set, because the
   session host does not know the theme; programs that detect a dark or light background get no
   answer.
3. §5.7 asks for "a way to obtain rows as they leave the screen": neither library has one; both
   backends read and empty the library's scrollback after every piece of input.

## Limits of this spike

- Windows only. Linux arm64/x86_64 (EC2) pending; macOS Zig build pending.
- vttest and esctest not run (they need a PTY harness).
- Throughput and update costs were taken while other agents built on the machine; no release
  build (not allowed); ranges show the run-to-run spread.
- Hyperlinks (OSC 8): both libraries expose a per-cell URI; `OutputLine` does not carry them yet.
- Kitty graphics and kitty keyboard encoding: not exercised beyond the flag stack.

## Proposed decision

**Use libghostty-vt 1.0.1 behind `console-terminal`, through Console's own binding, built by
`cargo xtask vt`; remove `alacritty_terminal` in a follow-up once the lead confirms.**

Why:

1. It meets §5.7's grapheme-clustering requirement; `alacritty_terminal` does not, and adding it
   in the adapter would be Console writing emulator logic (COMMON priority 4).
2. More of the suite passes (58 vs 55), with no library defect found; `alacritty_terminal`
   needs six workarounds.
3. Per-instance memory is one to two orders of magnitude lower (34 KiB vs 2 MiB resident after a
   short command), which matters for one session host per kernel session (§6.3, §10.3).
4. Its parser is about 9× faster, and its dirty rows make small live-screen updates cheap.
5. The build is now one pinned, verified, offline `cargo xtask vt` step, and the licence gate
   passes.

What it costs and what must follow before M1 relies on it:

- The output path is bound by per-cell FFI (23 MiB/s here): build the bulk row read
  (`ROW_DATA_CELLS_RAW` with the `ghostty_type_json` layout) and measure M-08 again.
- A Zig toolchain (399 MB) and a 3.5-minute library build per target and machine; CI needs the
  Zig pin (`cargo xtask bootstrap`) or a prebuilt library via `CONSOLE_VT_LIB_DIR`.
- About 25 `unsafe` blocks in one module, each documented; the binding must follow the C ABI when
  the pin moves (the headers are versioned with the library).
- Linux (and later macOS) evidence: run the same suite and `vt_bench` through `cargo xtask
  remote`, then confirm.

If Linux shows a blocker in the Zig build or the library, the fallback stays `alacritty_terminal`
(D-03), which still builds and passes 55 of 59 behind the same adapter.

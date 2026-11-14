# ADR-011: VT library — `alacritty_terminal` behind the `console-terminal` adapter, libghostty-vt as the tracked alternative

Status: Proposed (2026-11-14) · Spec: §5.1, §5.3, §5.5, §5.6, §5.7, §12.1 "VT state", §13.2, §14.2, §19, §20 question 1

## Context

Spec §12.1 asks to compare libghostty-vt, `alacritty_terminal`, and `vte` plus custom state
against: compatibility pass rate, many lightweight instances (one per active region), reflow
quality, kitty keyboard and graphics, licence, build complexity, and building from the same
command on Windows MSVC, Linux, macOS, and musl.

Spike M0-03 built both libraries behind one trait and ran one conformance suite on both, on
Windows. Evidence and numbers: `docs/progress/spikes/M0-03-vt.md`. In short:

| | `alacritty_terminal` 0.26.0 | libghostty-vt 1.0.1 (`ghostty-vt` 0.9.0) |
|---|---|---|
| Conformance cases passed behind the adapter | 44 of 47 | 45 of 47 |
| Defects found in the library | 6, plus 5 missing limits; all worked around and pinned by tests | none found |
| Grapheme clusters, kitty graphics | no, no | yes, yes |
| 1,000 idle 80×24 screens | 2,104 MiB committed, 98 MiB resident | 1,528 MiB committed, 16 MiB resident |
| Build | pure Rust, +34 crates, 8 s | Zig 0.17 + downloads, +61 crates (50 build-time), 6 min 20 s |
| Windows MSVC, one command | yes | yes, with Zig installed |
| Thread model | `Send` | handle is `!Send + !Sync` |
| Rust API | first-party crate | third-party binding, first published 2026-11-14, "macOS is the only supported runtime" |

Neither library reports OSC 133, OSC 7, OSC 7711, or APC at its byte position, and neither
hands out rows as they scroll off. Console needs its own code for both whatever is chosen.

## Decision

1. **Console builds on `alacritty_terminal` 0.26 (with `vte` 0.15) for M1–M3**, never
   directly: only `console-terminal` depends on it, and no library type appears in that
   crate's public API. The version is pinned exactly (`=0.26.0`); an upgrade is a reviewed
   change (see Consequences).
2. **The adapter is the contract.** `console_terminal::VtScreen` (one screen per active block
   region and one alt-screen context per session) and `console_terminal::MarkerScanner` are
   what the rest of Console uses. `DefaultScreen` names the chosen backend.
3. **The conformance suite is the acceptance test of any backend.** A backend states the
   cases it fails with the reason; a case may only be added to that list with a note in this
   ADR's successor or in the spike report.
4. **libghostty-vt stays buildable** behind the cargo feature `ghostty` (off by default), and
   its backend keeps passing the suite on a machine that has Zig. It is not part of the
   default build, the release, or the required developer setup.
5. **The choice is made again before M4** (rich content: kitty graphics, grapheme clusters),
   or earlier when one of these happens:
   - the M1 compatibility matrix (§14.2) fails on something `alacritty_terminal` cannot do and
     the adapter cannot reasonably add (grapheme clustering is the known candidate);
   - a first-party Rust crate for libghostty-vt appears, or the existing binding declares
     Windows and Linux supported runtimes;
   - an `alacritty_terminal` defect of the kind found here (lost character, panic) reaches a
     user through a path the adapter does not cover.
6. **The daemon must not require `VtScreen: Send`.** A session's scanner and screens stay on
   one parsing thread at a time (spec §6.4 already puts parsing on worker threads). This keeps
   the switch to libghostty-vt a change inside `console-terminal`.

## Why `alacritty_terminal` now

- **Build (the §12.1 criterion that is a hard requirement).** It builds with `cargo` alone on
  every target, including the cross checks for Linux and macOS from this Windows machine.
  libghostty-vt needs Zig 0.17.x and, on the first build, tarballs from the network; that is
  allowed by spec §11.4 through the bootstrap command, but it adds a toolchain, a mirror or
  vendoring step for reproducible builds, 6 minutes, and about 1.2 GB per target directory to
  every clean build on three platforms.
- **Supply chain.** The only Rust binding that tracks the 1.0 C ABI was published on the day
  of the spike by a third party and disclaims Windows and Linux as runtimes. Console would in
  effect own that binding.
- **Fit.** Console's central operation is taking rows out of the active screen as they scroll
  off. `alacritty_terminal` exposes its grid and scrollback directly and passes every parser
  action through a trait that the adapter can intercept. libghostty-vt offers neither; the
  spike drains its scrollback by setting the byte limit to zero and back, reads rows cell by
  cell through FFI, and cannot see ED 3.
- **Risk already paid.** The defects found in `alacritty_terminal` are fixed in the adapter and
  pinned by tests. The suite and a property test over random VT streams guard the result.

## Rejected (for now)

- **libghostty-vt as the default.** It is the better emulator and the lighter instance, and
  the spike found no defect in it. It is rejected today for the build, binding, and API-fit
  reasons above, not for quality. Decision point 5 keeps it one feature flag away.
- **`vte` plus custom state.** Console would own the whole grid, reflow, and every case of the
  suite. `alacritty_terminal` is exactly that code, already written and used by Alacritty and
  Zed. The spike did not build this option.
- **`vt100` 0.18.1.** Not evaluated: its capabilities were not verified, and the brief limited
  the comparison to the two candidates above.
- **Using `alacritty_terminal` without the adapter's corrections.** It loses a character on
  split UTF-8 input, panics on 4,097 keyboard-mode pushes, and has no limit on OSC strings or
  zero-width characters (spec §5.3 and §5.6 forbid all three).
- **Forking `alacritty_terminal`** (as Zed does). Not needed: every correction fits in the
  adapter.

## Consequences

Console builds and owns, in `console-terminal`:

- the marker scanner (OSC 133, OSC 7, OSC 7711, APC; 4 KiB limit; position-exact);
- harvesting of scrolled rows, with soft-wrap flags and styles, as immutable history;
- reply collection with the no-echo rule of spec §13.2 (title reports, clipboard reads, and
  colour queries are not answered);
- the DEC 2026 state for the daemon's 150 ms hold (the library's own input buffering is off);
- limits the library lacks: OSC strings 1 MiB, titles 1,024 characters, hyperlinks 4,096
  bytes, 32 zero-width characters per cell, keyboard stack 4,095;
- corrections: whole-character feeding (UTF-8 carry), ED 1 on the second row, orphaned
  wide-character halves, kitty keyboard query, DECRQM 2026, DECSET 47/1047/1048/9.

Known gaps that remain with `alacritty_terminal` (each is a listed failing case or probe):

- no grapheme clustering: a ZWJ emoji sequence is as wide as its parts (§14.2 Unicode row);
- CPR in origin mode reports the absolute row;
- narrowing a screen scrolls rows into history although blank rows are free; logical lines
  are preserved, and clients reflow history themselves (spec §5.5 item 6);
- ED 2 moves the visible rows into the block's history instead of discarding them;
- no kitty graphics, DECRQSS, XTVERSION, or XTGETTCAP: Console adds what it needs at M4/M5;
- 2 MiB of commit per parser and about 2 MiB more per screen that has scrolled.

Process:

- An upgrade of `alacritty_terminal` or `vte` must compare `vte::ansi::Handler` with the
  adapter's proxy (a new trait method that the proxy does not forward is silently ignored) and
  must run the `upstream_*` tests: one that fails means a workaround can be removed.
- The defects are worth reporting upstream; that is not part of this work package.
- `alacritty_terminal` pulls PTY and event-loop crates that Console does not use (it has no
  feature to drop them). They cost build time only.
- CI needs no Zig. A job that runs the suite with `--features ghostty` is optional and can be
  added when a runner has Zig.

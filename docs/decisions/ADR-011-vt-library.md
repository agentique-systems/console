# ADR-011: VT library — `alacritty_terminal` behind the `console-terminal` adapter, libghostty-vt as the tracked alternative

Status: Accepted (2026-11-14; proposed by WP M0-03, reviewed CHANGES_REQUIRED → fixed, accepted by the lead) · Spec: §5.1, §5.3, §5.5, §5.6, §5.7, §12.1 "VT state", §13.2, §14.2, §19, §20 question 1

## Context

Spec §12.1 asks to compare libghostty-vt, `alacritty_terminal`, and `vte` plus custom state
against: compatibility pass rate, many lightweight instances (one per active region), reflow
quality, kitty keyboard and graphics, licence, build complexity, and building from the same
command on Windows MSVC, Linux, macOS, and musl.

Spike M0-03 built both libraries behind one trait and ran one conformance suite on both, on
Windows. Evidence and numbers: `docs/progress/spikes/M0-03-vt.md`. In short:

| | `alacritty_terminal` 0.26.0 | libghostty-vt 1.0.1 (`ghostty-vt` 0.9.0) |
|---|---|---|
| Conformance cases passed behind the adapter | 49 of 52 | 46 of 52 |
| Defects found in the library | 6, plus 5 missing limits; all worked around and pinned by tests | none found |
| Grapheme clusters | no | yes |
| Kitty graphics | no (untested) | offered by the binding (untested: the feature was off) |
| Answers to colour queries after a set, DECRQSS, XTGETTCAP (spec §13.2) | none | answered; the adapter would have to filter them |
| `cargo deny check licenses` | passes | **fails** with the `ghostty` feature: `webpki-roots` and `webpki-root-certs` (CDLA-Permissive-2.0) come in through `ureq`, a build dependency of `ghostty-vt-sys` |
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
   default build, the release, the licence gate, or the required developer setup.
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
7. **One screen per session at a time.** Only one region of a session is active at any
   moment (confirmed by the segmentation work package), and the alternate screen lives in
   the same `alacritty_terminal` instance as the primary one. A session therefore owns one
   `AlacrittyScreen`, and with it one parser, not one per block.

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
- **Licence gate.** With the `ghostty` feature `cargo deny check licenses` fails: the
  binding's build script downloads over HTTPS, and its `ureq` dependency brings
  `webpki-roots` and `webpki-root-certs`, which are CDLA-Permissive-2.0. They are build-time
  only and never reach the binary. The lead decided not to add that licence to the
  allow-list, so the `ghostty` feature cannot be part of a gated build as it is. Using
  libghostty-vt would need a binding without the downloader in its dependency graph:
  Console's own thin binding over the stable C ABI, with the library built by the bootstrap
  command.
- **Fit.** Console's central operation is taking rows out of the active screen as they scroll
  off. `alacritty_terminal` exposes its grid and scrollback directly and passes every parser
  action through a trait that the adapter can intercept. libghostty-vt offers neither; the
  spike drains its scrollback by setting the byte limit to zero and back, reads rows cell by
  cell through FFI, and cannot see ED 3.
- **Risk already paid.** The defects found in `alacritty_terminal` are fixed in the adapter and
  pinned by tests. The suite and a property test over random VT streams guard the result.

## musl

Spec §12.1 lists the musl targets because of the WSL session host. Neither backend was
compiled for musl: the target is not installed and the work package was not allowed to
install one.

- `alacritty_terminal`: expected to work. The cross check for `x86_64-unknown-linux-gnu`
  passed from Windows, where no C cross compiler exists, so no crate of its tree compiles C
  for Linux. To be confirmed by the first CI run that has a musl target.
- libghostty-vt: the binding documents `x86_64` and `aarch64` Linux musl as built from source
  with Zig. Untested.
- The requirement may not apply at all: in the spec §12 dependency diagram the WSL host
  depends on `console-domain`, `console-protocol`, `console-pty`, and `console-shell`, not on
  `console-terminal`. It relays PTY bytes; the daemon parses them. If that stays so, no VT
  library is ever built for musl.

## Memory per session

One `AlacrittyScreen` commits about 2.1 MiB when it is created: 2 MiB is the parser's buffer
for synchronized updates, which the adapter never uses (it stays untouched, so it is commit
charge and not resident memory), the rest is the two grids. Resident: about 0.1 MiB. The
first row that scrolls off makes the grid allocate a cache of 1,000 rows (1.9 MiB at 80
columns, resident).

By decision 7 this is a cost per session, not per block. What bounds idle sessions:

- An idle session sits at a prompt. Its screen has not scrolled if the session controller
  starts a fresh screen per block (spec §5.5 item 1), which also releases the 1.9 MiB cache
  of the block before. So an idle session holds about 2.1 MiB of commit and 0.1 MiB
  resident: 100 idle sessions are about 210 MiB of commit and 10 MiB resident.
- The total is bounded by the number of sessions; a session limit belongs to the
  multiplexer work package.
- If the commit charge matters on Windows, the 2 MiB can go away upstream (allocate the
  buffer on first use) without any change to the adapter.

## Rejected (for now)

- **libghostty-vt as the default.** It is the better emulator and the lighter instance, and
  the spike found no defect in it. It is rejected today for the build, licence-gate, binding,
  and API-fit reasons above, not for quality. It also answers queries that spec §13.2 wants
  unanswered (a colour query after the program set the colour, DECRQSS, XTGETTCAP); the
  adapter would have to filter its replies. Decision point 5 keeps it one feature flag away.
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

- the marker scanner (OSC 133, OSC 7, OSC 7711, APC; 4 KiB limit; position-exact), which
  puts one `CAN` into the VT stream where it removed a sequence, so that the bytes around
  the cut cannot join into a sequence that was never sent;
- harvesting of scrolled rows, with soft-wrap flags and styles, as immutable history;
- reply collection with the no-echo rule of spec §13.2 (title reports, clipboard reads, and
  colour queries are not answered);
- the DEC 2026 state for the daemon's 150 ms hold (the library's own input buffering is off);
- limits the library lacks: OSC strings 1 MiB, titles 1,024 characters, hyperlinks 4,096
  bytes, 32 zero-width characters per cell, keyboard stack 4,095;
- limits of the adapter itself: screens of at most 1000 by 500 cells, and a `feed` that
  returns the bytes it consumed and stops when 4,096 scrolled rows wait to be taken (the
  bounds are in the spike report);
- corrections: whole-character feeding (UTF-8 carry), ED 1 on the second row, orphaned
  wide-character halves, kitty keyboard query, DECRQM 2026, DECSET 47/1047/1048/9.

Known gaps that remain with `alacritty_terminal` (each is a listed failing case or probe):

- no grapheme clustering: a ZWJ emoji sequence is as wide as its parts (§14.2 Unicode row);
- CPR in origin mode reports the absolute row;
- narrowing a screen scrolls rows into history although blank rows are free; logical lines
  are preserved, and clients reflow history themselves (spec §5.5 item 6);
- ED 2 moves the visible rows into the block's history instead of discarding them;
- no kitty graphics, DECRQSS, XTVERSION, or XTGETTCAP: Console adds what it needs at M4/M5.
  Kitty graphics was tested for neither library, so the comparison says nothing about how
  well libghostty-vt's support works;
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

## Lead decision (2026-11-14)

Accepted as proposed: `alacritty_terminal` 0.26.0 (pinned exactly) behind the `console-terminal`
adapter for Milestones 1–3, with a re-decision before Milestone 4. The deciding points:

- **One build command on every platform (spec §12.1, §11.4).** It is pure Rust and passes the
  Linux and macOS cross checks. libghostty-vt needs Zig and network downloads at build time,
  its Rust binding was published the day of the spike, and its build dependencies fail the
  licence gate (`webpki-roots`, CDLA-Permissive-2.0), which the lead declined to allow-list.
- **No echo-back (spec §13.2).** With the adapter's reply policy, `alacritty_terminal` passes
  the three no-reply cases; libghostty-vt reports back a colour the program set and answers
  DECRQSS and XTGETTCAP.
- **Per-block history (spec §5.5 item 1).** `alacritty_terminal` lets the adapter harvest
  scrolled-off rows; libghostty-vt has no API for it and discards rows on ED 2.
- Conformance after the fix round: 49/52 against 46/52.

What this costs, and who pays it: no grapheme clustering in the library (the adapter and the
GUI share one width table from the workspace; clustering beyond that is a known gap), 2 MiB per
parser (one active screen per session, so per session), and six upstream defects worked around
in the adapter, each pinned by a test that fails when upstream fixes it. The `ghostty` backend
stays in the tree behind an off-by-default feature so the re-decision can be made with data.

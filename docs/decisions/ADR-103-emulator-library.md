# ADR-103: One emulator library, libghostty-vt, through Console's own binding, built by a pinned `cargo xtask` step

Status: Recorded 2026-11-18 (D-03, spec §19.1), from Spike V (M0-05, merged 65371cd; lead
decision "libghostty-vt" in `docs/progress/STATUS.md`). `alacritty_terminal` is **to be removed**
by a follow-up work package (not yet done).
Spec: §5.1–§5.3, §5.7, §7.4, §10.3, §12.2, §13.5, §14.2, §14.3, §15.1
Evidence: `docs/progress/spikes/V.md`
Replaces: ADR-011 (VT library: `alacritty_terminal` for M1–M3), deleted with this record.
Its defect list and measurements are superseded by V.md; the facts still true are kept below.
ADR-022 (one screen per session) was deleted with ADR-101; its edge cases are in the adapter's
`finish_run`.

## Context

Console confines emulation to one place: each session host runs exactly one emulator instance
(§5.1). The library must pass the conformance suite, cluster graphemes, give rows as they leave
the screen with soft-wrap flags and styles, allow control over query replies, build from the
project's one build command on Windows MSVC, Linux and macOS, and satisfy the licence allowlist
(§5.7). Spike V built both candidates behind one adapter (`console_terminal::Emulator`) and one
suite.

## Options

1. **Write an emulator; several backends; emulation in the daemon or GUI** (rejected in §19.1).
2. **`alacritty_terminal` 0.26.0**, pinned exactly (the §5.7 fallback; ADR-011's choice for M1–M3).
3. **libghostty-vt 1.0.1 through Console's own thin binding to its C ABI**, library built by a
   pinned `cargo xtask vt` step with no network access during `cargo build` (chosen).
4. A third-party Rust binding to libghostty-vt: ADR-011 found its build script's `ureq` →
   `webpki-roots` dependency fails the licence gate (CDLA-Permissive-2.0, not on the allowlist);
   that is why the binding is Console's own.

## Decision

Use **libghostty-vt 1.0.1** behind `console-terminal`, through Console's own binding
(`crates/console-terminal/src/ghostty/`: 29 hand-written functions and structs checked against
the library's own type manifest at test time, and the packed cell layout read from the manifest
at run time, refusing a layout it does not understand). The library is built by `cargo xtask vt`
from a pin (`crates/console-terminal/vt_pin.rs`: Zig 0.17.1 for six hosts and the libghostty-vt
source and dependency tarballs, with SHA-256 each, verified before extraction). `build.rs`
(feature `ghostty`) only links the stamped library and never downloads. `alacritty_terminal` is
removed from the build once the follow-up work package lands; until then it builds behind the
same adapter as the §5.7 fallback.

Adapter behaviour that the decision includes (V.md "What was built"):

- Bytes in order; rows leaving the screen come out as logical lines with style runs (a line
  longer than 16 KiB is split into segments; ADR-106); `Cleared` markers for ED 2 and ED 3 on the
  primary screen (§5.3 "cleared here"); `finish_run` returns the terminal to a blank, homed
  primary screen with modes, pen, character sets and the keyboard stack kept.
- A reply filter with an allow-list of reply shapes (CPR, DSR, DA1/2/3, DECRQM, kitty flags,
  numeric size reports, XTVERSION `Console 0.1.0`); every OSC reply, DECRQSS, XTGETTCAP and ENQ
  answerback is dropped (§12.2). A DECCOLM size change by the program is put back.
- The library stores no kitty image and buffers no APC payload (a 4 MiB APC payload grows the
  library's allocations by less than 64 KiB).
- Console's own parser follower (`parse.rs`) tracks the DEC parser state as libghostty-vt
  implements it, to find ED 2/ED 3 and the scrollback hazards.

## Consequences

- **Toolchain cost:** Zig 0.17.1 (399 MB cache) and a library build of 3–7 minutes per target and
  machine (EC2: 191–407 s on Windows, 232–298 s on Linux arm64). CI needs the Zig pin or a
  prebuilt library via `CONSOLE_VT_LIB_DIR`. `cargo xtask bootstrap` fetches the Zig pin.
- **`unsafe`:** 38 blocks in production code in one module, each with a SAFETY comment; reviewed
  once (APPROVE_WITH_FOLLOWUPS, follow-ups done in round 4).
- **Open before M1 relies on it:** SGR-heavy output is below M-08 (≥ 50 MB/s) on the EC2
  machines (38–46 MiB/s for the emulator stage alone), and `alacritty_terminal` is no better
  (40–47 MiB/s). Where the time goes (Linux arm64, instruction counts, commit `a0a8998`): the
  library 35.5 %, Console's parser follow 29 %, row conversion 17 %, allocation 5.3 %. The fix is
  in Console's code (one shared pass instead of two; a fast path over parameter bytes; cheaper
  row conversion), not in the choice of library. Follow-up work package queued in STATUS.
- **Known library difference:** resetting mouse mode 1003 leaves 1002 on (xterm: off); the one
  failing case. The library has no way to obtain rows as they leave the screen (§5.7); both
  backends read and empty the library's scrollback instead.
- **Spec points decided with it** (V.md "Spec points"): rows erased by ED 2 are not output but
  a `Cleared` marker is recorded (a C-2.1 candidate for the domain; STATUS open question 2);
  XTGETTCAP and colour replies stay dropped (answering OSC 10/11/4 with theme defaults needs a
  host-protocol change, later); the pen persists across runs, so a run that ends with a
  background colour set leaves the cells the clear erases in that colour and these count as blank.
- Not marked as `Cleared`: DECCOLM's erase, ED 22, selective erase. Hyperlinks (OSC 8) are
  exposed per cell by both libraries but `OutputLine` does not carry them yet.
- ADR-011 facts still true: only `console-terminal` depends on the emulator library; no library
  type appears in its public API; the daemon never requires `VtScreen: Send` (the handle is
  `!Send`); a backend states the conformance cases it fails and the tests assert exactly those.

## Validation

Spike V, `docs/progress/spikes/V.md` (2026-11-15; round 4, the Linux round and round 5 on
2026-11-16). Machines: rounds 1–4 on a shared Windows 10 desktop (indicative only); the Linux
round on EC2 Linux arm64 (c7g.4xlarge, Graviton3) and Windows x64 (c7i.2xlarge, c6i.2xlarge),
as a standard user. No release build. Linux x86_64: library cross-built and checked, not run.
macOS: not built.

| | `alacritty_terminal` 0.26.0 | libghostty-vt 1.0.1 |
|---|---|---|
| Conformance, same 70-case suite, Windows MSVC and Linux arm64 | 66 | **69** |
| Grapheme clustering (ZWJ family emoji) | no (6 cells) | yes (2 cells) |
| Idle 80×24 instance, process resident | +101 KiB | +17 KiB |
| After a 48-line command, resident (Windows / Linux) | +2,033 / +2,023 KiB | +172 / +30 KiB |
| Parser and screen alone, plain text, EC2 final code | 90–114 MiB/s | 658–886 MiB/s |
| Whole emulator stage, plain text, optimized package, EC2 | 40–49 MiB/s | 87–101 MiB/s |
| Whole emulator stage, SGR-heavy, EC2 | 40–47 MiB/s | 38–46 MiB/s |
| Screen update 80×24 full / one row, Linux arm64 | 27.5 / 22.6 µs | 23.4 / 6.3 µs |
| Rust crates in the build graph | 55 | 7 plus serde_json |
| `cargo deny --all-features check licenses` | ok | ok |

Gates: `console-terminal` 219 of 219 on Linux arm64 (run `20261116-183209-4bee` at `a0a8998`)
and on Windows EC2 (run `20261116-183209-1464`); the lead's gate at 466697e: Linux arm64 and
Windows clippy clean, `console-terminal` 230/230 each (STATUS). Property tests cover split
independence, blank screen after `finish_run`, parser-state agreement with the library, and
bulk-versus-cell reads. Licences of everything in both build graphs were checked
(libghostty-vt MIT; highway, simdutf, uucode, wuffs, translate_c linked; aro and Zig build
only; all pass).

**Disagreement between records:** STATUS's M0-05 row quotes "58/59 vs 55/59" from an earlier
round; V.md's final result is 69/70 vs 66/70 on a suite grown to 70 cases. This ADR uses V.md's final figures. STATUS also lists an unexplained Linux
seed whose Valgrind memcheck replay is still missing: V.md round 5 item 4 ends in the unfilled
placeholder `MEMCHECK_RESULT`. That replay is **pending**; the case did not reproduce in
isolation and its seed replays and passes (run `20261116-184948-41db`).

Not run: vttest and esctest (need a PTY harness); kitty graphics and kitty keyboard encoding
beyond the flag stack; macOS; release-build throughput (not allowed on this project).

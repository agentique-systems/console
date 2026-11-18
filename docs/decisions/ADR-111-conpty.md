# ADR-111: Pinned side-by-side ConPTY build for native Windows sessions

Status: Recorded 2026-11-18 (D-11, spec §19.1), from Spike E part 1 (M0-06, merged dbe9786).
The pin was first accepted 2026-11-14 (ADR-015, reviewed APPROVE_WITH_FOLLOWUPS); this record
replaces ADR-015 and amends its facts with Spike E part 1's results (2026-11-15). Spike E part 1
is **PARTIAL**: see Validation.
Spec: §4.3, §5.2, §5.5, §5.6, §5.8, §6.7, §12.2, §13.2, §13.3, §13.6, §15.2
Evidence: `docs/progress/spikes/E1.md` (suite `crates/console-pty/tests/fidelity/`, 45 tests);
`crates/console-pty/tests/conpty/` (the earlier 79-test suite, still passing); K.md and H.md for
in-box results on EC2
Replaces: ADR-015 (deleted with this record). ADR-018's loading rule is corrected here (below).

## Context

Console needs kernel markers at their exact byte position (§4.3, §5.2). ConPTY is not a
byte-transparent channel: its console host keeps its own screen buffer and re-renders it as VT,
and the in-box version differs per Windows build. Spec §5.8 therefore requires a pinned,
side-by-side `conpty.dll` with its matching console host, loaded from the install directory
only, and requires validating which sequences survive.

## Options

1. **In-box ConPTY only** (rejected in §19.1; fails §5.8 on the baseline OS, as measured below).
2. **A Console fork of ConPTY** (rejected in §19.1; Warp did): unnecessary,
   the upstream build passes everything tested.
3. **The Windows Terminal project's redistributable, pinned by hash, in a versioned directory
   (chosen).** If validation fails: carry patches on the pinned build, offered upstream.
4. A newer preview (`1.26.261109003-preview`, `1.26.260930004-preview`): excluded; the newest
   stable version on NuGet is the pin itself (index read 2026-11-15).
5. `portable-pty`: ADR-018 (it loads `conpty.dll` by bare name; has no Job Object control).

## Decision

Native Windows sessions use NuGet `Microsoft.Windows.Console.ConPTY` **1.25.261109001** (MIT,
published 2026-11-11):

| Item | Value |
|---|---|
| Source | `https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/1.25.261109001/microsoft.windows.console.conpty.1.25.261109001.nupkg` |
| `.nupkg` SHA-256 | `3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09` |
| x64 `conpty.dll` (`runtimes/win-x64/native/`) | `e971856f89748dc3b458125e9afdd79b5e9574a7c937676116d3cbbd3b71f492` |
| x64 `OpenConsole.exe` (`build/native/runtimes/x64/`) | `b17e48b07ef153b420f0a6e178bacd31fb4c3390e21ae746586213fc0719a775` |
| arm64 `conpty.dll` (`runtimes/win-arm64/native/`) | `3608cef830a1c4fbbf3981594ad3f64ebe2df6db98fe43a48a4ca7d2875d8959` |
| arm64 `OpenConsole.exe` (`build/native/runtimes/arm64/`) | `c04334f450b5731930b63a28ac4da8a058367242dbcf2fb9b323ea25e5a23252` |

Both x64 files carry a valid Microsoft Authenticode signature (file version 1.25.2611.09001). The
hashes match `console_pty::pin` (`crates/console-pty/src/pin.rs`); the ARM64 pair is pinned by
hash but was never executed (no ARM64 machine).

**Layout.** The two files are installed together in one versioned directory, so an upgrade never
replaces files a running process has loaded (§6.8):

```text
<root>\conpty\1.25.261109001\<x64|arm64>\conpty.dll
<root>\conpty\1.25.261109001\<x64|arm64>\OpenConsole.exe
```

`<root>` is Console's install directory in a release and `%LOCALAPPDATA%\console-dev` (or
`$CONSOLE_DEV_CACHE`) in development, where `cargo xtask conpty` fetches and verifies the pair.
Binaries are never committed. Changing the pin is a contract change that re-runs the
`console-pty` suites and updates this ADR.

**Loading (corrects ADR-018, which named `LOAD_WITH_ALTERED_SEARCH_PATH`).**
`ConptyApi::load` takes an absolute directory and calls `LoadLibraryExW(<dir>\conpty.dll,
LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)`: the DLL's own imports resolve
only from its directory and System32, and no process-wide state changes. The altered-search-path
flag selects the alternate *standard* search order, which still ends in the current directory
and `PATH`, and cannot be combined with the `LOAD_LIBRARY_SEARCH_*` flags. Daemon and host
binaries additionally call `SetDefaultDllDirectories` at startup (§12.2). A missing
`OpenConsole.exe` is an error at load and at every spawn (`conpty.dll` would otherwise start
`conhost.exe` and cache that choice for the process).

**Fallback.** In-box ConPTY stays selectable (`ConptyBuild::Inbox`) as a degraded mode and is
never chosen silently; the surface says so (§13.2, §15.2). On EC2 the host fell back with a
warning because the Windows image has no pinned pair (H.md).

**Transport behaviour the session host handles** (Spike E part 1, pinned build):

- At creation the host writes `CSI 1 t`, `CSI c`, `CSI ? 1004 h`, `CSI ? 9001 h`, before the
  child's first byte (arrived after 7 ms): not run output (§5.8 item 3). **Answer the DA1** at
  once: the host takes the first DA1 reply as the answer to its own query, so a program's first
  DA1 reply is otherwise swallowed. Switch key encoding to win32-input-mode and send focus events
  (ADR-105).
- At close: `CSI ? 1004 l`, `CSI ? 9001 l`, then end of stream: not run output.
- **Answer every `CSI 6 n` at once.** The host sends it only when a program queries the console
  (`GetConsoleScreenBufferInfo`) after a resize; the call then blocks until the terminal answers
  or about half a second passes (515.6 ms measured). It follows an answer with a `CUP` to the
  answered position. PSReadLine queries on every redraw, so an unanswered request stalls
  PowerShell about 0.5 s after each resize. The pinned host repaints nothing on resize.
- `LF` becomes `CR LF`, and a write that starts with `LF` arrives as `CR CR LF` (37 occurrences
  in 50 MiB, exactly the writes beginning with LF). Console semantics, not corruption.
- **Code page 65001 is the integration's job** (§5.8 item 4): a session starts on the OEM page
  (850 on the test machine), and a program that switches the page leaves it switched (`é` in 437
  stays garbled afterwards). Only a process attached to the console can set it (the kernel loop
  or a launcher), not the session host. Under 850, UTF-8 is transcoded byte by byte (`é` →
  `├®`); invalid UTF-8 under 65001 becomes one U+FFFD per bad byte.
- **Kernel marker form (E1 ranking, input to ADR-102):** `ESC ] <private number> ; <printable
  ASCII payload> ST`, BEL accepted by the scanner (tied on evidence, ST preferred as ECMA-48's
  terminator); payload at most 4 KiB, kept near 128 B; one console write per marker; no delay
  needed after an end marker. DCS, APC and PM add nothing on the pinned build and are never
  sequences in-box; 8-bit C1 bytes are altered (U+FFFD); UTF-8 C1 is intact only under 65001.

**ADR-015's remaining facts, still true.** `ConptySession::spawn` clears the calling process's
"ignore Ctrl-C" attribute (children inherit it). End of input ends the session and the output
stream does not end when the child exits, so `console-pty` keeps the input pipe open for the
session's life and reports exit through the process handle. A session ended by the adapter's kill
reports `0xE04B494C` (`console_pty::KILL_EXIT_CODE`), never 1; a user Ctrl-C is `0xC000013A`.
`cmd.exe` arguments are data: only switches precede `/c` or `/k`; the command and each argument
follow as separate elements quoted for `cmd.exe`; compound start-up commands go in a script
file.

## Consequences

- Release packaging ships the pair in the versioned layout with the Windows Terminal project's MIT
  notice (§12.2) and verifies the hashes at build time. `cargo xtask conpty` needs network once
  per machine and version (about 1.8 MB); without the pair the pinned-build tests print a visible
  skip reason (`CONSOLE_REQUIRE_PINNED_CONPTY=1` turns a skip into a failure).
- **Native Windows fidelity limitations (pinned; for §13.6):** the line-feed translation above;
  a non-BMP character typed into a raw-mode `ReadFile` reader arrives as two U+FFFD (a surrogate
  pair is converted unit by unit; line mode and console-API readers are exact); a program's code
  page switch persists until the integration resets it; typed kitty keys reach console-API
  readers as garbage (one key-down per byte), hence ADR-105's rule to send win32 events there.
- **In-box ConPTY on Windows 10 stays a degraded fallback.** It cannot place markers at their
  byte position: written together with text, a marker overtakes the text; cut across writes it is
  dropped or its introducer lost; it places a marker only when the marker is a write of its own,
  and not reliably (the same case varied between runs). In addition: it answers DA1 and
  cursor-position queries itself; drops win32-input-mode, kitty keys and focus events; returns
  NUL for non-ASCII `ReadFile` input under 65001; repaints the whole screen on resize;
  `ClosePseudoConsole` blocks until the output is drained (handled in `console-pty` by closing on
  a helper thread and draining on drop); DCS, APC and kitty graphics print as text; titles are
  rewritten.
- Re-run the suites for every new pin and on Windows 11, whose in-box ConPTY is newer and was not
  measured.

## Validation

Spike E part 1 (`docs/progress/spikes/E1.md`), Windows 10 Home 22H2 build 19045.6466 x64, the
development PC (in use by its owner during every run: timings indicative), pinned 1.25.261109001
and in-box `conhost.exe` 10.0.19041.x, session code pages 65001, `nextest run -p console-pty -E
'binary(fidelity)'`: 45 tests, about 2 minutes, two full runs of the finished suite on
2026-11-15 (45/45 each) and the whole `console-pty` suite once (196/196, with
`CONSOLE_REQUIRE_PINNED_CONPTY=1`). The earlier 79-test `conpty` suite also passes. Debug
profile (the project does not build release).

| What | Pinned | In-box |
|---|---|---|
| Marker forms (OSC-ST, OSC-BEL, DCS, APC, PM × 64 B/1 KiB/4 KiB × 12 positions × 2 write patterns: 360 cases; plus 24 UTF-8-C1 cases) | all 360 intact, and all 24 UTF-8-C1; the 24 8-bit C1 cases altered | OSC only as a sequence; reordered or text lost when written with text; DCS/APC/PM never a sequence |
| Marker cut across writes (11 patterns incl. one byte per write, a 300 ms pause mid-marker, a resize while open) | intact in every pattern | dropped, altered or text lost |
| §5.8 item 2 sequences: OSC 7, 9;9, 8, 52 (also 64 KiB), 0/2, 9, 777, 9;4; kitty keyboard push/pop/set/query; kitty graphics (1×1, 4 KiB chunk, two chunks, query); DEC 2026 begin/end/block; each as one write, own write, cut in half | all intact | reordered, altered or printed as text |
| 50 MiB of text with 1,364 markers in 1,801 writes of 1 B to 64 KiB | 1,364 of 1,364 markers byte-exact, in order, each with its 24 preceding bytes; output identical byte for byte after start-up noise except 37 `CR CR LF`; 2.1–2.3 s | 1,329 of 1,364 markers (35 lost), none with its text; 52.9 MB out for 52.4 MB in; 31–33 s |
| Resize | no output, whatever the child does | full repaint |
| Plain-text throughput, 100 MiB (ADR-015, 2026-11-14, same machine) | about 175–205 MiB/s | about 3 MiB/s |
| `ClosePseudoConsole` with a draining reader (ADR-015) | 0.1 ms; child gone in about 2 ms | 5–7 ms; blocks if nobody reads |
| `TerminateJobObject` ends child and grandchild (ADR-015) | yes, under 1 ms | yes, under 1 ms |

Kernel suite through both builds on Windows 10 (M0-20, 2026-11-18): pinned 52 of 52 shell-running
tests pass, in-box 0 of 52 (hello marker never arrives); see E1.md "Kernel suite through both builds".

Through the pinned build, the kernel contract suite for PowerShell 7.5 and Windows PowerShell 5.1
passes 66 of 66 (K.md round 5, Windows 10, 2026-11-16). Through the in-box ConPTY on Windows
Server 2025 (EC2, standard user), 21 of 66 fail, all on output placement (K.md). The Windows EC2
image has no pinned pair, so Spike H's Windows numbers (ADR-104) are in-box ConPTY numbers.

**Disagreements and refinements between records.** ADR-015 and its M0-04 report said the pinned
host "sends `CSI 6 n` after every resize and holds the resize back about 500 ms"; Spike E part 1
refines it: the request comes only when a program queries the console after a resize, and what is
held back is that program's call. ADR-015's resize figures (11–22 ms if answered, 510 ms if not;
in-box 10–11 ms) are from the fixture that queried on every size event. This ADR uses E1's
version.

**Pending or not covered:** the kernel contract suite through both builds as one formal Spike E
item (STATUS follow-up 3, needs the pinned build on this PC); an EC2 in-box run of the fidelity
suite (informational); ARM64 binaries; Windows 11 in-box ConPTY; mouse input; focus reports for a
program that enabled `CSI ? 1004 h` itself; kitty graphics file and shared-memory transmission.
Spike E part 2 (WSL2) is M3 (ADR-112 is not written: D-12 is not validated in M0).

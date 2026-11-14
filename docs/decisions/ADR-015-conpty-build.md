# ADR-015: Pinned side-by-side ConPTY build for native Windows sessions

Status: Accepted (2026-11-14; proposed by WP M0-04, reviewed APPROVE_WITH_FOLLOWUPS, accepted by the lead) · Spec: §5.3 "ConPTY caveat", §6.6, §11.2, §13.2
"Windows DLL loading" and "Supply chain", §14.3 Spike E part (1), §20 question 9, F-040
Evidence: `docs/progress/spikes/M0-04-conpty.md`; tests in `crates/console-pty/tests/conpty/`.

## Context

Console's segmentation needs shell-integration markers at their exact byte position (spec
§5.3). ConPTY is not a transparent pipe, and the in-box version differs per Windows build.
Spec §5.3 therefore requires shipping a pinned `conpty.dll` + console host pair and recording
which sequences survive it. This ADR selects the pair and records the measurement on the
Windows 10 22H2 baseline (build 19045.6466), for the pinned build and for in-box ConPTY.

## Decision

Native Windows sessions use the ConPTY redistributable of the Windows Terminal project:

| Item | Value |
|---|---|
| Package | NuGet `Microsoft.Windows.Console.ConPTY` **1.25.261109001** (MIT, published 2026-11-11) |
| Source | `https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/1.25.261109001/microsoft.windows.console.conpty.1.25.261109001.nupkg` |
| `.nupkg` SHA-256 | `3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09` |
| x64 `conpty.dll` (`runtimes/win-x64/native/`) | `e971856f89748dc3b458125e9afdd79b5e9574a7c937676116d3cbbd3b71f492` |
| x64 `OpenConsole.exe` (`build/native/runtimes/x64/`) | `b17e48b07ef153b420f0a6e178bacd31fb4c3390e21ae746586213fc0719a775` |
| arm64 `conpty.dll` (`runtimes/win-arm64/native/`) | `3608cef830a1c4fbbf3981594ad3f64ebe2df6db98fe43a48a4ca7d2875d8959` |
| arm64 `OpenConsole.exe` (`build/native/runtimes/arm64/`) | `c04334f450b5731930b63a28ac4da8a058367242dbcf2fb9b323ea25e5a23252` |

Both x64 files carry a valid Microsoft Authenticode signature (file version 1.25.2611.09001).

**File layout.** The two files are always installed together in one versioned directory, so an
upgrade never replaces files a running daemon has loaded (spec §6.7):

```text
<root>\conpty\1.25.261109001\<x64|arm64>\conpty.dll
<root>\conpty\1.25.261109001\<x64|arm64>\OpenConsole.exe
```

`<root>` is Console's install directory in a release and `%LOCALAPPDATA%\console-dev` (or
`$CONSOLE_DEV_CACHE`) in development, where `cargo xtask conpty` fetches and verifies the pair.
Binaries are never committed. The pin is the module `console_pty::pin`; changing it is a
contract change that must re-run the `console-pty` test suite and update this ADR.

**Loading** (spec §13.2, refines ADR-018). `console_pty::conpty::ConptyApi::load` takes an
absolute directory and calls `LoadLibraryExW(<dir>\conpty.dll, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
LOAD_LIBRARY_SEARCH_SYSTEM32)`. With these flags the DLL's own imports resolve only from its
directory and System32 ("directories in the standard search path are not searched", per the
`LoadLibraryExW` documentation), and no process-wide state is changed. ADR-018 named
`LOAD_WITH_ALTERED_SEARCH_PATH`; that flag selects the alternate *standard* search order, which
still ends in the current directory and `PATH`, and it cannot be combined with the
`LOAD_LIBRARY_SEARCH_*` flags. The daemon binary should additionally call
`SetDefaultDllDirectories` at startup for every other load. A missing `OpenConsole.exe` is an error at load and at every
spawn: `conpty.dll` would otherwise start `conhost.exe` and cache that choice for the process.

**Fallback.** In-box ConPTY stays selectable (`ConptyBuild::Inbox`, spec §11.2) with the
limitations below. It must never be chosen silently.

## Result on Windows 10 22H2 (build 19045.6466, x64)

The pinned pair runs on this build (the package claims 10.0.17763+). The console host of a
pinned session is verified to be the pinned `OpenConsole.exe`.

Per-sequence results, each written between two text markers; "1 write" is a single console
write, "split" cuts the sequence across two writes. **Exact** = byte-identical and exactly
between the markers. **Early** = byte-identical but ahead of the text written before it.
**Lost** = not byte-identical anywhere. Both OSC terminators (ST and BEL) were tested and
behave alike except where noted.

| Sequence | Pinned, 1 write | Pinned, split | In-box, 1 write | In-box, split |
|---|---|---|---|---|
| OSC 133 `A`, `B`, `C`, `D;0`, `D;1` | Exact | Exact | Early | Lost |
| OSC 7 (cwd) | Exact | Exact | Early | Lost |
| OSC 9;9 (cwd, cmd/PowerShell) | Exact | Exact | Early | Lost |
| OSC 8 hyperlink open / close | Exact | Exact | Early | Lost |
| OSC 0 / OSC 2 title | Exact | Exact | Lost (re-emitted as `OSC 0 ; title BEL` at an unrelated position) | Lost (same) |
| OSC 52 clipboard | Exact | Exact | Early | Lost |
| Unregistered private OSC (7717), 30 bytes and 2 KiB | Exact | Exact | Early | Lost |
| APC kitty graphics, 30 bytes and 4 KiB | Exact | Exact | Lost; payload printed as text | Lost; payload printed as text |
| DCS (XTGETTCAP, and an unregistered one) | Exact | Exact | Lost; payload printed as text | Lost; payload printed as text |
| `CSI ? 2026 h` / `l` (synchronized output) | Exact | Exact | Early | Lost |
| `CSI ? 2004 h` (bracketed paste) | Exact | Exact | Early | Lost |
| `CSI ? 1049 h` (alternate screen) | Exact | Exact | Lost, and the text written just before it is lost | same |
| `CSI ? 1049 l` | Exact | Exact | Lost | Lost |
| kitty keyboard `CSI > 1 u`, query `CSI ? u` | Exact | Exact | Early | Lost |
| SGR truecolor | Exact | Exact | Exact | Exact |
| UTF-8 text (2-, 3-, 4-byte) | Exact | Exact | Exact | Exact |
| `CR LF` | Exact | `CR CR LF` | Exact | Exact |
| bare `LF` | `CR LF` | `CR LF` | `CR LF` | `CR LF` |

Order under load (10,000 lines, an OSC 133 `A`/`D` pair around each):

| | Pinned | In-box |
|---|---|---|
| One write per line | 20,000 of 20,000 markers, in order, every line's text exactly between its markers | all markers, in order, **none** at its line boundary (markers run up to a screenful ahead of their text) |
| 4096-byte writes | the same; 2 line breaks arrive as `CR CR LF` | **94 of 20,000 markers lost**, none at its line boundary |

Other measurements (details and conditions in the spike report):

| | Pinned | In-box |
|---|---|---|
| Output before the child writes | `CSI 1 t`, `CSI c` (DA1 query), `CSI ? 1004 h`, `CSI ? 9001 h` | nothing; then with the first frame `CSI 2 J`, `CSI m`, `CSI H`, `OSC 0 ; <program path> BEL`, `CSI ? 25 h` |
| Resize reaches the child after | 11–22 ms if the terminal answers the host's `CSI 6 n`; **about 510 ms if it does not** | 10–11 ms |
| `0x03` on the input → `CTRL_C_EVENT` | yes | yes |
| win32-input-mode key records | understood (and requested) | **not understood, silently dropped** |
| `ClosePseudoConsole` with a draining reader | returns in 0.1 ms; child gone in about 2 ms | returns in 5–7 ms |
| `ClosePseudoConsole` while nobody reads the output | returns in 0.1 ms | **blocks until the output is drained** |
| Grace for a child stuck in its `CTRL_CLOSE_EVENT` handler | 5.0 s | 5.0 s |
| `TerminateJobObject` ends child and grandchild | yes, under 1 ms | yes, under 1 ms |
| Console hosts left after dropping everything | 0 | 0 |
| Closing the input pipe alone | **ends the session** (`0xC000013A`) | no effect |
| Plain-text throughput, 100 MiB | about 175–205 MiB/s | about 3 MiB/s |

## Known limitations

Pinned build (accepted; none needs a patch):

1. A bare LF arrives as CR LF, and a write that starts with LF gets one more CR in front. This
   is console semantics, not corruption; the block layer must not assume byte-identical line
   ends on Windows (spec §11.5 "Native Windows fidelity").
2. The host emits transport noise at creation and `CSI 6 n` after each resize. The terminal
   layer must filter the noise (spec §5.3 MUST 3) and answer `CSI 6 n`, or resizes lag 0.5 s.
3. End of input ends the session, and the output stream does not end when the child exits.
   `console-pty` keeps the input pipe open for the life of the session and reports the exit
   through the process handle.
4. New sessions start with the OEM code page (850 on the test machine), not UTF-8 (spec §6.6).
5. ARM64 binaries are pinned by hash but were not executed (no ARM64 machine).

In-box ConPTY on Windows 10 22H2 (fallback only):

1. No marker is at its byte position, so block boundaries cannot be exact. Markers split across
   writes are lost, so some commands would have no boundaries at all.
2. kitty graphics (APC) and DCS strings are shown as garbage text; titles are rewritten;
   entering the alternate screen can lose the text just before it.
3. No win32-input-mode; `ClosePseudoConsole` blocks unless the output is drained (handled in
   `console-pty` by closing on a helper thread and draining on drop); throughput is about 60
   times lower.

## Recommendation

Accept the pin. On the 22H2 baseline the pinned build satisfies spec §5.3 MUST 2 for every
sequence Console depends on, with no patches to carry. Treat in-box ConPTY on Windows 10 as a
degraded mode in which block segmentation is best-effort and rich output is off; the surface
must say so (spec §11.2 "known limitations listed in the compatibility matrix"). Re-run the
`console-pty` suite for every new pinned version and on Windows 11 (its in-box ConPTY is newer
and was not measured).

## Rejected

- **In-box ConPTY only:** fails spec §5.3 on the baseline OS, as measured above.
- **A Console fork of ConPTY** (as Warp did, spec [R17]): unnecessary; the upstream build
  passes everything tested.
- **A newer preview** (1.26.261109003-preview exists): not a stable release.
- **`portable-pty`:** see ADR-018.

## Consequences

- Release packaging must ship the pair in the versioned layout above with the MIT notice of the
  Windows Terminal project (spec §12.2), and should verify the hashes at build time.
- `cargo xtask conpty` needs network access once per machine and version (about 1.8 MB).
  Without the pair, the pinned-build tests print a visible skip reason.
- `ConptySession::spawn` clears the calling process's "ignore Ctrl-C" attribute, because
  children inherit it and a daemon started in a new process group would otherwise get sessions
  in which Ctrl-C does nothing.

## Amendment (2026-11-14, WP M1-07 rounds 1 and 2)

- **In-box host, split `CSI ? 1049 h`.** When the sequence is cut across two console writes,
  the in-box host (build 19045) usually loses the marker that follows it (`MarkerLost`); if it
  paints a frame between the two writes, the sequence itself is lost instead (`Lost`). Both
  readings are recorded in the characterisation tests. The pinned build passes the sequence
  through exactly in every run measured. Detail: `docs/progress/spikes/M1-07-round2.md`.
- **In-box start-up frame.** A second reading (only `ESC[2J ESC[m ESC[H` before the child's
  first bytes, the title following later) was observed twice under synthetic load and is **not**
  accepted as a finding; the test reports the whole output if it occurs again.
- **Kill exit code.** A session ended by the adapter's kill reports `0xE04B494C`
  (`console_pty::KILL_EXIT_CODE`), not 1, so an ordinary exit code of 1 is never read as a kill.
  A Ctrl-C typed by the user is the exit code `0xC000013A`, not a signal.
- **`cmd.exe` arguments are data.** Only switches may precede `/c` or `/k`; the command and
  each argument follow as separate elements and are quoted for `cmd.exe`; a ready-made command
  line in one argument is not accepted. Compound start-up commands go in a script file.

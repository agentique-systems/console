# Spike M0-04 — ConPTY: pinned side-by-side build vs in-box (Windows 10 22H2)

Date: 2026-11-14 · Spec: §5.3 "ConPTY caveat", §6.6, §11.2, §13.2, §14.3 Spike E part (1), §20
question 9, F-040 · Decision record: `docs/decisions/ADR-015-conpty-build.md` (Proposed)

## Answer in five lines

1. The pinned build (`Microsoft.Windows.Console.ConPTY` **1.25.261109001**) runs on Windows 10
   build 19045 and forwards **every tested sequence byte-identical, at its exact position**,
   also under load and when a sequence is split across console writes.
2. In-box ConPTY on build 19045 cannot carry Console's segmentation: sequences it does not
   know **overtake the text written before them**, are **dropped when split across two
   writes**, and APC/DCS payloads are **printed as text**.
3. Graceful close, kill, drop, resize, and Ctrl-C work on both builds through
   `console_pty::conpty`; no test hangs and no console host is left behind.
4. Throughput for 100 MiB of plain text: **pinned about 175–205 MiB/s, in-box about 3 MiB/s**.
5. Five behaviours the terminal layer must handle are listed under "What M1 has to do".

## Setup

| Item | Value |
|---|---|
| Machine | Windows 10 Home 22H2, `10.0.19045.6466`, x64, 12 cores, 16 GB RAM |
| In-box host | `C:\Windows\System32\conhost.exe`, file version `10.0.19041.1` |
| Pinned pair | `conpty.dll` + `OpenConsole.exe`, file version `1.25.2611.09001`, Authenticode valid (Microsoft Corporation) |
| Harness | `crates/console-pty/tests/conpty/` (71 tests including the unit tests), debug build, `cargo nextest` |
| Child | `conpty-fixture` (`crates/console-pty/src/bin/conpty_fixture.rs`): writes exact bytes with `WriteFile` after enabling VT processing and code page 65001; reports key, resize, and control events. No shell is involved. |
| Terminal size | 80x24 unless stated |

Every number below was produced in this session by `pwsh scripts/cargo-slot.ps1 nextest run
-p console-pty`. The tests write their readings to `<target>/tmp/conpty-measure/`. Other
workers were compiling on the same machine, so timings are indicative.

## The pinned build

| Item | Value |
|---|---|
| Package | NuGet `Microsoft.Windows.Console.ConPTY` 1.25.261109001 (published 2026-11-11), MIT |
| URL | `https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/1.25.261109001/microsoft.windows.console.conpty.1.25.261109001.nupkg` |
| `.nupkg` SHA-256 | `3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09` (1,763,943 bytes; same bytes from `nuget.org/api/v2/package/...`) |
| x64 `conpty.dll` | `runtimes/win-x64/native/conpty.dll`, 119,608 bytes, SHA-256 `e971856f89748dc3b458125e9afdd79b5e9574a7c937676116d3cbbd3b71f492` |
| x64 `OpenConsole.exe` | `build/native/runtimes/x64/OpenConsole.exe`, 1,089,336 bytes, SHA-256 `b17e48b07ef153b420f0a6e178bacd31fb4c3390e21ae746586213fc0719a775` |
| arm64 `conpty.dll` | `runtimes/win-arm64/native/conpty.dll`, SHA-256 `3608cef830a1c4fbbf3981594ad3f64ebe2df6db98fe43a48a4ca7d2875d8959` (not run: no ARM64 machine) |
| arm64 `OpenConsole.exe` | `build/native/runtimes/arm64/OpenConsole.exe`, SHA-256 `c04334f450b5731930b63a28ac4da8a058367242dbcf2fb9b323ea25e5a23252` (not run) |

The scout's layout was correct. The package also contains x86 binaries, import libraries, and
`inc/conpty.h`; none are used. The pin lives in `console_pty::pin`.

`cargo xtask conpty [--print-dir]` downloads the package with `System32\curl.exe` (https only),
checks the package hash, extracts the two files with `System32\tar.exe`, checks their hashes, and
installs them in `%LOCALAPPDATA%\console-dev\conpty\1.25.261109001\x64\` (or under
`$CONSOLE_DEV_CACHE`). It is idempotent: the second run prints "already present and verified".
Git Bash puts a GNU `tar` first on `PATH` that cannot read zip archives, which is why both tools
are called by absolute path.

## 1. Passthrough and order (brief item 1)

The child writes `<<B>>` + sequence + `<<A>>`. "1 write" means one `WriteFile` call; "split"
means the sequence is cut in half across two calls.

- **Exact**: the output contains `<<B>>` + sequence + `<<A>>` with nothing else in between.
- **Intact**: the sequence is between its markers, with other bytes around it (shown).
- **Early** / **Late**: the sequence arrived byte-identical, but ahead of `<<B>>` / after `<<A>>`.
- **Lost**: the sequence arrived nowhere byte-identical (what was between the markers is shown).
- **MarkerLost**: a marker itself did not arrive.

`\e` = ESC, `\a` = BEL.

| id | sequence | pinned, 1 write | pinned, split | in-box, 1 write | in-box, split |
|---|---|---|---|---|---|
| osc133-A-st | `\e]133;A\e\\` | Exact | Exact | Early | Lost |
| osc133-A-bel | `\e]133;A\a` | Exact | Exact | Early | Lost |
| osc133-B-st | `\e]133;B\e\\` | Exact | Exact | Early | Lost |
| osc133-B-bel | `\e]133;B\a` | Exact | Exact | Early | Lost |
| osc133-C-st | `\e]133;C\e\\` | Exact | Exact | Early | Lost |
| osc133-C-bel | `\e]133;C\a` | Exact | Exact | Early | Lost |
| osc133-D0-st | `\e]133;D;0\e\\` | Exact | Exact | Early | Lost |
| osc133-D0-bel | `\e]133;D;0\a` | Exact | Exact | Early | Lost |
| osc133-D1-st | `\e]133;D;1\e\\` | Exact | Exact | Early | Lost |
| osc133-D1-bel | `\e]133;D;1\a` | Exact | Exact | Early | Lost |
| osc7-st | `\e]7;file://localhost/C:/Users/dev/project\e\\` | Exact | Exact | Early | Lost |
| osc7-bel | `\e]7;file://localhost/C:/Users/dev/project\a` | Exact | Exact | Early | Lost |
| osc9;9-st | `\e]9;9;C:\Users\dev\project\e\\` | Exact | Exact | Early | Lost |
| osc9;9-bel | `\e]9;9;C:\Users\dev\project\a` | Exact | Exact | Early | Lost |
| osc8-open-st | `\e]8;id=k1;https://example.com/a\e\\` | Exact | Exact | Early | Lost |
| osc8-open-bel | `\e]8;id=k1;https://example.com/a\a` | Exact | Exact | Early | Lost |
| osc8-close-st | `\e]8;;\e\\` | Exact | Exact | Early | Lost |
| osc8-close-bel | `\e]8;;\a` | Exact | Exact | Early | Lost |
| osc0-title-st | `\e]0;title-zero\e\\` | Exact | Exact | Lost | Lost |
| osc0-title-bel | `\e]0;title-zero\a` | Exact | Exact | Early or Late | Early or Late |
| osc2-title-st | `\e]2;title-two\e\\` | Exact | Exact | Lost | Lost |
| osc2-title-bel | `\e]2;title-two\a` | Exact | Exact | Lost | Lost |
| osc52-st | `\e]52;c;aGVsbG8=\e\\` | Exact | Exact | Early | Lost |
| osc52-bel | `\e]52;c;aGVsbG8=\a` | Exact | Exact | Early | Lost |
| osc-private-st | `\e]7717;console;cmd=bHM=;pid=1234\e\\` | Exact | Exact | Early | Lost |
| osc-private-bel | `\e]7717;console;cmd=bHM=;pid=1234\a` | Exact | Exact | Early | Lost |
| osc-private-2k-st | `\e]7717;console;cmd=` + 2048 x `Q` + `\e\\` | Exact | Exact | Early | Lost |
| apc-kitty | `\e_Gf=24,s=1,v=1,a=T,i=31;AAAA\e\\` | Exact | Exact | Lost: `Gf=24,s=1,v=1,a=T,i=31;AAAA` printed as text | Lost: same |
| apc-kitty-4k | `\e_Gf=100,m=1,i=32;` + 4096 x `A` + `\e\\` | Exact | Exact | Lost: payload printed as text (4242 bytes with line wraps) | Lost: same |
| dcs-xtgettcap | `\eP+q544e\e\\` | Exact | Exact | Lost: `+q544e` printed as text | Lost: same |
| dcs-private | `\eP77;1+zconsole-payload\e\\` | Exact | Exact | Lost: `77;1+zconsole-payload` printed as text | Lost: same |
| dec2026-h | `\e[?2026h` | Exact | Exact | Early | Lost |
| dec2026-l | `\e[?2026l` | Exact | Exact | Early | Lost |
| dec2004-h | `\e[?2004h` | Exact | Exact | Early | Lost |
| dec1049-h | `\e[?1049h` | Exact | Exact | MarkerLost (`<<B>>` never arrives) | MarkerLost |
| dec1049-l | `\e[?1049l` | Exact | Exact | Lost | Lost |
| kitty-kbd-push | `\e[>1u` | Exact | Exact | Early | Lost |
| kitty-kbd-query | `\e[?u` | Exact | Exact | Early | Lost |
| sgr-truecolor | `\e[38;2;10;20;30m` | Exact | Exact | Exact | Exact |
| text-crlf | `\r\n` | Exact | Intact: `\r\r\n` | Exact | Exact |
| text-lf | `\n` | Intact: `\r\n` | Intact: `\r\n` | Intact: `\r\n` | Intact: `\r\n` |
| text-utf8 | `héllo ✓ 日本 🚀` (UTF-8) | Exact | Exact | Exact | Exact |

The OSC number 7717 stands in for the Console-private OSC, whose number the protocol ADR fixes
later (spec §5.4). `osc0-title-bel` on in-box is the host's own re-rendering of the title, which
happens to have the same bytes; its position varied between runs.

Tests: `passthrough::matrix::{pinned,inbox}`, `passthrough::split::{pinned,inbox}`. The tables
`expected_one_write` and `expected_split` in `tests/conpty/passthrough.rs` assert exactly the
outcomes above, so a different ConPTY or Windows build fails the test instead of passing
silently.

### What the pinned build changes (complete list observed)

- A bare **LF arrives as CR LF**. This is the console's own rule (a line feed also returns the
  carriage unless the program sets `DISABLE_NEWLINE_AUTO_RETURN`), and in-box does the same.
- A line feed that is the **first byte of a console write gets a CR in front of it**, even when
  the previous write ended with the program's own CR: `CR | LF` arrives as `CR CR LF`. It is
  harmless for rendering (the cursor is already in column 0) but it is not byte-identical.

### What in-box does (build 19045, conhost 10.0.19041)

It keeps its own screen buffer and re-renders it as VT in frames. Text therefore arrives when a
frame is painted. Sequences the host does not understand are written to the output pipe
immediately, so they arrive **before** the text that preceded them. If such a sequence is not
complete within one write, it is dropped. The host has no APC or DCS parser state: the
introducer is swallowed and the payload is printed. Entering the alternate screen discards
main-screen text that was not painted yet. Titles are re-emitted as `OSC 0 ; title BEL`.

## 2. Order under load (brief item 2)

10,000 lines; each line is `OSC 133;A;aid=<i> ST` + 46 characters of text + `OSC 133;D;<i mod
256>;aid=<i> ST` + CR LF. 903,502 bytes written.

| Case | Markers present | In order | Lines with their text exactly between their markers | Between `D` and the next `A` |
|---|---|---|---|---|
| Pinned, one write per line | 20,000 / 20,000 | yes | 10,000 / 10,000 | 9,999 x `\r\n` |
| Pinned, 4096-byte writes | 20,000 / 20,000 | yes | 10,000 / 10,000 | 9,997 x `\r\n`, 2 x `\r\r\n` (LF first in a write) |
| In-box, one write per line | 20,000 / 20,000 | yes | **0 / 10,000** | text of other lines; markers run up to a screenful ahead of their text |
| In-box, 4096-byte writes | **19,906 / 20,000** | no | 0 / 10,000 | 94 markers cut by a write boundary are gone; 9,997–9,998 of 10,000 text lines found |

In-box stream start, for illustration: clear-screen noise, then `A0 D0 A1 D1 … A23 D23`
back to back, and only then `line 00000 …`.

Tests: `passthrough::load_per_line_writes::*`, `passthrough::load_chunked_writes::*`.

## 3. Startup noise (brief item 3)

| Build | Child that never touches its console (700 ms) | Before the child's first byte |
|---|---|---|
| Pinned | `\e[1t\e[c\e[?1004h\e[?9001h` | the same |
| In-box | nothing | `\e[2J\e[m\e[H\e]0;<full path of the child's executable>\a\e[?25h` |

Pinned: XTWINOPS 1 (de-iconify), **DA1 query**, focus reporting on, win32-input-mode on; all sent
at creation. In-box sends nothing until its first frame, then clears the screen, resets
attributes, homes the cursor, sets the title to the program path, and shows the cursor.

The child's first byte arrived 19–41 ms after `spawn` on both builds with **no reply** to DA1,
so the pinned host does not wait for the answer at startup. A DA1 reply written to the input is
consumed by the host on both builds (the child sees no keys). In-box also repaints the whole
screen after every resize, and its hide-cursor sequence is `\e[25l` (no `?`).

Tests: `passthrough::startup::*`, `passthrough::first_output::*`, `lifecycle::da1_reply::*`.

## 4. Resize (brief item 4)

`resize` is observed by the child on both builds (`WINDOW_BUFFER_SIZE_EVENT`, then
`GetConsoleScreenBufferInfo` reports the new size).

| Build | Terminal answers nothing | Terminal answers `CSI 6 n` with `CSI row ; col R` |
|---|---|---|
| Pinned | child sees the size after **505–523 ms**; the host sends `\e[6n` after every resize | **11–22 ms** |
| In-box | 10–11 ms; no `\e[6n` | 10–11 ms |

Test: `lifecycle::resize::*`.

## 5. Ctrl-C and input encoding (brief item 5)

| Input written to the pipe | Pinned | In-box |
|---|---|---|
| byte `0x03`, child in default (processed) input mode | `CTRL_C_EVENT` after 0.2 ms | `CTRL_C_EVENT` after 15 ms |
| win32-input-mode Ctrl-C (below), processed mode | `CTRL_C_EVENT` | **nothing** (sequences dropped) |
| byte `0x03`, child in raw mode | key `vk=67 uc=3 cs=LEFT_CTRL`, down + up, scan code 0 | same, key-down only |
| win32-input-mode Ctrl-C, raw mode | the four key records exactly as sent | nothing |
| `aé` as UTF-8, raw mode | `uc=97` and `uc=233`, down + up each | same |

Win32-input-mode Ctrl-C as sent (`CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`):
`\e[17;29;0;1;8;1_` `\e[67;46;3;1;8;1_` `\e[67;46;3;0;8;1_` `\e[17;29;0;0;0;1_`
(Ctrl down, C down with `Uc=3`, C up, Ctrl up; `Cs=8` is `LEFT_CTRL_PRESSED`).

So: the pinned host *requests* win32-input-mode (`CSI ? 9001 h`) but still accepts plain bytes;
`0x03` is enough for the interrupt. The in-box host of build 19045 never requests the mode and
does not understand it. A terminal must switch to win32-input-mode only when the host asked.

**Finding that needed a fix in the wrapper.** In the first run `0x03` produced no
`CTRL_C_EVENT` on either build. Cause: a process inherits its parent's "ignore Ctrl-C"
attribute, and the test runner had it set (as any process started with
`CREATE_NEW_PROCESS_GROUP` has). `ConptySession::spawn` now clears the attribute on the calling
process (`SetConsoleCtrlHandler(NULL, FALSE)`) before `CreateProcessW`. Test
`lifecycle::ctrl_c_ignoring_parent::*` sets the attribute on purpose and requires Ctrl-C to work.

Tests: `lifecycle::ctrl_c_byte::*`, `ctrl_c_win32::*`, `raw_input::*`.

## 6. Close (brief item 6)

`ConptySession::close()` runs `ClosePseudoConsole` on a helper thread and returns at once.

| Measurement | Pinned | In-box |
|---|---|---|
| Reader draining: `ClosePseudoConsole` returned after | 0.1 ms | 4.8–7.0 ms |
| Reader draining: child gone after / end of stream after | 1.2–2.3 ms / 3.2–5.4 ms | 4.8–7.1 ms / 4.8–7.1 ms |
| Child received `CTRL_CLOSE_EVENT`; exit code | yes; `0xC000013A` | yes; `0xC000013A` |
| Output written by the child's close handler arrived | yes | yes |
| **Nobody reads**, child flooding: `ClosePseudoConsole` returned within 4 s | yes (0.1 ms) | **no (still blocked after 4.0 s)** |
| ... then draining starts: returned after | already returned | 3–5 ms |
| Child that never returns from its handler is ended after | 5.0 s | 5.0 s |

In-box `ClosePseudoConsole` on this build blocks until the output is drained, as documented;
the pinned one only closes handles. Neither deadlocks through the wrapper.

Tests: `lifecycle::close_with_reader::*`, `close_without_reader::*`, `close_grace::*`.

## 7. Kill (brief item 7)

`kill()` (`TerminateJobObject`) ended the child and a grandchild it had started within 0.7 ms on
both builds; both exit codes were `KILL_EXIT_CODE` (1) and `try_wait()` returned it. The job has
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; the child joins it at creation through
`PROC_THREAD_ATTRIBUTE_JOB_LIST`. A child that exits by itself reports its own code (7 in the
test). Tests: `lifecycle::kill::*`, `natural_exit::*`, unit test `session_job_has_kill_on_job_close`.

## 8. Dropping everything without a close (brief item 8)

Console-host children of the test process, counted before and after (0 → 1 → 0 in every case):

| Case | Pinned: drop took / host gone after | In-box: drop took / host gone after |
|---|---|---|
| Idle child, reader draining | 0.2 ms / 6 ms | 2 ms / 7–8 ms |
| Flooding child, nobody reading, reader dropped first | 0.2 ms / 5–8 ms | 3–4 ms / 8–11 ms |
| Flooding child, nobody reading, session dropped first | 0.2 ms / 5 ms | **2.0 s** / 2.0 s |

The 2.0 s is the wrapper's grace period: with a live reader that is not reading, `Drop` waits
two seconds for it, then discards the pending output itself so the in-box close can finish.
A failed spawn (program does not exist) also leaves no console host. Tests:
`lifecycle::drop_idle::*`, `drop_unread::*`, `load::nonexistent_program_fails_and_leaves_no_console_host`.

## 9. Throughput (brief item 9)

100 MiB (104,897,520 bytes) of 80-byte lines, written by the child in 64 KiB `WriteFile`
calls, read with a 64 KiB buffer and discarded, 80x24, time from `spawn` to the end marker,
debug build of the harness, machine shared with other builds
(`CONSOLE_PTY_FLOOD_MIB=100 … nextest run -p console-pty -E 'test(flood)'`):

| Output pipe buffer | Pinned | In-box |
|---|---|---|
| 4 KiB (system default) | 204.6 MiB/s (0.49 s) | 2.9 MiB/s (34.0 s) |
| 64 KiB | 199.5 MiB/s (0.50 s) | 3.0 MiB/s (33.5 s) |
| 1 MiB | 175.3 MiB/s (0.57 s) | 2.9 MiB/s (34.2 s) |

The pipe size makes no difference, so the wrapper uses the default. In-box emitted 107.5 MB
for 104.9 MB written (its re-rendering adds bytes). The default test run uses 8 MiB.

## 10. DLL loading and the console host (brief item 10)

- `ConptyApi::load(Pinned { dir })` calls `LoadLibraryExW(<dir>\conpty.dll, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
  | LOAD_LIBRARY_SEARCH_SYSTEM32)`; the module path reported by the OS equals the pinned path
  (`load::pinned_dll_is_loaded_from_the_pinned_directory`). Relative directories are rejected.
- The console host of a pinned session is `<dir>\OpenConsole.exe`, checked through the process
  table (`load::pinned_session_runs_the_pinned_console_host`); in-box runs
  `System32\conhost.exe`.
- `conpty.dll` falls back to `conhost.exe` when `OpenConsole.exe` is missing, and **caches the
  choice for the life of the process**. The wrapper checks for the host at load and again before
  every spawn, and fails with `ConptyError::HostMissing`
  (`load::missing_console_host_is_an_error_not_a_silent_fallback`,
  `load::console_host_removed_after_load_fails_the_spawn`).

## Other findings

| Finding | Pinned | In-box |
|---|---|---|
| Console code pages in a new session | 850 / 850 (this machine's OEM page) | 850 / 850 |
| Output mode in a new session | `0x7`: VT processing already on | `0x7` |
| End of stream after the child exits by itself | no; only after `close()` | no; only after `close()` |
| Closing only the input pipe | **child ended with `0xC000013A` within milliseconds** | nothing happens |

Because of the last row, the session keeps the input pipe open itself: dropping the
`InputWriter` cannot end a session (`lifecycle::input_writer_dropped::*`).

## What M1 has to do

1. **Answer `CSI 6 n`** (cursor-position request) on the session input with `CSI row ; col R`.
   The pinned host sends it after every resize and holds the resize back about 500 ms otherwise.
2. **Treat as transport noise** (spec §5.3 MUST 3): pinned `\e[1t`, `\e[c`, `\e[?1004h`,
   `\e[?9001h` at creation and `\e[6n` after a resize; in-box the first-frame preamble
   (`\e[2J\e[m\e[H`, `OSC 0` with the program path, `\e[?25h`) and a full repaint after resize.
   Answering the DA1 query is optional for startup latency.
3. **Encode input per build**: plain bytes always work; win32-input-mode only if the host asked
   with `CSI ? 9001 h` (in-box on Windows 10 never does and drops it).
4. **Set code page 65001** inside each session (spec §6.6): the default is the OEM page. Only an
   attached process can set it (shell integration, or a small launcher).
5. **Detect the child's exit through the process handle**, then call `close()`; the output
   stream does not end by itself. Keep draining the output until end of stream.
6. Expect `LF → CR LF`, and one extra CR when a write starts with LF.

## Not covered

- ARM64 binaries (hashes pinned, not executed); Windows 11 in-box ConPTY; real shells
  (Spike A/E in M1); kitty graphics shared-memory transmission; Unicode width edge cases;
  mouse and paste input; `PSEUDOCONSOLE_*` creation flags (the wrapper passes 0).
- Why the pinned host waits about 500 ms for the cursor position was not traced in its source.

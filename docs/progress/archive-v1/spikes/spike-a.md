# Spike A on Windows: reading of the results (WP M1-21)

Read by the worker from the suite's generated document below (run `4626bb2f`, 2026-11-15,
Windows 10 22H2 build 19045, 12 cores, machine in use; rows run 2 at a time). The
`s_sequences` rows were measured once more after that run (run `f35c2b42`), when the case moved
to a session without integration so that the transport is measured even where integration
fails; their row files were merged into run `4626bb2f` and the document re-rendered from all
rows.

**Run it.** The suite is opt-in (merge gates skip it: every row prints `SKIP: Spike A is
opt-in (set SPIKE_A_RUN=1)` and passes). About 16 minutes; the output document is named at the
end (`%TEMP%\console-spike-a\latest.txt`). Keep `--test-threads 2`: the suite itself runs at
most 2 sessions at a time, but with more test threads the waiting processes count against
nextest's 120 s limit per test.

- PowerShell: `$env:SPIKE_A_RUN = '1'; pwsh scripts/cargo-slot.ps1 nextest run -p
  console-integration-tests --test spike_a --no-fail-fast --test-threads 2; Remove-Item
  Env:SPIKE_A_RUN`
- Git Bash: `SPIKE_A_RUN=1 scripts/cargo-slot nextest run -p console-integration-tests --test
  spike_a --no-fail-fast --test-threads 2`

## Verdict for Windows

> **Superseded in part.** This verdict and the findings below are those of run `4626bb2f`
> (WP M1-21). For the current numbers read "Update after WP M1-27" and "Update after WP
> M1-28" below; the generated document at the end is the latest full run.

- **Pinned ConPTY (the product's build): Spike A passes for PowerShell 7, Windows PowerShell
  5.1, and Git Bash on every case but one** (51 PASS, 15 FAIL, 32 SKIP for zsh and fish, which
  are not installed). The same rows gave the same verdict in all three full runs.
- **It does not pass for cmd**: one defect (finding 1) leaves cmd without command blocks, so
  14 of its 15 integrated rows fail at the first prompt. Without integration cmd is usable
  (`z_plain` PASS), and its transport is exact (`s_sequences` PASS).
- **pwsh 7 `Clear-Host`/`cls` do not scroll the prompt to the top** (finding 2).
- **In-box ConPTY is not usable for block-first segmentation** (14 PASS, 52 FAIL): every
  sequence family arrives ahead of its text, so markers are applied at the wrong byte
  position; bash never gets integration; the alt screen is not passed through. This is what
  ADR-015 predicted; the pinned build is required, as spec §5.3 MUST 1 says. In-box verdicts
  vary between runs (ordering), pinned verdicts do not.
- Every one of the 132 rows that started a session ended with the started program proven
  gone through its handle (image, creation time) and an empty session job.
- PowerShell rows ran under the machine's own execution policy: effective `RemoteSigned`
  (pwsh: LocalMachine scope; Windows PowerShell: CurrentUser scope), process scope
  `Undefined`; `PSExecutionPolicyPreference` was absent from every session's environment.
  The window titles show that the sessions ran elevated (`Administrator:`), inherited from the
  agent harness, not as the person's normal token.

## Findings

1. **console-blocks, cmd prompt level (ADR-021 §2, ADR-008).** `engine/marker.rs:164` takes
   the prompt-level flag from `pl=1`; console-shell's cmd `PROMPT` (`scripts.rs:60`) and
   ADR-008 use `level=prompt`. The input start `ESC]133;B;aid=cmd;level=prompt ESC\` therefore
   opens no command block: segmentation stays `Input`, every command of the session lands in
   the prompt block. Minimal reproduction: feed `ESC]133;A;aid=cmd ESC\ C:\> ESC]133;B;aid=cmd;
   level=prompt ESC\ echo x\r\n` to a `SessionEngine`: no `Command` block (with `pl=1`: one).
2. **console-blocks / console-mux, clear at the prompt (§5.5 item 4, ADR-021 §3,
   Scenario M).** pwsh 7.5 `Clear-Host` and `cls` reach the session through the pinned
   ConPTY as a repaint of the viewport (about 8.7 KB of cursor moves and blank rows, no
   `ED 2`/`ED 3`), so no `ScrollBlockToTop` is emitted; no block is lost. Windows PowerShell
   5.1 and Git Bash `clear` emit `ESC[2J ESC[3J` and pass. Spec gap: a console-API clear is not
   an `ED` on Windows.
3. **In-box ConPTY (ADR-015 known limitations, evidence).** All seven families early (cmd's
   OSC 133 displaced); Git Bash's OSC 7711 with `ESC \` terminator is consumed and its `\`
   printed, so bash never says hello; vim and less show no alt-screen context; an emoji typed
   into PowerShell is lost from the command line (`cd 'ünï-本-'`).
4. **console-shell / console-mux, turning integration off (§5.4 "Injection can be disabled").**
   `SessionConfig` has no switch for it. The suite uses a relative integration directory:
   bash and cmd then start `Plain(NotAvailable)` as `plan_injection` documents, but PowerShell
   still gets a plan and starts `Plain(NotPrepared)`, unlike its documentation.

Background output (case f) arrives in the prompt block as §5.5 item 5 says; PSReadLine then
redraws its input line over it, as it would in any terminal (pwsh and Windows PowerShell keep
0 rows of it after the next command, bash keeps it).

## Update after WP M1-27 (2026-11-15)

Findings 1, 2 and 4 are fixed; the document below is a new full run (`48f6f076`, same machine,
machine in use, rows 2 at a time). **Pinned: 62 PASS, 4 FAIL, 32 SKIP** (was 51/15/32); in-box
17/49/32 (was 14/52/32); all rows 79/53/64 (was 65/67/64). The cmd rows and `pwsh::e_clear`
on the pinned build gave the same verdicts in three runs (two filtered runs and the full one).
132 of 132 sessions ended with their processes proven gone; no Defender detection.

1. **cmd command blocks.** The engine reads ADR-008's `level=prompt` (the undocumented `pl=1`
   is gone). 12 of the 16 pinned cmd rows pass. The other four fail on expectations of the
   suite that assume an output-start marker, which a prompt-level shell does not have
   (ADR-021 §2: `B` opens the command block): `d_redraw` (the echo of the typed line wraps
   over two rows and `echo_of` matches single rows only), `f_background` (output arriving
   while cmd waits for input belongs to the next command's region; the case's own attribution
   check allows that, its last check does not), `g_nested` and `g_nested_cmd` (after the
   outer command, cmd's next prompt is followed by the open command block that `B` opened).
   No product defect is known behind them; the suite needs prompt-level expectations there.
   Seen on the way (cosmetic, not fixed): a cmd command region starts with an empty row and
   the echoed line indented to the prompt's column, because the console host places the echo
   with an absolute cursor position on the region's clean grid.
2. **pwsh `Clear-Host`/`cls`.** Bytes measured through the pinned ConPTY (console-shell live
   test): PowerShell 7.5's own `Clear-Host` gives 7,921 bytes starting `ESC[1;1H ESC[6n
   ESC[1;1H ESC7 ESC[1;1H ESC[0m` and blank rows, with no ED 2/3; Windows PowerShell 5.1's
   gives 27 bytes `ESC[6n ESC[1;1H ESC[1;1H ESC[H ESC[2J ESC[3J`. Both run the same function
   (`SetBufferContents` over the whole buffer). The console host turns that call into a clear
   only for a client whose image is `pwsh.exe` or `powershell.exe` (its shim for
   microsoft/terminal#3126); PowerShell 7 here is a .NET tool and runs as
   `C:\Program Files\dotnet\dotnet.exe`. The integration script now wraps `Clear-Host`: the
   previous definition (PowerShell's or the user's own) runs, then `ESC[H ESC[2J ESC[3J`.
4. **Relative integration directory.** `plan_injection` refuses it for every shell; every
   `z_plain` row now starts `Plain(NotAvailable)`.

**For the compatibility matrix:** without Console's integration (a session with integration
off, or a manual install older than this change), PowerShell 7 started through an image other
than `pwsh.exe` (a .NET global tool, `dotnet pwsh.dll`) clears with a repaint that no terminal
can tell from output: no ScrollBlockToTop for `Clear-Host`/`cls`. A `pwsh.exe` image, Windows
PowerShell, cmd and bash clear with ED 2/ED 3.

## Update after WP M1-28 (2026-11-15)

The four cmd rows that failed on the suite's expectations now judge the prompt-level shape of
ADR-021 §2 (`integration-tests/src/spike/judge.rs`): `d_redraw` recognises cmd's echo on
logical lines (it wraps over two rows); `f_background` expects, in the region of the next
command, what arrived while cmd waited (kept in place), then the echo, then `after-bg`;
`g_nested`/`g_nested_cmd` expect the next prompt followed by the command block its input start
opened, active, empty, with the cursor in its region. Each judgement accepts the document that
run `48f6f076` recorded and rejects defects made from it (unit tests on the recordings). No
product defect is behind these rows. `z_plain` now accepts only `Plain(NotAvailable)`.

The document below is a new full run (`dfb8419e`, same machine, machine in use, rows 2 at a
time). **Pinned: 66 PASS, 0 FAIL, 32 SKIP** (was 62/4/32; the skips are zsh and fish, not
installed); in-box 16/50/32 (was 17/49/32: in-box verdicts vary between runs, see above); all
rows 82/50/64. The 50 pinned cmd, pwsh and Windows PowerShell rows passed in three filtered
runs (`387ff16e`, `db40cea5`, `e6b1ffb7`) and in the full run. 132 of 132 sessions of the full
run (and 50 of 50 in each filtered run) ended with their processes proven gone; Defender
listed no new detection (2, both of 2026-11-14).

The documents of the four former failures are in this file's history (commit `b04c79f`) and,
verbatim, in `integration-tests/src/spike/recorded.rs`.

Measured on the way (pwsh 7.5.13 and Windows PowerShell 5.1, outside a terminal): after a call
of a non-advanced function, PowerShell sets `$?` to `True` unless the function threw, whatever
its body did last. The `Clear-Host` wrapper therefore keeps `$?` for PowerShell's own and any
non-advanced `Clear-Host`, but turns the `False` of a user's advanced `Clear-Host` that writes
an error into `True` (and so, by the script's rule for `E`, the command's exit code 1 into 0;
derived, not measured live). Restoring it needs an advanced
wrapper; the WP M1-28 report proposes one (not applied: it changes lines that a console-shell
unit test pins).

---

# Generated result document

Generated by `integration-tests/tests/spike_a.rs` (WP M1-21). Rows: 196 run, 82 PASS, 50 FAIL, 64 SKIP.

- Platform: windows x86_64; run `dfb8419e-9b5b-4ff9-b9ab-3ff0a92a006e`; at most 2 sessions at a time.
- Every session: hermetic home, the profile's launch line, integration injected by the session runtime (`console_shell::plan_injection`); `PSExecutionPolicyPreference` removed from the environment, so PowerShell rows run under the machine's own execution policy (see the `p_policy` notes).
- Build pinned: Conpty(ConptyApi { build: Pinned { dir: "C:\\Users\\phili\\AppData\\Local\\console-dev\\conpty\\1.25.261109001\\x64" }, module_path: "C:\\Users\\phili\\AppData\\Local\\console-dev\\conpty\\1.25.261109001\\x64\\conpty.dll", .. }) (degraded: false)
- Build inbox: Conpty(ConptyApi { build: Inbox, module_path: "C:\\WINDOWS\\System32\\KERNEL32.DLL", .. }) (degraded: true)
- Shell pwsh: `C:\Users\phili\.dotnet\tools\pwsh.exe`  (profile `host:pwsh`, 7.5.13)
- Shell powershell: `C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe`  (profile `host:powershell`, 5.1.19041.1)
- Shell bash: `C:\Program Files\Git\bin\bash.exe` --login -i (profile `host:git-bash`, 2.42.0.2)
- Shell cmd: `C:\WINDOWS\system32\cmd.exe`  (profile `host:cmd`, 10.0.19041.4355)
- Shell zsh: not installed: no zsh profile was detected
- Shell fish: not installed: no fish profile was detected
- Tool vim: C:\Program Files\Git\usr\bin\vim.exe
- Tool nvim: not installed
- Tool less: C:\Program Files\Git\usr\bin\less.exe
- Tool printf: C:\Program Files\Git\usr\bin\printf.exe

## Cases

| Case | What is asserted on the block document |
|---|---|
| `a_boundaries` | Three commands: prompt, command, and output blocks in order (P C P C P C P); command text, exit 0, and trust per the shell's level (§5.4 table, rule 2; ADR-021 §2); working directory with that trust. |
| `b_exit_status` | Exit 0, 1, a large code (255 POSIX, 70000 Windows), command not found; cmd: exit unknown, unverified (§5.4 table, rule 6). |
| `c_no_newline` | Output without a trailing newline stays in its block (ends_without_newline for full integration) and the next prompt is a block of its own; empty output gives an empty output region (§5.5 item 3, Scenario F). |
| `d_redraw` | A progress display rewritten 50 times with cursor-up: one block, final content once, nothing in a neighbour (§5.5 items 1-2). |
| `e_clear` | clear / Clear-Host / cls: no block removed, earlier output kept, ScrollBlockToTop for the block after the clear (§5.5 item 4, ADR-021 §3, Scenario M). |
| `f_background` | Background output arriving at the next prompt: present once, not in the finished block that started it, in a prompt or between-commands block (prompt level: the open command's region), and the next command's output starts with its own (prompt level: after what arrived while the shell waited, kept in place, and the echo) (§5.3, §5.5 item 5, ADR-021 §2). |
| `g_nested` | A nested shell (PowerShell: bash; bash: pwsh; cmd: Windows PowerShell) printing open-channel prompt markers: the outer command stays one finished block, only one outer prompt follows (prompt level: with the command block its input start opened, active, empty, with the cursor in its region), inner blocks nest below it and are unverified (§5.4 rules 2-3, ADR-021 §1-2). |
| `g_nested_cmd` | As g_nested with cmd as the inner shell (PROMPT with OSC 133 and no aid). |
| `h_vim` | vim (nvim if installed) opened and quit with typed keys: alt-screen context naming the command while it runs, none afterwards, closed blocks unchanged, exit 0 (§5.7). |
| `h_less` | less on a 500-line file, one page down, q: as h_vim, and no page of the file in the primary document (§5.7). |
| `i_no_inference` | Printed text that looks like a prompt and commands makes no command or prompt block (§5.4 rule 6). |
| `j_multiline` | A command typed over three lines is one command block with the whole text (line feeds kept, ADR-021 §4) and its output. |
| `j_unicode` | cd into ünï-本-🚀 and echo grüße-本-🚀: command text, output, and working directory intact (F-45: 本 holds byte 0x9C). |
| `k_resize` | Resize to 80x24, 160x40, 100x30 while 3000 lines of 96 characters print: every logical line once, in order, none outside the command (§5.5 item 6, §6.3). |
| `p_policy` | PowerShell only: the session has no process-scope execution policy; records the scopes and the effective policy the PowerShell rows ran under (COMMON.md 2026-11-15). |
| `s_sequences` | Spike E part 1, in a session without integration (transport only): OSC 133, OSC 7, OSC 9;9, OSC 7711, DEC 2026, OSC 52, kitty keyboard query, each written between two program-made texts in one write and judged on the raw bytes. Fails if a marker family (the first four) is not exact on a non-degraded build; on the in-box build the outcome is recorded (ADR-015: degraded by design). |
| `z_plain` | Integration off: the shell is usable, every block is GenericOutput and unverified, segmentation NotIntegrated, no command text or exit claimed (§5.4, rule 6). |

## Matrix: pinned

| Case | pwsh | powershell | bash | cmd | zsh | fish |
|---|---|---|---|---|---|---|
| `a_boundaries` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `b_exit_status` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `c_no_newline` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `d_redraw` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `e_clear` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `f_background` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `g_nested` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `g_nested_cmd` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `h_vim` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `h_less` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `i_no_inference` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `j_multiline` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `j_unicode` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `k_resize` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `p_policy` | PASS | PASS | — | — | — | — |
| `s_sequences` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `z_plain` | PASS | PASS | PASS | PASS | SKIP | SKIP |

`—`: no such row (the combination does not exist or was not run).

## Matrix: inbox

| Case | pwsh | powershell | bash | cmd | zsh | fish |
|---|---|---|---|---|---|---|
| `a_boundaries` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `b_exit_status` | PASS | PASS | FAIL | FAIL | SKIP | SKIP |
| `c_no_newline` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `d_redraw` | PASS | FAIL | FAIL | FAIL | SKIP | SKIP |
| `e_clear` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `f_background` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `g_nested` | PASS | PASS | FAIL | FAIL | SKIP | SKIP |
| `g_nested_cmd` | PASS | PASS | FAIL | FAIL | SKIP | SKIP |
| `h_vim` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `h_less` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `i_no_inference` | PASS | FAIL | FAIL | FAIL | SKIP | SKIP |
| `j_multiline` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `j_unicode` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `k_resize` | FAIL | FAIL | FAIL | FAIL | SKIP | SKIP |
| `p_policy` | FAIL | FAIL | — | — | — | — |
| `s_sequences` | PASS | PASS | PASS | PASS | SKIP | SKIP |
| `z_plain` | PASS | PASS | PASS | PASS | SKIP | SKIP |

`—`: no such row (the combination does not exist or was not run).

## Sequence families per ConPTY build (Spike E part 1)

Each sequence was written by a program inside the shell between two pieces of text in one write, and judged on the bytes the session read: **exact** (byte-identical, between its text), **early** or **late** (byte-identical, on the wrong side of its text), **displaced** (between its text with other bytes next to it), **lost** (not byte-identical anywhere), **no text** (the text itself did not arrive).

| Build | Shell | OSC 133 | OSC 7 | OSC 9;9 | OSC 7711 | DEC 2026 | OSC 52 | kitty keyboard query |
|---|---|---|---|---|---|---|---|---|
| pinned | pwsh | exact | exact | exact | exact | exact | exact | exact |
| pinned | powershell | exact | exact | exact | exact | exact | exact | exact |
| pinned | bash | exact | exact | exact | exact | exact | exact | exact |
| pinned | cmd | exact | exact | exact | exact | exact | exact | exact |
| inbox | pwsh | early | early | early | early | early | early | early |
| inbox | powershell | early | early | early | early | early | early | early |
| inbox | bash | early | early | early | early | early | early | early |
| inbox | cmd | early | early | early | early | early | early | early |

## Skipped rows

- **SKIP: not installed: no fish profile was detected** (32 rows): inbox::fish::a_boundaries, inbox::fish::b_exit_status, inbox::fish::c_no_newline, inbox::fish::d_redraw, and 28 more
- **SKIP: not installed: no zsh profile was detected** (32 rows): inbox::zsh::a_boundaries, inbox::zsh::b_exit_status, inbox::zsh::c_no_newline, inbox::zsh::d_redraw, and 28 more

## Failed rows

### `inbox::bash::a_boundaries`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-vwI4ED/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::b_exit_status`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-obqRWU/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::c_no_newline`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-pFmMfn/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::d_redraw`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-BIIreb/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::e_clear`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-Ia8EID/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::f_background`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-yn98RO/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::g_nested`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-NqUrxl/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::g_nested_cmd`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-7N3szv/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::h_less`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-cXClhJ/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::h_vim`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-sQ7BfG/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::i_no_inference`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-dUBBw4/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::j_multiline`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-v6iq7z/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::j_unicode`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-y0E2H3/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::bash::k_resize`

no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks; then timed out (row limit) waiting for the first prompt

```text
check: no prompt of the integration took effect: verification Pending, segmentation Some(SegState { phase: NotIntegrated, alt_screen: false, depth: 0 }), Some(0) prompt blocks
step: timed out (row limit) waiting for the first prompt
document:
segmentation: NotIntegrated depth 0 alt_screen false; size 120x30; revision 10; cursor #1
#0 GenericOutput Finished Unverified bytes=4 ends_without_newline
     | \
#1 GenericOutput Active Unverified bytes=160
     | \\\
     | phili@DESKTOP-G99TTEO MINGW64 ~/work
     | $
stream tail: \\\e[2J\e[m\e[H\e]0;C:\\Program Files\\Git\\bin\\bash.exe\a\e[?25h\\\\\e[?2004h\e]0;MINGW64:/tmp/spa-skt6UR/work\a\\\e[32m\r\nphili@DESKTOP-G99TTEO \e[35mMINGW64 \e[33m~/work\e[m\r\n$ \e[34X
```

### `inbox::cmd::a_boundaries`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-UQkCkA\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-UQkCkA\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-UQkCkA\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-UQkCkA\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::b_exit_status`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-yYIpsV\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-yYIpsV\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-yYIpsV\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-yYIpsV\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::c_no_newline`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-5fYgQZ\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-5fYgQZ\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-5fYgQZ\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-5fYgQZ\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::d_redraw`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-C1Ofgm\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C1Ofgm\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C1Ofgm\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-C1Ofgm\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::e_clear`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-kf8rVE\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-kf8rVE\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-kf8rVE\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-kf8rVE\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::f_background`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-t24pL8\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-t24pL8\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-t24pL8\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-t24pL8\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::g_nested`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-wbdw3X\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-wbdw3X\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-wbdw3X\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-wbdw3X\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::g_nested_cmd`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-bfM8zj\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-bfM8zj\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-bfM8zj\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-bfM8zj\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::h_less`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-pOupq5\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-pOupq5\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-pOupq5\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-pOupq5\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::h_vim`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-BtuqNh\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-BtuqNh\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-BtuqNh\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-BtuqNh\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::i_no_inference`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-GC2IyB\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-GC2IyB\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-GC2IyB\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-GC2IyB\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::j_multiline`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-uNv7rt\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-uNv7rt\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-uNv7rt\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-uNv7rt\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::j_unicode`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-naMCb0\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-naMCb0\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-naMCb0\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-naMCb0\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::cmd::k_resize`

timed out (row limit) waiting for the first prompt

```text
step: timed out (row limit) waiting for the first prompt
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 7; cursor #1
#0 Command Active Unverified bytes=0
#1 TerminalOutput Active Unverified parent=#0 bytes=99
     | 
     | C:\Users\phili\AppData\Local\Temp\spa-dLViHX\work>
stream tail: \e[2J\e[m\e[H\e]0;C:\\WINDOWS\\system32\\cmd.exe - C:\\Users\\phili\\AppData\\Local\\Temp\\spa-dLViHX\\integration\\console-init.cmd\a\e[?25h\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phili\\AppData\\Local\\Temp\\spa-dLViHX\\work\e\\\e]133;B;aid=cmd;level=prompt\e\\\r\nC:\\Users\\phili\\AppData\\Local\\Temp\\spa-dLViHX\\work>\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\a
```

### `inbox::powershell::a_boundaries`

echo second-out: output [], expected ["second-out"] (and 1 more)

```text
check: echo second-out: output [], expected ["second-out"]
check: echo third-out: output [], expected ["third-out"]
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 44; cursor #9
#0 Prompt Finished Verified bytes=90
     | PS C:\Users\phili\AppData\Local\Temp\spa-iNK7k1\work> echo first-out
#1 Command Finished Verified bytes=0 text="echo first-out"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=9 ends_without_newline
     | first-out
#3 Prompt Finished Verified bytes=56 ends_without_newline
     | 
     | PS C:\Users\phili\AppData\Local\Temp\spa-iNK7k1\work>
#4 Command Finished Verified bytes=0 text="echo second-out"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=0
#6 Prompt Finished Verified bytes=156 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-iNK7k1\work> echo second-out
     | second-out
     | PS C:\Users\phili\AppData\Local\Temp\spa-iNK7k1\work>
#7 Command Finished Verified bytes=0 text="echo third-out"/Verified exit=Code(0)/Verified
#8 TerminalOutput Finished Verified parent=#7 bytes=0
#9 Prompt Active Verified bytes=154
     | PS C:\Users\phili\AppData\Local\Temp\spa-iNK7k1\work> echo third-out
     | third-out
     | PS C:\Users\phili\AppData\Local\Temp\spa-iNK7k1\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;18100;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1pTks3azFcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iNK7k1\\work> \e[?25l\e[93mecho\e[m first-out\r\n\e[?25h\e]7711;<secret>;X;ZWNobyBmaXJzdC1vdXQ\e\\first-out\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1pTks3azFcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iNK7k1\\work> \e]7711;<secret>;X;ZWNobyBzZWNvbmQtb3V0\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1pTks3azFcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iNK7k1\\work> \e[93mecho\e[m second-out\r\nsecond-out\e[59X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iNK7k1\\work> \e[15X\e]7711;<secret>;X;ZWNobyB0aGlyZC1vdXQ\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1pTks3azFcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iNK7k1\\work> \e[93mecho\e[m third-out\r\nthird-out\e[59X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iNK7k1\\work> \e[14X
```

### `inbox::powershell::c_no_newline`

`nonl-abc` is in 1 rows (inside the command: false); expected exactly one, in its output (and 1 more)

```text
check: `nonl-abc` is in 1 rows (inside the command: false); expected exactly one, in its output
check: the block after the command is not a prompt of its own (Scenario F)
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 31; cursor #6
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-qJPzJd\work>
#1 Command Finished Verified bytes=0 text="Write-Host -NoNewline nonl-abc"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=54
     | Write-Host -NoNewline nonl-abc
#3 Prompt Finished Verified bytes=74 ends_without_newline
     | nonl-abc
     | PS C:\Users\phili\AppData\Local\Temp\spa-qJPzJd\work>
#4 Command Finished Verified bytes=0 text="$null"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=0
#6 Prompt Active Verified bytes=142
     | PS C:\Users\phili\AppData\Local\Temp\spa-qJPzJd\work> $null
     | PS C:\Users\phili\AppData\Local\Temp\spa-qJPzJd\work>
     | 
     | 
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;30016;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1xSlB6SmRcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-qJPzJd\\work> \e[?25l\e]7711;<secret>;X;V3JpdGUtSG9zdCAtTm9OZXdsaW5lIG5vbmwtYWJj\e\\\e[93mWrite-Host\e[m \e[90m-NoNewline\e[m nonl-abc\r\n\e[?25h\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1xSlB6SmRcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\nonl-abc\e[46X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-qJPzJd\\work> \e[25l\e]7711;<secret>;X;JG51bGw\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1xSlB6SmRcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-qJPzJd\\work> \e[92m$null\e[m\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-qJPzJd\\work>      \e[4;55H\e[?25h
```

### `inbox::powershell::d_redraw`

progress rows in the document (row, inside the command): [("step 50 of 50", false)]; expected the last one once, inside (and 1 more)

```text
check: progress rows in the document (row, inside the command): [("step 50 of 50", false)]; expected the last one once, inside
check: output [], expected start / step 50 of 50 / done
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 19; cursor #3
#0 Prompt Finished Verified bytes=419
     | PS C:\Users\phili\AppData\Local\Temp\spa-K1F4RY\work> $e=[char]27; [Console]::Write("start`n`n"); foreach ($i in 1..50)
     | { [Console]::Write("${e}[1A`r${e}[Kstep $i of 50`n") }; [Console]::Write("done`n")
#1 Command Finished Verified bytes=0 text="$e=[char]27; [Console]::Write(\"start`n`n\"); foreach ($i in 1..50) { [Console]::Write(\"${e}[1A`r${e}[Kstep $i of 50`n\") }; [Console]::Write(\"done`n\")"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=0
#3 Prompt Active Verified bytes=94
     | start
     | step 50 of 50
     | done
     | PS C:\Users\phili\AppData\Local\Temp\spa-K1F4RY\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;15744;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1LMUY0Ullcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-K1F4RY\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-K1F4RY\\work> \e[92m$e\e[90m=\e[m[char]\e[97m27\e[m; [Console]::\e[97mWrite\e[m(\e[36m"start`n`n"\e[m); \e[92mforeach\e[m (\e[92m$i\e[m \e[92min\e[m \e[97m1\e[90m..\e[97m50\e[m) \r\n{ [Console]::\e[97mWrite\e[m(\e[36m"\e[92m${e}\e[36m[1A`r\e[92m${e}\e[36m[Kstep \e[92m$i\e[36m of 50`n"\e[m) }; [Console]::\e[97mWrite\e[m(\e[36m"done`n"\e[m)\e[K\r\n\e[?25h\e]7711;<secret>;X;JGU9W2NoYXJdMjc7IFtDb25zb2xlXTo6V3JpdGUoInN0YXJ0YG5gbiIpOyBmb3JlYWNoICgkaSBpbiAxLi41MCkgeyBbQ29uc29sZV06OldyaXRlKCIke2V9WzFBYHIke2V9W0tzdGVwICRpIG9mIDUwYG4iKSB9OyBbQ29uc29sZV06OldyaXRlKCJkb25lYG4iKQ\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1LMUY0Ullcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\start\e[K\r\nstep 50 of 50\e[K\r\ndone\e[K\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-K1F4RY\\work> \e[K
```

### `inbox::powershell::e_clear`

Clear-Host: no ScrollBlockToTop for a block after the clear (events []); §5.5 item 4 / ADR-021 §3 (and 1 more)

```text
check: Clear-Host: no ScrollBlockToTop for a block after the clear (events []); §5.5 item 4 / ADR-021 §3
check: cls: no ScrollBlockToTop for a block after the clear (events []); §5.5 item 4 / ADR-021 §3
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 49; cursor #10
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-C04Rbp\work>
#1 Command Finished Verified bytes=0 text="echo before-clear"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=0
#3 GenericOutput Finished Verified bytes=109
     | PS C:\Users\phili\AppData\Local\Temp\spa-C04Rbp\work> echo before-clear
     | before-clear
#4 Prompt Finished Verified bytes=54 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-C04Rbp\work>
#5 Command Finished Verified bytes=0 text="Clear-Host"/Verified exit=Code(0)/Verified
#6 TerminalOutput Finished Verified parent=#5 bytes=190
#7 Prompt Finished Verified bytes=219 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-C04Rbp\work>
#8 Command Finished Verified bytes=0 text="cls"/Verified exit=Code(0)/Verified
#9 TerminalOutput Finished Verified parent=#8 bytes=165
#10 Prompt Active Verified bytes=214
     | PS C:\Users\phili\AppData\Local\Temp\spa-C04Rbp\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;19008;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1DMDRSYnBcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C04Rbp\\work> \e[?25l\e]7711;<secret>;X;ZWNobyBiZWZvcmUtY2xlYXI\e\\\e]7711;<secret>;E;0\e\\\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C04Rbp\\work> \e[93mecho\e[m before-clear\r\nbefore-clear\e[59X\r\n\e[?25h\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1DMDRSYnBcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C04Rbp\\work> \e]7711;<secret>;X;Q2xlYXItSG9zdA\e\\\e[93mClear-Host\r\n\e[25l\e[m\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1DMDRSYnBcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C04Rbp\\work>\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[1;55H\e[?25h\e[25l\e]7711;<secret>;X;Y2xz\e\\\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1DMDRSYnBcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-C04Rbp\\work>\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[1;55H\e[?25h
```

### `inbox::powershell::f_background`

echo after-bg: output ["PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work> echo after-bg", "after-bg"]

```text
check: echo after-bg: output ["PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work> echo after-bg", "after-bg"]
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 33; cursor #6
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-czHJ4h\work>
#1 Command Finished Verified bytes=0 text="Start-Process -NoNewWindow -FilePath $env:ComSpec -ArgumentList '/d /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=230
     | PS C:\Users\phili\AppData\Local\Temp\spa-czHJ4h\work> Start-Process -NoNewWindow -FilePath $env:ComSpec -ArgumentList '/
     | d /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'
#3 Prompt Finished Verified bytes=69
     | PS C:\Users\phili\AppData\Local\Temp\spa-czHJ4h\work> bg-late
#4 Command Finished Verified bytes=0 text="echo after-bg"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=104
     | 
     | 
     | PS C:\Users\phili\AppData\Local\Temp\spa-czHJ4h\work> echo after-bg
     | after-bg
#6 Prompt Active Verified bytes=54
     | PS C:\Users\phili\AppData\Local\Temp\spa-czHJ4h\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;17752;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1jekhKNGhcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work> \e[?25l\e]7711;<secret>;X;U3RhcnQtUHJvY2VzcyAtTm9OZXdXaW5kb3cgLUZpbGVQYXRoICRlbnY6Q29tU3BlYyAtQXJndW1lbnRMaXN0ICcvZCAvYyBwaW5nIC1uIDIgMTI3LjAuMC4xID5udWwgJiBlY2hvIGJnLWxhdF5lJw\e\\\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work> \e[93mStart-Process\e[m \e[90m-NoNewWindow\e[m \e[90m-FilePath\e[m \e[92m$env:ComSpec\e[m \e[90m-ArgumentList\e[m \e[36m'/\r\nd /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'\e[m\e[K\r\n\e[?25h\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1jekhKNGhcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work> bg-late \r\n\e[25l\e]7711;<secret>;X;ZWNobyBhZnRlci1iZw\e\\\e[3;1HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work> \e[93mecho\e[m after-bg\r\nafter-bg\e[59X\r\n\e[?25h\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1jekhKNGhcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-czHJ4h\\work>
```

### `inbox::powershell::h_less`

timed out (row limit) waiting for the program's alt screen

```text
step: timed out (row limit) waiting for the program's alt screen
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 19; cursor #2
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-jw9uC3\work>
#1 Command Active Verified bytes=0 text="& 'C:\\Program Files\\Git\\usr\\bin\\less.exe' lines.txt"/Verified
#2 TerminalOutput Active Verified parent=#1 bytes=536
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | line 1
     | line 2
     | line 3
     | line 4
     | line 5
     | line 6
     | line 7
     | line 8
     | line 9
     | line 10
     | line 11
     | line 12
     | line 13
     | line 14
     | line 15
     | line 16
     | line 17
     | line 18
     | line 19
     | line 20
     | line 21
     | line 22
     | line 23
     | line 24
     | line 25
     | line 26
     | line 27
     | line 28
     | line 29
     | lines.txt
     (19 earlier rows not shown)
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;26220;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1qdzl1QzNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-jw9uC3\\work> \e[?25l\e]7711;<secret>;X;JiAnQzpcUHJvZ3JhbSBGaWxlc1xHaXRcdXNyXGJpblxsZXNzLmV4ZScgbGluZXMudHh0\e\\& \e[36m'C:\\Program Files\\Git\\usr\\bin\\less.exe'\e[m lines.txt\r\n\e[?25h\e[25l\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e[22;0;0t\e[30;1Hline 1\e[?25h\r\nline 2\r\nline 3\r\nline 4\r\nline 5\r\nline 6\r\nline 7\r\nline 8\r\nline 9\r\nline 10\r\nline 11\r\nline 12\r\nline 13\r\nline 14\r\nline 15\r\nline 16\r\nline 17\r\nline 18\r\nline 19\r\nline 20\r\nline 21\r\nline 22\r\nline 23\r\nline 24\r\nline 25\r\nline 26\r\nline 27\r\nline 28\r\nline 29\r\n\e[30m\e[47mlines.txt\e[m\e[K
```

### `inbox::powershell::h_vim`

timed out (row limit) waiting for the program's alt screen

```text
step: timed out (row limit) waiting for the program's alt screen
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 17; cursor #2
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-iM9Yrm\work>
#1 Command Active Verified bytes=0 text="& 'C:\\Program Files\\Git\\usr\\bin\\vim.exe' -u NONE -i NONE -N -n"/Verified
#2 TerminalOutput Active Verified parent=#1 bytes=1036
     | m
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~                                                  VIM - Vi IMproved
     | ~
     | ~                                                   version 9.0.1403
     | ~                                               by Bram Moolenaar et al.
     | ~                                     Vim is open source and freely distributable
     | ~
     | ~                                            Help poor children in Uganda!
     | ~                                    type  :help iccf<Enter>       for information
     | ~
     | ~                                    type  :q<Enter>               to exit
     | ~                                    type  :help<Enter>  or  <F1>  for on-line help
     | ~                                    type  :help version9<Enter>   for version info
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;27784;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1pTTlZcm1cd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-iM9Yrm\\work> \e[?25l\e]7711;<secret>;X;JiAnQzpcUHJvZ3JhbSBGaWxlc1xHaXRcdXNyXGJpblx2aW0uZXhlJyAtdSBOT05FIC1pIE5PTkUgLU4gLW4\e\\& \e[36m'C:\\Program Files\\Git\\usr\\bin\\vim.exe'\e[m \e[90m-u\e[m NONE \e[90m-i\e[m NONE \e[90m-N\e[m \e[90m-n\r\n\e[?25h\e[25l\e[22;0;0t\e[m\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[?2004h\e[?1004h\e[22;2t\e[22;1t\e[25lm\e[>c\e[?4m\e[K\e[94m\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[50X\e[m\e[50CVIM - Vi IMproved\e[94m\e[K\r\n~\e[K\r\n~\e[51X\e[m\e[51Cversion 9.0.1403\e[94m\e[K\r\n~\e[47X\e[m\e[47Cby Bram Moolenaar et al.\e[94m\e[K\r\n~\e[37X\e[m\e[37CVim is open source and freely distributable\e[94m\e[K\r\n~\e[K\r\n~\e[44X\e[m\e[44CHelp poor children in Uganda!\e[94m\e[K\r\n~\e[36X\e[m\e[36Ctype  :help iccf\e[34m<Enter>\e[m       for information \e[94m\e[K\r\n~\e[K\r\n~\e[36X\e[m\e[36Ctype  :q\e[34m<Enter>\e[m               to exit\e[9X\e[94m\e[9C\e[K\r\n~\e[36X\e[m\e[36Ctype  :help\e[34m<Enter>\e[m  or  \e[34m<F1>\e[m  for on-line help\e[94m\e[K\r\n~\e[36X\e[m\e[36Ctype  :help version9\e[34m<Enter>\e[m   for version info\e[94m\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\e[m\r\n\e[K\e[H\e[?25h
```

### `inbox::powershell::i_no_inference`

the printed text is not the command's output: []

```text
check: the printed text is not the command's output: []
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 19; cursor #3
#0 Prompt Finished Verified bytes=225
     | PS C:\Users\phili\AppData\Local\Temp\spa-wyMYGl\work> [Console]::Write("PS C:\fake> echo forged`nforged-out`nuser@host:~
     | `$ ls -la`n")
#1 Command Finished Verified bytes=0 text="[Console]::Write(\"PS C:\\fake> echo forged`nforged-out`nuser@host:~`$ ls -la`n\")"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=0
#3 Prompt Active Verified bytes=127
     | PS C:\fake> echo forged
     | forged-out
     | user@host:~$ ls -la
     | PS C:\Users\phili\AppData\Local\Temp\spa-wyMYGl\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;30736;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS13eU1ZR2xcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-wyMYGl\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-wyMYGl\\work> [Console]::\e[97mWrite\e[m(\e[36m"PS C:\\fake> echo forged`nforged-out`nuser@host:~\r\n`$ ls -la`n"\e[m)\e[K\r\n\e[?25h\e]7711;<secret>;X;W0NvbnNvbGVdOjpXcml0ZSgiUFMgQzpcZmFrZT4gZWNobyBmb3JnZWRgbmZvcmdlZC1vdXRgbnVzZXJAaG9zdDp-YCQgbHMgLWxhYG4iKQ\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS13eU1ZR2xcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\fake> echo forged\e[31X\r\nforged-out\e[44X\r\nuser@host:~$ ls -la\e[35X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-wyMYGl\\work>
```

### `inbox::powershell::j_multiline`

output [], expected <m1> and <m2>

```text
check: output [], expected <m1> and <m2>
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 23; cursor #4
#0 Prompt Finished Verified bytes=239
     | PS C:\Users\phili\AppData\Local\Temp\spa-tYpdKY\work> foreach ($x in 'm1','m2') {
     | >> "<$x>"
     | >> }
#1 Command Finished Verified bytes=0 text="foreach ($x in 'm1','m2') {\n\"<$x>\"\n}"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=0
#3 GenericOutput Finished Verified bytes=12
     | <m1>
     | <m2>
#4 Prompt Active Verified bytes=54
     | PS C:\Users\phili\AppData\Local\Temp\spa-tYpdKY\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;30964;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS10WXBkS1lcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-tYpdKY\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-tYpdKY\\work> \e[92mforeach\e[m (\e[92m$x\e[m \e[92min\e[m \e[36m'm1'\e[90m,\e[36m'm2'\e[m) {\r\n>> \e[36m"<\e[92m$x\e[36m>"\e[m\e[72X\r\n>> }\e[77X\r\n\e[?25h\e]7711;<secret>;X;Zm9yZWFjaCAoJHggaW4gJ20xJywnbTInKSB7CiI8JHg-Igp9\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS10WXBkS1lcd29yaw\e\\<m1>\r\n<m2>\r\n\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-tYpdKY\\work>
```

### `inbox::powershell::j_unicode`

cd 'ünï-本-🚀': command text Some(("cd 'ünï-本-'", Verified)), expected the typed line, Verified (and 5 more)

```text
check: cd 'ünï-本-🚀': command text Some(("cd 'ünï-本-'", Verified)), expected the typed line, Verified
check: cd 'ünï-本-🚀': exit Some((Code(1), Verified)), expected Code(0) Verified
check: echo grüße-本-🚀: command text Some(("echo grüße-本-", Verified)), expected the typed line, Verified
check: output ["echo grüße-本-"], expected ["grüße-本-🚀"]
check: working directory Some(Labelled { value: "C:\\Users\\phili\\AppData\\Local\\Temp\\spa-79eTgi\\work", trust: Verified }), expected one that ends in "ünï-本-🚀", Verified
check: the command's recorded directory is Some(Labelled { value: "C:\\Users\\phili\\AppData\\Local\\Temp\\spa-79eTgi\\work", trust: Verified })
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 33; cursor #6
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-79eTgi\work>
#1 Command Finished Verified bytes=0 text="cd 'ünï-本-'"/Verified exit=Code(1)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=152 ends_without_newline
     | cd 'ünï-本-'
     | cd : Cannot find path 'C:\Users\phili\AppData\Local\Temp\spa-79eTgi\work\ünï-本-' because it does not exist.
#3 Prompt Finished Verified bytes=417 ends_without_newline
     | 
     | At line:1 char:1
     | + cd 'ünï-本-'
     | + ~~~~~~~~~~~
     |     + CategoryInfo          : ObjectNotFound: (C:\Users\phili\...Tgi\work\ünï-本-:String) [Set-Location], ItemNotFoundE
     |    xception
     |     + FullyQualifiedErrorId : PathNotFound,Microsoft.PowerShell.Commands.SetLocationCommand
     | 
     | PS C:\Users\phili\AppData\Local\Temp\spa-79eTgi\work>
#4 Command Finished Verified bytes=0 text="echo grüße-本-"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=27
     | echo grüße-本-
#6 Prompt Active Verified bytes=73
     | grüße-本-
     | PS C:\Users\phili\AppData\Local\Temp\spa-79eTgi\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;1900;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS03OWVUZ2lcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-79eTgi\\work> \e[?25l\e]7711;<secret>;X;Y2QgJ8O8bsOvLeacrC0n\e\\\e[93mcd\e[m \e[36m'ünï-本-'\r\n\e[?25h\e[91mcd : Cannot find path 'C:\\Users\\phili\\AppData\\Local\\Temp\\spa-79eTgi\\work\\ünï-本-' because it does not exist.\e]7711;<secret>;E;1\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS03OWVUZ2lcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\e[m\e[91m\r\nAt line:1 char:1\e[m\e[K\e[91m\r\n+ cd 'ünï-本-'\e[m\e[K\e[91m\r\n+ ~~~~~~~~~~~\e[m\e[K\e[91m\r\n    + CategoryInfo          : ObjectNotFound: (C:\\Users\\phili\\...Tgi\\work\\ünï-本-:String) [Set-Location], ItemNotFoundE \r\n   xception\e[m\e[K\e[91m\r\n    + FullyQualifiedErrorId : PathNotFound,Microsoft.PowerShell.Commands.SetLocationCommand\e[m\e[K\e[91m\r\n \e[m\e[K\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-79eTgi\\work>\e[K\e[1C\e]7711;<secret>;X;ZWNobyBncsO8w59lLeacrC0\e\\\e[93mecho\e[m grüße-本-\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS03OWVUZ2lcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\grüße-本-\e[45X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-79eTgi\\work>
```

### `inbox::powershell::k_resize`

at the resize to 80x24 (43700 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1); then timed out (row limit) waiting for the prompt after the output

```text
check: at the resize to 80x24 (43700 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1)
check: at the resize to 160x40 (116404 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1)
check: at the resize to 100x30 (189186 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1)
step: timed out (row limit) waiting for the prompt after the output
document:
segmentation: Input depth 1 alt_screen false; size 100x30; revision 3613; cursor #1
#0 Prompt Finished Verified bytes=306387
     | k3961-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3962-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3963-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3964-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3965-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3966-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3967-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3968-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3969-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3970-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3971-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3972-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3973-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3974-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3975-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3976-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3977-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3978-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3979-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3980-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3981-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3982-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3983-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3984-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3985-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3986-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3987-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3988-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3989-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3990-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3991-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3992-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3993-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3994-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3995-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3996-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3997-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3998-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3999-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k4000-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     (3665 earlier rows not shown)
#1 Prompt Active Verified bytes=54
     | PS C:\Users\phili\AppData\Local\Temp\spa-kkuq8O\work>
stream tail: (303857 earlier bytes not shown) xyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3974-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3975-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3976-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3977-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3978-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3979-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3980-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3981-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3982-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3983-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3984-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3985-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3986-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3987-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3988-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3989-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3990-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3991-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3992-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3993-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3994-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3995-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3996-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3997-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3998-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3999-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk4000-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1ra3VxOE9cd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-kkuq8O\\work>
```

### `inbox::powershell::p_policy`

the probe of PSExecutionPolicyPreference printed ["PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \"[policy-env:$env:PSExecutionPolicyPreference]\"", "[policy-env:]"] in its output block, expected ["[policy-env:]"] (the session's environment itself is checked by name in every row)

```text
check: the probe of PSExecutionPolicyPreference printed ["PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \"[policy-env:$env:PSExecutionPolicyPreference]\"", "[policy-env:]"] in its output block, expected ["[policy-env:]"] (the session's environment itself is checked by name in every row)
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 45; cursor #9
#0 Prompt Finished Verified bytes=320
     | PS C:\Users\phili\AppData\Local\Temp\spa-zKO4dk\work> (Get-ExecutionPolicy -List | ForEach-Object { "$($_.Scope)=$($_.Ex
     | ecutionPolicy)" }) -join ','
#1 Command Finished Verified bytes=0 text="(Get-ExecutionPolicy -List | ForEach-Object { \"$($_.Scope)=$($_.ExecutionPolicy)\" }) -join ','"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=110 ends_without_newline
     | MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=RemoteSigned,LocalMachine=Undefined
#3 Prompt Finished Verified bytes=56 ends_without_newline
     | 
     | PS C:\Users\phili\AppData\Local\Temp\spa-zKO4dk\work>
#4 Command Finished Verified bytes=0 text="Get-ExecutionPolicy"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=0
#6 Prompt Finished Verified bytes=162 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-zKO4dk\work> Get-ExecutionPolicy
     | RemoteSigned
     | PS C:\Users\phili\AppData\Local\Temp\spa-zKO4dk\work>
#7 Command Finished Verified bytes=0 text="\"[policy-env:$env:PSExecutionPolicyPreference]\""/Verified exit=Code(0)/Verified
#8 TerminalOutput Finished Verified parent=#7 bytes=142
     | PS C:\Users\phili\AppData\Local\Temp\spa-zKO4dk\work> "[policy-env:$env:PSExecutionPolicyPreference]"
     | [policy-env:]
#9 Prompt Active Verified bytes=54
     | PS C:\Users\phili\AppData\Local\Temp\spa-zKO4dk\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\WINDOWS\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\a\e[?25h\e]7711;<secret>;H;powershell;28580;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS16S080ZGtcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> (\e[93mGet-ExecutionPolicy\e[m \e[90m-List\e[m | \e[93mForEach-Object\e[m { \e[36m"\e[m$(\e[92m$_\e[m.\e[97mScope\e[m)\e[36m=\e[m$(\e[92m$_\e[m.\e[97mEx\r\necutionPolicy\e[m)\e[36m"\e[m }) \e[90m-join\e[m \e[36m','\e[m\e[K\r\n\e[?25h\e]7711;<secret>;X;KEdldC1FeGVjdXRpb25Qb2xpY3kgLUxpc3QgfCBGb3JFYWNoLU9iamVjdCB7ICIkKCRfLlNjb3BlKT0kKCRfLkV4ZWN1dGlvblBvbGljeSkiIH0pIC1qb2luICcsJw\e\\MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=RemoteSigned,LocalMachine=Undefined\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS16S080ZGtcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \e]7711;<secret>;X;R2V0LUV4ZWN1dGlvblBvbGljeQ\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS16S080ZGtcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \e[93mGet-ExecutionPolicy\e[m\r\nRemoteSigned\e[61X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \e[19X\e]7711;<secret>;X;Iltwb2xpY3ktZW52OiRlbnY6UFNFeGVjdXRpb25Qb2xpY3lQcmVmZXJlbmNlXSI\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work> \e[36m"[policy-env:\e[92m$env:PSExecutionPolicyPreference\e[36m]"\e[m\r\n[policy-env:]\e[88X\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS16S080ZGtcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-zKO4dk\\work>
```

### `inbox::pwsh::a_boundaries`

echo first-out: output ["echo first-out"], expected ["first-out"] (and 2 more)

```text
check: echo first-out: output ["echo first-out"], expected ["first-out"]
check: echo second-out: output [], expected ["second-out"]
check: echo third-out: output [], expected ["third-out"]
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 43; cursor #9
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ti5g0s\work>
#1 Command Finished Verified bytes=0 text="echo first-out"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=30
     | echo first-out
#3 Prompt Finished Verified bytes=70 ends_without_newline
     | first-out
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ti5g0s\work>
#4 Command Finished Verified bytes=0 text="echo second-out"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=0
#6 Prompt Finished Verified bytes=159 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ti5g0s\work> echo second-out
     | second-out
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ti5g0s\work>
#7 Command Finished Verified bytes=0 text="echo third-out"/Verified exit=Code(0)/Verified
#8 TerminalOutput Finished Verified parent=#7 bytes=0
#9 Prompt Active Verified bytes=158
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ti5g0s\work> echo third-out
     | third-out
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ti5g0s\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;13024;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1UaTVnMHNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ti5g0s\\work> \e[?25l\e]7711;<secret>;X;ZWNobyBmaXJzdC1vdXQ\e\\\e[93mecho\e[m first-out\r\n\e[?25h\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1UaTVnMHNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\first-out\e[45X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ti5g0s\\work> \e]7711;<secret>;X;ZWNobyBzZWNvbmQtb3V0\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1UaTVnMHNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ti5g0s\\work> \e[93mecho\e[m second-out\r\nsecond-out\e[59X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ti5g0s\\work>\e[16X\e[1C\e]7711;<secret>;X;ZWNobyB0aGlyZC1vdXQ\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1UaTVnMHNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ti5g0s\\work> \e[93mecho\e[m third-out \r\nthird-out\e[60X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ti5g0s\\work>\e[16X\e[1C
```

### `inbox::pwsh::c_no_newline`

`nonl-abc` is in 1 rows (inside the command: false); expected exactly one, in its output (and 1 more)

```text
check: `nonl-abc` is in 1 rows (inside the command: false); expected exactly one, in its output
check: the block after the command is not a prompt of its own (Scenario F)
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 31; cursor #6
#0 Prompt Finished Verified bytes=114
     | PS C:\Users\phili\AppData\Local\Temp\spa-7pJi1Z\work> Write-Host -NoNewline nonl-abc
#1 Command Finished Verified bytes=0 text="Write-Host -NoNewline nonl-abc"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=0
#3 Prompt Finished Verified bytes=74 ends_without_newline
     | nonl-abc
     | PS C:\Users\phili\AppData\Local\Temp\spa-7pJi1Z\work>
#4 Command Finished Verified bytes=0 text="$null"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=0
#6 Prompt Active Verified bytes=142
     | PS C:\Users\phili\AppData\Local\Temp\spa-7pJi1Z\work> $null
     | PS C:\Users\phili\AppData\Local\Temp\spa-7pJi1Z\work>
     | 
     | 
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;11124;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS03cEppMVpcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-7pJi1Z\\work> \e[?25l\e[93mWrite-Host\e[m \e[90m-NoNewline\e[m nonl-abc\r\n\e[?25h\e]7711;<secret>;X;V3JpdGUtSG9zdCAtTm9OZXdsaW5lIG5vbmwtYWJj\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS03cEppMVpcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\nonl-abc\e[46X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-7pJi1Z\\work> \e[25l\e]7711;<secret>;X;JG51bGw\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS03cEppMVpcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-7pJi1Z\\work> \e[92m$null\e[m\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-7pJi1Z\\work>      \e[4;55H\e[?25h
```

### `inbox::pwsh::e_clear`

Clear-Host: no ScrollBlockToTop for a block after the clear (events []); §5.5 item 4 / ADR-021 §3 (and 1 more)

```text
check: Clear-Host: no ScrollBlockToTop for a block after the clear (events []); §5.5 item 4 / ADR-021 §3
check: cls: no ScrollBlockToTop for a block after the clear (events []); §5.5 item 4 / ADR-021 §3
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 48; cursor #9
#0 Prompt Finished Verified bytes=93
     | PS C:\Users\phili\AppData\Local\Temp\spa-hceJRy\work> echo before-clear
#1 Command Finished Verified bytes=0 text="echo before-clear"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=14
     | before-clear
#3 Prompt Finished Verified bytes=54 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-hceJRy\work>
#4 Command Finished Verified bytes=0 text="Clear-Host"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=201
#6 Prompt Finished Verified bytes=219 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-hceJRy\work>
#7 Command Finished Verified bytes=0 text="cls"/Verified exit=Code(0)/Verified
#8 TerminalOutput Finished Verified parent=#7 bytes=165
#9 Prompt Active Verified bytes=214
     | PS C:\Users\phili\AppData\Local\Temp\spa-hceJRy\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;19692;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1oY2VKUnlcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-hceJRy\\work> \e[?25l\e[93mecho\e[m before-clear\r\n\e[?25h\e]7711;<secret>;X;ZWNobyBiZWZvcmUtY2xlYXI\e\\before-clear\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1oY2VKUnlcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-hceJRy\\work> \e]7711;<secret>;X;Q2xlYXItSG9zdA\e\\\e[93mClear-Host\r\n\e[25l\e[m\e[H\e[?25h\e[25l\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1oY2VKUnlcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-hceJRy\\work>\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[1;55H\e[?25h\e[25l\e]7711;<secret>;X;Y2xz\e\\\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1oY2VKUnlcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-hceJRy\\work>\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[1;55H\e[?25h
```

### `inbox::pwsh::f_background`

echo after-bg: output ["echo after-bg"]

```text
check: echo after-bg: output ["echo after-bg"]
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 33; cursor #6
#0 Prompt Finished Verified bytes=290
     | PS C:\Users\phili\AppData\Local\Temp\spa-APQTES\work> Start-Process -NoNewWindow -FilePath $env:ComSpec -ArgumentList '/
     | d /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'
#1 Command Finished Verified bytes=0 text="Start-Process -NoNewWindow -FilePath $env:ComSpec -ArgumentList '/d /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=0
#3 Prompt Finished Verified bytes=68
     | PS C:\Users\phili\AppData\Local\Temp\spa-APQTES\work> bg-late
#4 Command Finished Verified bytes=0 text="echo after-bg"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=36
     | 
     | 
     |                                                       echo after-bg
#6 Prompt Active Verified bytes=69
     | after-bg
     | PS C:\Users\phili\AppData\Local\Temp\spa-APQTES\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;11464;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1BUFFURVNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-APQTES\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-APQTES\\work> \e[93mStart-Process\e[m \e[90m-NoNewWindow\e[m \e[90m-FilePath\e[m \e[92m$env:ComSpec\e[m \e[90m-ArgumentList\e[m \e[36m'/\r\nd /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'\e[m\e[K\r\n\e[?25h\e]7711;<secret>;X;U3RhcnQtUHJvY2VzcyAtTm9OZXdXaW5kb3cgLUZpbGVQYXRoICRlbnY6Q29tU3BlYyAtQXJndW1lbnRMaXN0ICcvZCAvYyBwaW5nIC1uIDIgMTI3LjAuMC4xID5udWwgJiBlY2hvIGJnLWxhdF5lJw\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1BUFFURVNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-APQTES\\work> bg-late\r\n\e[25l\e]7711;<secret>;X;ZWNobyBhZnRlci1iZw\e\\\e[93m\e[3;55Hecho\e[m after-bg\r\n\e[?25h\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1BUFFURVNcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\after-bg\e[46X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-APQTES\\work>
```

### `inbox::pwsh::h_less`

timed out (row limit) waiting for the program's alt screen

```text
step: timed out (row limit) waiting for the program's alt screen
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 17; cursor #2
#0 Prompt Finished Verified bytes=132
     | PS C:\Users\phili\AppData\Local\Temp\spa-38agrj\work> & 'C:\Program Files\Git\usr\bin\less.exe' lines.txt
#1 Command Active Verified bytes=0 text="& 'C:\\Program Files\\Git\\usr\\bin\\less.exe' lines.txt"/Verified
#2 TerminalOutput Active Verified parent=#1 bytes=464
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | 
     | line 1
     | line 2
     | line 3
     | line 4
     | line 5
     | line 6
     | line 7
     | line 8
     | line 9
     | line 10
     | line 11
     | line 12
     | line 13
     | line 14
     | line 15
     | line 16
     | line 17
     | line 18
     | line 19
     | line 20
     | line 21
     | line 22
     | line 23
     | line 24
     | line 25
     | line 26
     | line 27
     | line 28
     | line 29
     | lines.txt
     (19 earlier rows not shown)
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;16268;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS0zOGFncmpcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-38agrj\\work> \e[?25l& \e[36m'C:\\Program Files\\Git\\usr\\bin\\less.exe'\e[m lines.txt\r\n\e[?25h\e[25l\e]7711;<secret>;X;JiAnQzpcUHJvZ3JhbSBGaWxlc1xHaXRcdXNyXGJpblxsZXNzLmV4ZScgbGluZXMudHh0\e\\\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e[22;0;0t\e[30;1Hline 1\e[?25h\r\nline 2\r\nline 3\r\nline 4\r\nline 5\r\nline 6\r\nline 7\r\nline 8\r\nline 9\r\nline 10\r\nline 11\r\nline 12\r\nline 13\r\nline 14\r\nline 15\r\nline 16\r\nline 17\r\nline 18\r\nline 19\r\nline 20\r\nline 21\r\nline 22\r\nline 23\r\nline 24\r\nline 25\r\nline 26\r\nline 27\r\nline 28\r\nline 29\r\n\e[30m\e[47mlines.txt\e[m\e[K
```

### `inbox::pwsh::h_vim`

timed out (row limit) waiting for the program's alt screen

```text
step: timed out (row limit) waiting for the program's alt screen
document:
segmentation: Executing depth 1 alt_screen false; size 120x30; revision 17; cursor #2
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-N18vaF\work>
#1 Command Active Verified bytes=0 text="& 'C:\\Program Files\\Git\\usr\\bin\\vim.exe' -u NONE -i NONE -N -n"/Verified
#2 TerminalOutput Active Verified parent=#1 bytes=1036
     | m
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~                                                  VIM - Vi IMproved
     | ~
     | ~                                                   version 9.0.1403
     | ~                                               by Bram Moolenaar et al.
     | ~                                     Vim is open source and freely distributable
     | ~
     | ~                                            Help poor children in Uganda!
     | ~                                    type  :help iccf<Enter>       for information
     | ~
     | ~                                    type  :q<Enter>               to exit
     | ~                                    type  :help<Enter>  or  <F1>  for on-line help
     | ~                                    type  :help version9<Enter>   for version info
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
     | ~
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;13524;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1OMTh2YUZcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-N18vaF\\work> \e[?25l\e]7711;<secret>;X;JiAnQzpcUHJvZ3JhbSBGaWxlc1xHaXRcdXNyXGJpblx2aW0uZXhlJyAtdSBOT05FIC1pIE5PTkUgLU4gLW4\e\\& \e[36m'C:\\Program Files\\Git\\usr\\bin\\vim.exe'\e[m \e[90m-u\e[m NONE \e[90m-i\e[m NONE \e[90m-N\e[m \e[90m-n\r\n\e[?25h\e[25l\e[m\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[22;0;0t\e[?2004h\e[?1004h\e[22;2t\e[22;1t\e[25lm\e[>c\e[?4m\e[K\e[94m\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[50X\e[m\e[50CVIM - Vi IMproved\e[94m\e[K\r\n~\e[K\r\n~\e[51X\e[m\e[51Cversion 9.0.1403\e[94m\e[K\r\n~\e[47X\e[m\e[47Cby Bram Moolenaar et al.\e[94m\e[K\r\n~\e[37X\e[m\e[37CVim is open source and freely distributable\e[94m\e[K\r\n~\e[K\r\n~\e[44X\e[m\e[44CHelp poor children in Uganda!\e[94m\e[K\r\n~\e[36X\e[m\e[36Ctype  :help iccf\e[34m<Enter>\e[m       for information \e[94m\e[K\r\n~\e[K\r\n~\e[36X\e[m\e[36Ctype  :q\e[34m<Enter>\e[m               to exit\e[9X\e[94m\e[9C\e[K\r\n~\e[36X\e[m\e[36Ctype  :help\e[34m<Enter>\e[m  or  \e[34m<F1>\e[m  for on-line help\e[94m\e[K\r\n~\e[36X\e[m\e[36Ctype  :help version9\e[34m<Enter>\e[m   for version info\e[94m\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\r\n~\e[K\e[m\r\n\e[K\e[H\e[?25h
```

### `inbox::pwsh::j_multiline`

output ["<m1>"], expected <m1> and <m2>

```text
check: output ["<m1>"], expected <m1> and <m2>
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 20; cursor #3
#0 Prompt Finished Verified bytes=239
     | PS C:\Users\phili\AppData\Local\Temp\spa-bokaTN\work> foreach ($x in 'm1','m2') {
     | >> "<$x>"
     | >> }
#1 Command Finished Verified bytes=0 text="foreach ($x in 'm1','m2') {\n\"<$x>\"\n}"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=6
     | <m1>
#3 Prompt Active Verified bytes=65
     | <m2>
     | PS C:\Users\phili\AppData\Local\Temp\spa-bokaTN\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;31256;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1ib2thVE5cd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-bokaTN\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-bokaTN\\work> \e[92mforeach\e[m (\e[92m$x\e[m \e[92min\e[m \e[36m'm1'\e[90m,\e[36m'm2'\e[m) {\r\n>> \e[36m"<\e[92m$x\e[36m>"\e[m\e[72X\r\n>> }\e[77X\r\n\e[?25h\e]7711;<secret>;X;Zm9yZWFjaCAoJHggaW4gJ20xJywnbTInKSB7CiI8JHg-Igp9\e\\<m1>\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1ib2thVE5cd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\<m2>\e[50X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-bokaTN\\work>
```

### `inbox::pwsh::j_unicode`

output ["echo grüße-本-🚀"], expected ["grüße-本-🚀"]

```text
check: output ["echo grüße-本-🚀"], expected ["grüße-本-🚀"]
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 33; cursor #6
#0 Prompt Finished Verified bytes=60 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-f0q999\work>
#1 Command Finished Verified bytes=0 text="cd 'ünï-本-🚀'"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=40
     | cd 'ünï-本-🚀'
#3 Prompt Finished Verified bytes=72 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-f0q999\work\ünï-本-🚀>
#4 Command Finished Verified bytes=0 text="echo grüße-本-🚀"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=31
     | echo grüße-本-🚀
#6 Prompt Active Verified bytes=92
     | grüße-本-🚀
     | PS C:\Users\phili\AppData\Local\Temp\spa-f0q999\work\ünï-本-🚀>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;26960;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1mMHE5OTlcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-f0q999\\work> \e[?25l\e]7711;<secret>;X;Y2QgJ8O8bsOvLeacrC3wn5qAJw\e\\\e[93mcd\e[m \e[36m'ünï-本-🚀'\r\n\e[?25h\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1mMHE5OTlcd29ya1zDvG7Dry3mnKwt8J-agA\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\e[mPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-f0q999\\work\\ünï-本-🚀> \e]7711;<secret>;X;ZWNobyBncsO8w59lLeacrC3wn5qA\e\\\e[93mecho\e[m grüße-本-🚀\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1mMHE5OTlcd29ya1zDvG7Dry3mnKwt8J-agA\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\grüße-本-🚀\e[53X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-f0q999\\work\\ünï-本-🚀>
```

### `inbox::pwsh::k_resize`

at the resize to 80x24 (43689 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1); then timed out (row limit) waiting for the prompt after the output

```text
check: at the resize to 80x24 (43689 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1)
check: at the resize to 160x40 (116491 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1)
check: at the resize to 100x30 (189172 bytes read) the document did not show the command running: segmentation SegState { phase: Input, alt_screen: false, depth: 1 }, 1 prompts (before: 1)
step: timed out (row limit) waiting for the prompt after the output
document:
segmentation: Input depth 1 alt_screen false; size 100x30; revision 3541; cursor #1
#0 Prompt Finished Verified bytes=306373
     | k3961-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3962-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3963-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3964-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3965-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3966-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3967-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3968-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3969-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3970-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3971-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3972-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3973-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3974-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3975-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3976-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3977-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3978-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3979-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3980-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3981-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3982-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3983-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3984-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3985-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3986-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3987-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3988-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3989-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3990-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3991-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3992-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3993-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3994-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3995-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3996-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3997-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3998-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k3999-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     | k4000-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl
     (3666 earlier rows not shown)
#1 Prompt Active Verified bytes=54
     | PS C:\Users\phili\AppData\Local\Temp\spa-OvbSDC\work>
stream tail: (303817 earlier bytes not shown) xyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3974-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3975-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3976-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3977-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3978-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3979-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3980-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3981-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3982-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3983-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3984-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3985-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3986-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3987-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3988-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3989-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3990-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3991-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3992-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3993-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3994-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3995-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3996-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3997-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3998-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk3999-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\nk4000-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijkl    \r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1PdmJTRENcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-OvbSDC\\work>
```

### `inbox::pwsh::p_policy`

the probe of PSExecutionPolicyPreference printed ["\"[policy-env:$env:PSExecutionPolicyPreference]\""] in its output block, expected ["[policy-env:]"] (the session's environment itself is checked by name in every row)

```text
check: the probe of PSExecutionPolicyPreference printed ["\"[policy-env:$env:PSExecutionPolicyPreference]\""] in its output block, expected ["[policy-env:]"] (the session's environment itself is checked by name in every row)
document:
segmentation: Input depth 1 alt_screen false; size 120x30; revision 45; cursor #9
#0 Prompt Finished Verified bytes=304
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ut5urf\work> (Get-ExecutionPolicy -List | ForEach-Object { "$($_.Scope)=$($_.Ex
     | ecutionPolicy)" }) -join ','
#1 Command Finished Verified bytes=0 text="(Get-ExecutionPolicy -List | ForEach-Object { \"$($_.Scope)=$($_.ExecutionPolicy)\" }) -join ','"/Verified exit=Code(0)/Verified
#2 TerminalOutput Finished Verified parent=#1 bytes=112
     | MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=Undefined,LocalMachine=RemoteSigned
#3 Prompt Finished Verified bytes=54 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ut5urf\work>
#4 Command Finished Verified bytes=0 text="Get-ExecutionPolicy"/Verified exit=Code(0)/Verified
#5 TerminalOutput Finished Verified parent=#4 bytes=0
#6 Prompt Finished Verified bytes=165 ends_without_newline
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ut5urf\work> Get-ExecutionPolicy
     | RemoteSigned
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ut5urf\work>
#7 Command Finished Verified bytes=0 text="\"[policy-env:$env:PSExecutionPolicyPreference]\""/Verified exit=Code(0)/Verified
#8 TerminalOutput Finished Verified parent=#7 bytes=64
     | "[policy-env:$env:PSExecutionPolicyPreference]"
#9 Prompt Active Verified bytes=77
     | [policy-env:]
     | PS C:\Users\phili\AppData\Local\Temp\spa-Ut5urf\work>
stream tail: \e[2J\e[m\e[H\e]0;Administrator: C:\\Users\\phili\\.dotnet\\tools\\pwsh.exe\a\e[?25h\e]7711;<secret>;H;pwsh;26804;2;full;n=<secret>\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1VdDV1cmZcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ut5urf\\work> \e[?25l\e[HPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ut5urf\\work> (\e[93mGet-ExecutionPolicy\e[m \e[90m-List\e[m | \e[93mForEach-Object\e[m { \e[36m"\e[m$(\e[92m$_\e[m.Scope)\e[36m=\e[m$(\e[92m$_\e[m.Ex\r\necutionPolicy)\e[36m"\e[m }) \e[90m-join\e[m \e[36m','\e[m\e[K\r\n\e[?25h\e]7711;<secret>;X;KEdldC1FeGVjdXRpb25Qb2xpY3kgLUxpc3QgfCBGb3JFYWNoLU9iamVjdCB7ICIkKCRfLlNjb3BlKT0kKCRfLkV4ZWN1dGlvblBvbGljeSkiIH0pIC1qb2luICcsJw\e\\MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=Undefined,LocalMachine=RemoteSigned\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1VdDV1cmZcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\PS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ut5urf\\work> \e]7711;<secret>;X;R2V0LUV4ZWN1dGlvblBvbGljeQ\e\\\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1VdDV1cmZcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\rPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ut5urf\\work> \e[93mGet-ExecutionPolicy\e[m\r\nRemoteSigned\e[61X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ut5urf\\work>\e[20X\e[1C\e]7711;<secret>;X;Iltwb2xpY3ktZW52OiRlbnY6UFNFeGVjdXRpb25Qb2xpY3lQcmVmZXJlbmNlXSI\e\\\e[36m"[policy-env:\e[92m$env:PSExecutionPolicyPreference\e[36m]"\r\n\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;QzpcVXNlcnNccGhpbGlcQXBwRGF0YVxMb2NhbFxUZW1wXHNwYS1VdDV1cmZcd29yaw\e\\\e]7711;<secret>;P\e\\\e]7711;<secret>;I\e\\\e[m[policy-env:]\e[41X\r\nPS C:\\Users\\phili\\AppData\\Local\\Temp\\spa-Ut5urf\\work>
```

## Notes per row

- `inbox::bash::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `inbox::cmd::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `inbox::powershell::b_exit_status`: exits: `& $env:ComSpec /d /c exit 0 -> Some((Code(0), Verified)), & $env:ComSpec /d /c exit 1 -> Some((Code(1), Verified)), & $env:ComSpec /d /c exit 70000 -> Some((Code(70000), Verified)), no-such-command-spa -> Some((Code(1), Verified))`
- `inbox::powershell::c_no_newline`: ends_without_newline: `false (the shell wrote a line break before its end marker: true)`
- `inbox::powershell::e_clear`: clear_bytes.Clear-Host: `703 bytes, erase-display sequences [], starts \e]7711;<secret>;X;Q2xlYXItSG9zdA\e\\\e[93mClear-Host\r\n\e[25l\e[m\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K (128 more bytes)`; scroll_to_top.Clear-Host: `0 event(s)`; clear_bytes.cls: `673 bytes, erase-display sequences [], starts \e[25l\e]7711;<secret>;X;Y2xz\e\\\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e]7711 (116 more bytes)`; scroll_to_top.cls: `0 event(s)`
- `inbox::powershell::f_background`: background_kept_after_the_next_command: `1 row(s)`; background_block: `Prompt (parent false)`
- `inbox::powershell::g_nested`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `inbox::powershell::g_nested_cmd`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `inbox::powershell::j_multiline`: text: `foreach ($x in 'm1','m2') {\n"<$x>"\n}`
- `inbox::powershell::k_resize`: resizes: `80x24 at 43700 bytes (command running: false), 160x40 at 116404 bytes (command running: false), 100x30 at 189186 bytes (command running: false)`
- `inbox::powershell::p_policy`: policy_scopes: `MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=RemoteSigned,LocalMachine=Undefined`; policy_effective: ``
- `inbox::powershell::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `inbox::pwsh::b_exit_status`: exits: `& $env:ComSpec /d /c exit 0 -> Some((Code(0), Verified)), & $env:ComSpec /d /c exit 1 -> Some((Code(1), Verified)), & $env:ComSpec /d /c exit 70000 -> Some((Code(70000), Verified)), no-such-command-spa -> Some((Code(1), Verified))`
- `inbox::pwsh::c_no_newline`: ends_without_newline: `false (the shell wrote a line break before its end marker: true)`
- `inbox::pwsh::e_clear`: clear_bytes.Clear-Host: `714 bytes, erase-display sequences [], starts \e]7711;<secret>;X;Q2xlYXItSG9zdA\e\\\e[93mClear-Host\r\n\e[25l\e[m\e[H\e[?25h\e[25l\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[ (128 more bytes)`; scroll_to_top.Clear-Host: `0 event(s)`; clear_bytes.cls: `673 bytes, erase-display sequences [], starts \e[25l\e]7711;<secret>;X;Y2xz\e\\\e[H\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\r\n\e[K\e[H\e[?25h\e[25l\e]7711 (116 more bytes)`; scroll_to_top.cls: `0 event(s)`
- `inbox::pwsh::f_background`: background_kept_after_the_next_command: `1 row(s)`; background_block: `Prompt (parent false)`
- `inbox::pwsh::g_nested`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `inbox::pwsh::g_nested_cmd`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `inbox::pwsh::j_multiline`: text: `foreach ($x in 'm1','m2') {\n"<$x>"\n}`
- `inbox::pwsh::k_resize`: resizes: `80x24 at 43689 bytes (command running: false), 160x40 at 116491 bytes (command running: false), 100x30 at 189172 bytes (command running: false)`
- `inbox::pwsh::p_policy`: policy_scopes: `MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=Undefined,LocalMachine=RemoteSigned`; policy_effective: ``
- `inbox::pwsh::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `pinned::bash::b_exit_status`: exits: `true -> Some((Code(0), Verified)), false -> Some((Code(1), Verified)), (exit 255) -> Some((Code(255), Verified)), no-such-command-spa -> Some((Code(127), Verified))`
- `pinned::bash::c_no_newline`: ends_without_newline: `true (the shell wrote a line break before its end marker: false)`
- `pinned::bash::e_clear`: clear_bytes.clear: `417 bytes, erase-display sequences ["\\e[2J", "\\e[3J"], starts clear\r\n\e[?2004l\r\e]7711;<secret>;X;Y2xlYXI\e\\\e[6n\e[1;1H\e[H\e[2J\e[3J\e]7711;<secret>;E;0\e\\\e]7711;<secret>;W;L3RtcC9zcGEtbGRGSzhML3dvcms\e\\\e]7711;<secret>;P\e\\\e[6n\e[1;1H\e[?2004h\e]0;MINGW64:/tmp/spa-ldFK8L/wor (83 more bytes)`; scroll_to_top.clear: `1 event(s)`
- `pinned::bash::f_background`: background_kept_after_the_next_command: `1 row(s)`; background_block: `Prompt (parent false)`
- `pinned::bash::g_nested`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `pinned::bash::g_nested_cmd`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `pinned::bash::j_multiline`: text: `for x in m1 m2; do echo "<$x>"; done`
- `pinned::bash::k_resize`: resizes: `80x24 at 43816 bytes (command running: true), 160x40 at 116445 bytes (command running: true), 100x30 at 189172 bytes (command running: true)`; lines: `3000 found, 0 missing, 0 duplicated, 0 mangled, 0 outside`
- `pinned::bash::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `pinned::cmd::b_exit_status`: exits: `cmd /d /c exit 0 -> Some((Unknown, Unverified)), cmd /d /c exit 1 -> Some((Unknown, Unverified)), cmd /d /c exit 70000 -> Some((Unknown, Unverified)), no-such-command-spa -> Some((Unknown, Unverified))`
- `pinned::cmd::c_no_newline`: ends_without_newline: `false (the shell wrote a line break before its end marker: false)`
- `pinned::cmd::e_clear`: clear_bytes.cls: `318 bytes, erase-display sequences ["\\e[2J", "\\e[3J"], starts \e[5;51Hcls\e[5;54H\e[5;54H\r\n\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe - cls\e\\\e[H\e[2J\e[3J\e[1;1H\e]0;Administrator: C:\\WINDOWS\\system32\\cmd.exe\e\\\r\n\e]133;D;aid=cmd\e\\\e]133;A;aid=cmd\e\\\e]9;9;C:\\Users\\phil (118 more bytes)`; scroll_to_top.cls: `1 event(s)`
- `pinned::cmd::f_background`: background_kept_after_the_next_command: `1 row(s)`; background_block: `TerminalOutput (parent true)`
- `pinned::cmd::g_nested`: inner_blocks: `TerminalOutput/Unverified Prompt/Unverified Prompt/Unverified`
- `pinned::cmd::g_nested_cmd`: inner_blocks: `TerminalOutput/Unverified Prompt/Unverified Prompt/Unverified`
- `pinned::cmd::k_resize`: resizes: `80x24 at 43807 bytes (command running: true), 160x40 at 116464 bytes (command running: true), 100x30 at 189372 bytes (command running: true)`; lines: `3000 found, 0 missing, 0 duplicated, 0 mangled, 0 outside`
- `pinned::cmd::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `pinned::powershell::b_exit_status`: exits: `& $env:ComSpec /d /c exit 0 -> Some((Code(0), Verified)), & $env:ComSpec /d /c exit 1 -> Some((Code(1), Verified)), & $env:ComSpec /d /c exit 70000 -> Some((Code(70000), Verified)), no-such-command-spa -> Some((Code(1), Verified))`
- `pinned::powershell::c_no_newline`: ends_without_newline: `false (the shell wrote a line break before its end marker: true)`
- `pinned::powershell::e_clear`: clear_bytes.Clear-Host: `913 bytes, erase-display sequences ["\\e[2J", "\\e[3J"], starts \e[?25l\e[1;55H\e[93mC\e[37m\e[40m\e[0m\e[1;56H\e[?25h\e[?25l\e[1;55H\e[93mCl\e[37m\e[40m\e[0m\e[1;57H\e[?25h\e[?25l\e[1;55H\e[93mCle\e[37m\e[40m\e[0m\e[1;58H\e[?25h\e[?25l\e[1;55H\e[93mClea\e[37m\e[40m\e[0m\e[1;59H\e[?25h\e[?25l\e[1; (200 more bytes)`; scroll_to_top.Clear-Host: `1 event(s)`; clear_bytes.cls: `539 bytes, erase-display sequences ["\\e[2J", "\\e[3J"], starts \e[?25l\e[1;55H\e[93mc\e[37m\e[40m\e[0m\e[1;56H\e[?25h\e[?25l\e[1;55H\e[93mcl\e[37m\e[40m\e[0m\e[1;57H\e[?25h\e[?25l\e[1;55H\e[93mcls\e[37m\e[40m\e[0m\e[1;58H\e[?25h\e[2;1H\e]7711;<secret>;X;Y2xz\e\\\e[6n\e[1;1H\e[1;1H\e[H\e[2J\e[3J\e[ (131 more bytes)`; scroll_to_top.cls: `1 event(s)`
- `pinned::powershell::f_background`: background_kept_after_the_next_command: `0 row(s)`; background_block: `Prompt (parent false)`
- `pinned::powershell::g_nested`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `pinned::powershell::g_nested_cmd`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `pinned::powershell::j_multiline`: text: `foreach ($x in 'm1','m2') {\n"<$x>"\n}`
- `pinned::powershell::k_resize`: resizes: `80x24 at 44247 bytes (command running: true), 160x40 at 116571 bytes (command running: true), 100x30 at 189189 bytes (command running: true)`; lines: `3000 found, 0 missing, 0 duplicated, 0 mangled, 0 outside`
- `pinned::powershell::p_policy`: policy_scopes: `MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=RemoteSigned,LocalMachine=Undefined`; policy_effective: `RemoteSigned`
- `pinned::powershell::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`
- `pinned::pwsh::b_exit_status`: exits: `& $env:ComSpec /d /c exit 0 -> Some((Code(0), Verified)), & $env:ComSpec /d /c exit 1 -> Some((Code(1), Verified)), & $env:ComSpec /d /c exit 70000 -> Some((Code(70000), Verified)), no-such-command-spa -> Some((Code(1), Verified))`
- `pinned::pwsh::c_no_newline`: ends_without_newline: `false (the shell wrote a line break before its end marker: true)`
- `pinned::pwsh::e_clear`: clear_bytes.Clear-Host: `8787 bytes, erase-display sequences ["\\e[2J", "\\e[3J"], starts \e[?25l\e[1;55H\e[0m\e[93mC\e[39;49m\e[0m\e[1;56H\e[?25h\e[?25l\e[1;55H\e[0m\e[93mCl\e[39;49m\e[0m\e[1;57H\e[?25h\e[?25l\e[1;55H\e[0m\e[93mCle\e[39;49m\e[0m\e[1;58H\e[?25h\e[?25l\e[1;55H\e[0m\e[93mClea\e[39;49m\e[0m\e[1;59H\e[?25h\e[ (200 more bytes)`; scroll_to_top.Clear-Host: `1 event(s)`; clear_bytes.cls: `8457 bytes, erase-display sequences ["\\e[2J", "\\e[3J"], starts \e[?25l\e[1;55H\e[0m\e[93mc\e[0m\e[97;2;3mlear-Host\e[0m\e[39;49m\e[0m\e[1;56H\e[?25h\e[?25l\e[1;55H\e[0m\e[93mcl\e[0m\e[97;2;3mear-Host\e[0m\e[39;49m\e[0m\e[1;57H\e[?25h\e[?25l\e[1;55H\e[0m\e[93mcls\e[39;49m       \e[0m\e[1;58H\e (176 more bytes)`; scroll_to_top.cls: `1 event(s)`
- `pinned::pwsh::f_background`: background_kept_after_the_next_command: `0 row(s)`; background_block: `Prompt (parent false)`
- `pinned::pwsh::g_nested`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `pinned::pwsh::g_nested_cmd`: inner_blocks: `TerminalOutput/Verified Prompt/Unverified Prompt/Unverified`
- `pinned::pwsh::j_multiline`: text: `foreach ($x in 'm1','m2') {\n"<$x>"\n}`
- `pinned::pwsh::k_resize`: resizes: `80x24 at 44116 bytes (command running: true), 160x40 at 116734 bytes (command running: true), 100x30 at 189352 bytes (command running: true)`; lines: `3000 found, 0 missing, 0 duplicated, 0 mangled, 0 outside`
- `pinned::pwsh::p_policy`: policy_scopes: `MachinePolicy=Undefined,UserPolicy=Undefined,Process=Undefined,CurrentUser=Undefined,LocalMachine=RemoteSigned`; policy_effective: `RemoteSigned`
- `pinned::pwsh::z_plain`: launch: `Some(Plain(NotAvailable))`; blocks: `1`

## Process proof

132 rows started a session; 132 of them ended with every started process proven gone (through the handle taken at its start: process id, image, creation not before the start) and with an empty session job.


Example (`inbox::bash::a_boundaries`): end Exited(Signaled(9)), processes_at_end Some(0); pid 18600: image and creation time proven, exited (-531936948); clean

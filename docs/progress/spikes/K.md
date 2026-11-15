# Spike K — kernel loops, the kernel channel, and the kernel contract suite

Spec: §3.3, §4.1–§4.10, §5.2–§5.3, §5.8 item 4, §6.7, §12.1–§12.3, §13.1 rule 5, §15.1, §16
F-003/F-004/F-010/F-041, §19.1 D-02, §19.2 Spike K, §20 · Work package M0-04 · Code:
`crates/console-kernel` (messages, markers, tokens, bootstrap plans, scripts in
`src/scripts/`), suite `crates/console-kernel/tests/contract/`; inherited pipe ends in
`crates/console-pty` (`Pty::spawn_inheriting`, `Pty::hand_over`, `InheritedPipe::claim`; contract
tests `tests/contract/inherit.rs`).

**Status: Windows part done; Linux part pending** (bash, zsh, fish, pwsh on Linux need EC2
through `cargo xtask remote`, not yet announced). Everything marked "pending" below has not run.

## Results per shell

| Shell (this PC) | Level | Mechanism | Contract suite | M-05 submit → running (30 runs) |
|---|---|---|---|---|
| PowerShell 7.5.13 (.NET tool; PSReadLine 2.3.6) | **Full** | `-NoLogo -NoExit -Command <inline kernel>`; the kernel replaces `PSConsoleHostReadLine` and `prompt` | 22 tests: 21 run and pass, 1 of them pinning a known gap (PSReadLine history); `exec` n/a | p50 0.31–0.40 ms, p95 0.44–0.74 ms (three runs) |
| Windows PowerShell 5.1.19041 (PSReadLine 2.0.0) | **Full** | same text | same as PowerShell 7 | p50 0.73–0.97 ms, p95 0.85–1.21 ms (three runs) |
| Git Bash 5.2.15 (MSYS2) | **Prompt** | none: MSYS2 cannot open the channel (below) | Full-level suite skipped; `kernel.bash` exercised through a test-only relay: 20 of 21 pass (below) | p50 21.8 ms, p95 23.0 ms through the test relay (two extra MSYS2 pipe crossings; not representative of bash) |
| bash, zsh, fish, pwsh on Linux | pending | `--rcfile` loop (bash), `ZDOTDIR` chain + `zle-line-init` (zsh), `vendor_conf.d` + `fish_prompt` event (fish), PowerShell text (pwsh) | pending (EC2) | pending |
| cmd.exe | Prompt (by spec; out of scope) | — | — | — |

Conditions: Windows 10 Home 22H2 (build 19045), 12 cores, in use by a person and by other
agents' builds at the same time, so every time here is **indicative only**. Every session ran
through the pinned ConPTY 1.25.261109001 with the harness answering the console host's two
blocking queries with fixed replies (`CSI 6 n` → `CSI 1;1R`, DA1 `CSI c` → `CSI ? 1;2 c`; spec
§5.1, E1 §3), because the harness has no emulator. The test processes ran **elevated** (the
agent session is elevated; the session title shows `Administrator:`); the product never runs
elevated (§12.4). PowerShell ran under the machine's real execution policy (LocalMachine
`RemoteSigned`; the agent's process-scope `Bypass` was removed from every child's environment)
and under Microsoft Defender's configuration as it is: **no detection** in
`Get-MpThreatDetection` (8-hour window, read after the last run) after about 150 PowerShell
sessions with the kernel, plus the old-integration sessions of the dependents' suites. No process
of the tests was left running (checked by command line).

Sessions are hermetic (`HOME`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `HISTFILE` in a fresh
temporary directory, with the test's own profile or rc file) except `real_configuration_starts`,
which starts each PowerShell with the machine user's real profile and configuration, waits for
the kernel's hello, and ends the session without running a command (so no history file is
written).

## Contract suite (spec §15.1, §4.4 items 1–9)

One suite (`tests/contract/suite.rs`), instantiated per shell; a missing shell or backend prints
`SKIP` and passes. Windows result: `cargo nextest run -p console-kernel -p console-pty` → 360
tests, 360 passed (PowerShell 7 and 5.1 each 22 contract tests with real sessions; the MSYS2
evidence test; bash, zsh, fish and the test-relay instance skip on Windows by default).

**bash through the test relay** (column 5): to exercise `kernel.bash` before Linux is
available, the suite can run it on Git Bash with the channel carried by a test-only native relay
(`pty-fixture relay`, started by bash as a coprocess; set `CK_TEST_RELAY_FIXTURE` to a copy of
the fixture). This is **not a product path** (Git Bash is Prompt level, see below) and its
numbers include the relay's hop; it is evidence that the bash loop's logic works on bash 5.2:
20 of 21 pass. Running it found two bugs in `kernel.bash` (finding 6).

| Test | Spec | pwsh 7.5 | PS 5.1 | bash (test relay) |
|---|---|---|---|---|
| startup_output_and_profiles: profile output lands before the hello marker, its definitions work | §4.4.7, §4.1 | pass | pass | pass |
| markers_enclose_exactly_the_output; nothing visible between runs; the prompt (`CKPROMPT`) never drawn | §4.4.2–3, §4.5.1 | pass | pass | pass |
| definitions_persist_across_runs (variable, function, alias) | §4.4.1 | pass | pass | pass |
| directory_and_environment_persist (`dir é 日本`, env var seen by a child) | §4.1 | pass | pass | pass (after fix, finding 6) |
| exit_statuses: 0; native 3 and 5; builtin failure 1, not a stale native code | §4.4.3 | pass | pass | pass |
| type_ahead_is_discarded_and_counted | §4.4.4 | pass | pass | **fail**: typed text never ran, but only 1 of 15 bytes counted under MSYS2 |
| interrupt_returns_to_the_loop_with_state_intact (shell builtin and a program) | §4.4.5 | pass (run ends 7–22 ms after Ctrl-C) | pass (6–14 ms) | pass (15 ms; exit 0 reported under MSYS2) |
| exit_ends_the_session (`exit 7` → process exit 7, channel ends) | §4.4.6 | pass | pass | pass (status 7; end of channel not observable through the relay) |
| exec_ends_the_session (`exec sh -c 'exit 5'`) | §4.4.6 | n/a | n/a | pass (status 5) |
| completion_through_the_shells_system (`TabExpansion2`; bash programmable completion) | §4.8, F-010 | pass | pass | pass (`complete -F`; 40–44 ms incl. relay) |
| history: runs and `add-history` in the shell's own history | §4.8 | pass (engine history) | pass | pass |
| known_gap_psreadline_history_is_not_updated | §3.3 | gap pinned | gap pinned | n/a |
| background_output_belongs_to_no_run | §4.5.2, Scenario G | pass | pass | pass |
| multi_line_commands | §15.1 | pass | pass | pass |
| nothing_secret_in_environments_or_command_lines | §4.4.8 | pass | pass | pass |
| a_marker_with_a_wrong_token_is_no_boundary | §4.3 | pass | pass | pass |
| programs_the_shell_starts_and_the_channel: after the shell exits, its end of the pipe from it ends and writing to it fails while a program it started runs | §4.3 | pass (rebind) | pass (rebind) | gap seen (relay artefact) |
| programs_cannot_reach_the_channel: probe of every handle number the channel had, from a program a run starts and from one the profile started | §4.3 | pass | pass | n/a |
| code_page_is_utf8_in_every_run (`chcp 437` in one run; UTF-8 intact in the next) | §5.8.4 | pass | pass | n/a |
| optional_requests (`is-complete`, `render-prompt`) | §4.3, F-041 | pass | pass | pass (`${PS1@P}`) |
| real_configuration_starts | §4.4.9 | pass | pass | pass |
| m05_submit_to_running | M-05 | see table above | see table above | see table above |

`code_page_is_utf8_in_every_run` was checked against the kernel without the per-run reset: it
fails with `ck-├⌐-Γ£ô-µùÑ` (E1's mojibake), so it tests what it claims.

Completion latency (F-010, deadline 150 ms): PowerShell 7 first request 0.58–1.13 s, then 22–33
ms; Windows PowerShell 5.1 first 1.0–1.3 s, then 17–18 ms. **The first completion of a session
misses the deadline** (PowerShell loads its completion machinery on first use).

## Mechanism per shell

### PowerShell 7 and Windows PowerShell 5.1: Full

* **Start:** `<pwsh|powershell> [kept user switches] -NoLogo -NoExit -Command <text>`, where the
  text is `kernel.ps1` without comment lines (about 9 KB). No `-NoProfile`, no policy switch,
  no encoded command, no file: PowerShell loads the profiles itself, then runs the text. A
  script file would not run under `Restricted`; an inline `-Command` text did under
  `Restricted` in the archived M1-06 evidence (`docs/progress/archive-v1/spikes/M1-06-shells.md`
  §2.1). Here it ran under the machine's `RemoteSigned` only.
* **Channel:** two anonymous pipe handles inherited through `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`;
  their numbers in `CONSOLE_KERNEL_CHANNEL`, which the text removes from the environment first;
  opened with `[System.IO.Pipes.AnonymousPipeClientStream]`. Right after `hello` the kernel moves
  to a second pair of pipes the host placed into its process **not inheritable** (k0 `rebind`,
  below) and disposes the first streams, which closes the inherited handles.
* **Loop:** PowerShell's own console-host input loop calls the function
  `PSConsoleHostReadLine` for each command line (the hook PSReadLine uses). The kernel defines it
  to serve the channel and return the text of the next `Run`; PowerShell then executes that text
  **exactly as a typed line**: global scope, engine history, `$?`/`$LASTEXITCODE`, parse errors,
  and Ctrl-C stopping only that line. No `Invoke-Expression`, no nested PowerShell object.
* **Markers:** the start marker is written by `PSConsoleHostReadLine` right before it returns;
  the end marker is the return value of the kernel's `prompt` function, which the console host
  writes right after the run's output (an empty prompt would make the host print `PS>`). Exit
  status: 0 if `$?`; else `$LASTEXITCODE` if a native program ran in the line and failed (a
  changed object reference, so a stale code is never reused); else 1.
* **Idle:** `[Console]::TreatControlCAsInput` is on while the kernel waits (as at a PSReadLine
  prompt), off during a run. The read of the channel stays pending across a stopped call.
* **Type-ahead:** drained with `[Console]::KeyAvailable`/`ReadKey($true)` right before the start
  marker; counted as the UTF-8 length of the characters the console delivers (keys without a
  character, such as arrows, count 0).
* **Code page:** input and output code page 65001 set at start and again before every run
  (E1 §4: a session starts on the OEM page; a program that switches it leaves it switched).
* **If a run replaces `prompt`** (a prompt theme's init): its text is written once, the kernel
  ends the run without an exit status and takes `prompt` back (the theme's prompt is kept for
  `render-prompt`).

### bash: Full on POSIX (pending on Linux), Prompt for Git Bash

* **Start:** `bash --rcfile <dir>/kernel.bash -i` (login shells: `CONSOLE_KERNEL_LOGIN=1`, and
  the file loads `/etc/profile` and the first of `~/.bash_profile`, `~/.bash_login`, `~/.profile`,
  because bash ignores `--rcfile` for a login shell).
* **Channel:** the inherited descriptors are moved to 62 and 63; the user's startup files and
  every run execute with both closed (`… 62<&- 63>&-`: bash saves them close-on-exec and restores
  them afterwards), so no program the shell starts inherits them.
* **Loop:** `PROMPT_COMMAND` holds a top-level loop (`while :; do while __ck_next "$?"; do
  builtin eval -- "$__ck_text" 62<&- 63>&-; done; done`). bash runs `PROMPT_COMMAND` at the top
  level, so the text runs in the global scope. On Ctrl-C bash abandons the command, returns to its
  read loop, and runs `PROMPT_COMMAND` again: the loop is re-entered and ends the interrupted run
  first (`$?` is 130). Readline never runs; `PS1` is never drawn. A `break` in a run leaves only
  the inner loop.
* **History:** history expansion as for a typed line (`history -p`, the expanded line echoed as
  bash does; an expansion error is shown and nothing runs), then `history -s` (honouring
  `ignorespace`).
* **The user's `PROMPT_COMMAND`** entries run after each run with `$?` set, before the end marker
  (their output, for example direnv's, belongs to the run, as it would appear before the next
  prompt); a run that sets `PROMPT_COMMAND` has its value taken over as a user entry.
* **Type-ahead:** `read -r -s -N 4096 -t 0.001` in a loop (non-canonical, no echo), bytes counted
  under `LC_ALL=C`.
* **Git Bash (MSYS2): Prompt level.** Evidence (`msys::git_bash_and_inherited_handles`): inside
  MSYS2 bash only descriptors 0–2 exist; reading the inherited handle's number as a descriptor
  fails with "Bad file descriptor"; a native program that bash starts *does* inherit both
  handles (`INH:0101`). So bash could reach the channel only through a native relay process, and
  bash talks to any other process only through MSYS2 pipes, which MSYS2 implements as Windows
  **named** pipes. Spec §4.3 forbids a named endpoint, so Git Bash runs at Prompt level (like
  cmd.exe). The same holds for zsh and fish built for MSYS2/Cygwin. The plan refuses POSIX shells
  on a Windows host. (The relay alternative was rejected by the lead: MSYS2 pipes are named
  pipes, spec §4.3. Accepted: Prompt level; a §13.6 entry is proposed to the product owner.)

### zsh and fish: written, pending (EC2)

* **zsh:** `ZDOTDIR=<dir>/zsh` with `.zshenv`, `.zprofile`, `.zshrc`, `.zlogin` that each load the
  user's file of the same name and keep `ZDOTDIR` on Console's directory until the first prompt.
  `.zshenv` opens the channel first, as close-on-exec descriptors (`zsh/system` `sysopen`). zsh has
  no hook at the top level, so the loop drives ZLE: `zle-line-init` waits for the next `Run`, sets
  `BUFFER` and accepts it; zsh then executes it as typed (history, history expansion, aliases,
  global scope). `preexec` writes the start marker, the last `precmd` the end marker. Expected
  difference (to verify): ZLE redraws the accepted buffer, so the command text appears between
  runs.
* **fish:** `vendor_conf.d` file through `XDG_DATA_DIRS` (restored at once); the `fish_prompt`
  event waits for the next `Run`, puts it on the command line and executes it; `fish_preexec` and
  `fish_postexec` write the markers. Expected gaps: fish cannot make the inherited descriptors
  close-on-exec, and its `read` has no timeout, so type-ahead is not discarded.
* **fish and the channel (lead's question, answered from fish's documented semantics, not run
  here):** fish has no `exec` redirections and no way to set close-on-exec, so the inherited
  descriptors stay open in fish and every program it starts inherits them. A redirection on a
  block, `begin; …; end N<&- M>&-` with the literal numbers, closes them for every command of the
  block, external programs included (fish applies a block's redirections to its commands' I/O,
  and the descriptors stay open in fish itself for the kernel's own reads). Costs, to verify on
  EC2: the command line becomes the wrapped text, so fish's history records the wrapper unless
  the kernel replaces the entry; `set -l` in the run becomes local to the block (typed at a
  prompt it is local to the top level); a `return`/`break` behaves as inside a block. Contract
  tests that decide it: `programs_cannot_reach_the_channel` (POSIX branch: a program started by a
  run and one started by `config.fish` probe the inherited numbers; today the test pins `live`
  for fish as the known gap) and `programs_the_shell_starts_and_the_channel` (the host's end).
  If the wrapping works without visible cost, fish stays Full; otherwise fish's gap is listed
  like Windows' was, or fish runs at Prompt level.

## The kernel channel contract (k0)

* **Transport:** two anonymous pipes created by the session host before the shell starts
  (`console_pty::anonymous_pipe`: `CreatePipe` / `pipe2`), the shell's ends inherited and nothing
  else (`Pty::spawn_inheriting`); never a named endpoint. Their numbers in
  `CONSOLE_KERNEL_CHANNEL=<from host>,<to host>`.
* **Rebind (Windows, part of k0):** an inherited handle stays inheritable in the shell, and .NET
  starts every program with handle inheritance, so without this every program the shell or its
  profile starts would hold the channel. Sequence: the kernel sends `hello … PID` and `ready` on
  the first channel (nothing else ever goes there); the host creates a second pair of pipes and
  hands the shell's ends to process `PID` **not inheritable** (`Pty::hand_over`: `DuplicateHandle`
  into a process it opens only if `IsProcessInJob` says it is in the session's Job Object), then
  sends `rebind <from> <to>` and **nothing else** until the kernel answers `rebound` on the new
  channel; the kernel disposes the first streams (closing the inherited handles); the host closes
  its ends of the first pipes. Whatever still holds an inherited handle (a program a profile
  started, a launcher) holds a dead pipe. POSIX kernels never get `rebind` (they close the
  descriptors for every program instead).
* **Framing:** one message per line, LF-terminated, at most 1 MiB *(tunable)*; first word names the
  message, fields separated by one space; later versions only append fields (receivers ignore
  extra fields and unknown messages).
* **Text fields:** `=` followed by percent-encoded text. Hosts encode everything outside
  `A–Z a–z 0–9 - . _ ~` (fish's decoder needs ASCII); shells must encode `%`, space, LF, CR. Why:
  every shell decodes it with what it has (`[Uri]::UnescapeDataString`; `printf %b` after `%`→`\x`
  in bash and zsh; `string unescape --style=url` in fish) and encodes it with a few substitutions;
  JSON would need a parser in bash, and length-prefixed raw text would need byte-exact reads that
  bash 3/zsh/fish do not share. The leading `=` keeps a field non-empty for shells that split on
  runs of spaces.
* **Messages:** see `crates/console-kernel/src/message.rs` (host → shell `init`, `rebind`, `run`,
  `complete`, `is-complete`, `add-history`, `render-prompt`; shell → host `hello` (with the
  kernel's process id), `rebound`, `ready`, `finished`, `completions`, `completeness`, `prompt`).
* **Markers:** `ESC ] 7711 ; H;TOKEN ESC \` (hello), `… S;RUN_ID;TOKEN;DISCARDED …` (start),
  `… E;RUN_ID;TOKEN;EXIT …` (end); printable ASCII, about 100 bytes, each written with one write
  of its own (E1 rank 1; BEL accepted by a scanner). 7711 is the number ADR-008 chose and checked
  against the OSC numbers of the major terminals (taken: 7, 8, 9, 52, 133, 633, 777, 1337, 5522,
  7770, 7777); not re-checked online in this WP.
* **Tokens:** 128 bits from the OS random source, 32 lower-case hex digits, single use (one per
  run, one for hello), only over the channel; compared in constant time.

## Findings

1. **Full level works for both PowerShells on Windows** through PowerShell's own input loop,
   under the machine's execution policy and Defender, with profiles loading normally. D-02 holds
   for PowerShell.
2. **The channel was inherited by programs a Windows shell starts; k0 `rebind` closes that.**
   The handles stay inheritable in the shell (inherited handles keep the flag), and .NET's
   `Process.Start` (and MSYS2) start every program with handle inheritance; PowerShell cannot
   clear the flag without P/Invoke. Before the rebind (round 1, and with the rebind disabled as a
   negative check) the host's end of the pipe from the shell stayed open, and writing to the
   shell succeeded, while a program the shell started ran. With the rebind (both PowerShells):
   * `programs_the_shell_starts_and_the_channel`: after `exit`, while a `ping` the shell started
     still runs, the host's pipe from the shell ends within 12–16 µs and writing to the shell
     fails (no other reader or writer).
   * `programs_cannot_reach_the_channel`: a probe started by the profile (before `hello`, while
     the handles were inheritable) reports `dead dead absent absent` for the inherited and the
     new handle numbers (it holds the inherited ends, but their pipes have no other end); a probe
     started by a run reports `absent` for all four.
   * Both tests fail without the rebind. No Defender detection.
   * **The kernel is not always the process the host started:** with PowerShell installed as a
     .NET tool, the host starts a launcher and the shell is its child (measured: started 12376,
     kernel 32360). Hence `hello` carries the kernel's process id and `Pty::hand_over` accepts any
     process of the session's Job Object, checked on the opened process (`IsProcessInJob`), so a
     reused process id cannot name an outside process. Windows PowerShell runs in the started
     process.
3. **Known gap — PSReadLine's history** (its file, read by other terminals' up-arrow) gets neither
   the runs nor `add-history`: PSReadLine creates its history only inside its own `ReadLine`,
   which the kernel replaces, and `AddToHistory`/`GetHistoryItems` throw until then. Engine
   history (`Get-History`) has every run. Follow-up (M1, lead's decision): the kernel appends to
   `(Get-PSReadLineOption).HistorySavePath` itself, with PSReadLine's file format and its file
   mutex (to be read from PSReadLine's source, BSD-2-Clause), tested only on EC2 or with a
   test-local `HistorySavePath`. No test on this PC touches the machine user's history file: every
   session that runs a command is hermetic, and the real-configuration session runs none.
4. **The first completion misses the 150 ms deadline** (0.6–1.3 s); later ones take 17–33 ms.
   Follow-up: the host sends one warm-up `complete` after `hello`.
5. **UTF-8 code page (spec §5.8 item 4) is the kernel's job**, not the session host's: only a
   process attached to the console can set it, and a program can switch it for good. The
   PowerShell kernel sets it before every run; startup output of profiles still runs on the OEM
   page (before the kernel exists). For Prompt-level and Raw-level sessions the session engine
   needs another attached process to set it (cmd's `PROMPT`/init file as today; Raw: a small
   helper started first) — a session-engine decision.
6. **Two bash rules the first `kernel.bash` broke** (found when it first ran, through the test
   relay; fixed): only a command named `exec` keeps its redirections (`builtin exec` undoes them,
   so the channel was closed again at once), and `builtin local s=$1` splits `$1` into words
   (plain `local` does not), which cut every path with a space. Both are documented in the file.
7. **Under MSYS2 a Ctrl-C reaches bash itself** (the Windows console has no POSIX foreground
   process group): the run ends and the loop is re-entered as designed, but `$?` is 0, not 130.
   The host classifies the run as Interrupted because it sent the interrupt (§3.4), not from the
   status. Also under MSYS2 the type-ahead read counted 1 of 15 typed bytes (nothing ran). Both on
   a Prompt-level shell; the Linux behaviour is pending.
8. **Startup output needs an in-band boundary.** The channel and the terminal are two streams; a
   `hello` on the channel arrives before the profile's last bytes have crossed ConPTY. Hence the
   `init` message and the hello marker (deviation below).

## Known differences from typing at a prompt

* **PowerShell:** a run that replaces `prompt` ends without an exit status once; the debugger's
  nested prompt (`[DBG]:`) would read debugger commands from the next `Run`; Ctrl-C arriving in the
  instant between a run's end and the kernel's idle state is not covered; PSReadLine features that
  act while typing (predictions, key handlers) do not apply (Console's editor replaces them);
  PSReadLine history gap (finding 3).
* **bash:** `$_`, `$LINENO`, and `BASH_COMMAND` reflect the loop; a user DEBUG trap also fires
  for the loop's own two commands per run (`bash-preexec` still sees the right command, from
  history); `PS0` is never shown; `HISTCONTROL=ignoredups`/`erasedups` and `HISTIGNORE` are not
  applied (`ignorespace` is); `break 2` in a run would leave the loop; bash runs `PROMPT_COMMAND`
  with `interactive` cleared internally (no "There are stopped jobs" warning on `exit`); when bash
  prints job notifications ("[1]+ Done") inside the loop was not observed (no test; EC2).
* **zsh, fish:** pending.

## Deviations from the spec text (proposed for the spec and the ADR)

1. **`init { token }` (host → shell) and the in-band hello marker** are added (§4.3 lists
   neither): without them the end of the start-up output (§4.4 item 7) cannot be found at its
   byte position (finding 8).
2. **History:** the kernel adds each `Run`'s text to the shell's history itself, as typed input
   would be (bash: after history expansion, which needs the add to follow the expansion).
   `AddHistory` (§4.8) stays for text that is not run; the host must not send it for a `Run`.
3. **Type-ahead (§4.4 item 4)** is discarded right before the next run's start marker and its
   byte count travels in that marker. Contract for the host: write a run's live input only after
   its start marker; everything in the terminal's input before it is type-ahead.
4. **`Complete`** carries the text before and after the cursor instead of a cursor index (each
   shell counts positions in its own units); `Completions` returns the replaced text, not a range.
5. **`env_delta`** (`Ready`, `Finished`) is not in k0: no consumer is specified; a later minor
   version can append it as fields.
6. **`run_id`** is the run's UUID (there is no `RunId` on `main` yet), and the bootstrap reads the
   current `LaunchSpec`, which has no `level` field; the plan is for Full level.
7. **Interrupted** is decided by the host (it sent the interrupt), not by the exit status, which
   differs per shell and platform (PowerShell 1 or `0xC000013A`, MSYS2 bash 0).

## Not covered here

Linux (bash, zsh, fish, pwsh) and macOS, including the POSIX branch of
`programs_cannot_reach_the_channel` (written, compile-checked); on an EC2 Windows builder:
`Restricted` and `AllSigned` execution policies (no policy switch may be used on this PC),
representative configurations (oh-my-posh and other prompt themes, PSReadLine options, heavy
profiles, custom completions), and the in-box ConPTY; Windows 11; ARM64.

## Proposed decision

* **D-02 per shell:** PowerShell 7 and Windows PowerShell 5.1 run at **Full** level on Windows
  through the `PSConsoleHostReadLine` kernel loop above. Git Bash (and any MSYS2/Cygwin shell on
  Windows) runs at **Prompt** level: MSYS2 cannot open inherited handles and its only IPC is named
  pipes. bash, zsh, fish (POSIX and WSL2) and pwsh on Linux/macOS: Full level proposed with the
  mechanisms above, **decision pending EC2 evidence**.
* **Kernel protocol ADR (K-0):** the channel, framing, text-field encoding, messages, markers
  (OSC 7711, ST), and tokens exactly as in "The kernel channel contract (k0)", plus the `init`
  message and the hello marker, **and the Windows `rebind`** (hello carries the kernel's process
  id; the host hands the new ends over not inheritable to a process of the session's job, sends
  nothing but `rebind` until `rebound`, then closes the first pipes).
* **Accept the PSReadLine history gap for M1** with its follow-up (EC2 or test-local history
  file only), and the warm-up completion.
* **fish:** decide between the `begin … end N<&- M>&-` wrapping, a listed gap, and Prompt level
  on the EC2 evidence of the two channel tests.
* **Code page 65001 is set by the kernel loop before every run** (Full level); the session
  engine decides the Prompt/Raw mechanism.

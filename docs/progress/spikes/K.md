# Spike K — kernel loops, the kernel channel, and the kernel contract suite

Spec: §3.3, §4.1–§4.10, §5.2–§5.3, §5.8 item 4, §6.7, §12.1–§12.3, §13.1 rule 5, §15.1, §16
F-003/F-004/F-010/F-041, §19.1 D-02, §19.2 Spike K, §20 · Work package M0-04 · Code:
`crates/console-kernel` (messages, markers, tokens, bootstrap plans, scripts in
`src/scripts/`), suite `crates/console-kernel/tests/contract/`; inherited pipe ends in
`crates/console-pty` (`Pty::spawn_inheriting`, `Pty::hand_over`, `InheritedPipe::claim`; contract
tests `tests/contract/inherit.rs`).

**Status: done for Windows 10 (this PC), Linux arm64 and Windows Server 2025 (EC2); macOS not
run.** Round 3 (the review's blocker and items 2–11, C-2.0 `RunId` and `KernelLevel`) is in
"Review round 3"; the Linux round (the re-review's POSIX items 1–10, and what the EC2 runs
found) is in "Linux round (EC2)" and "Linux round results". The tables of rounds 1–3 below are
this PC's; rows and sections marked "pending" there are answered in the Linux sections.

## Results per shell

| Shell (this PC) | Level | Mechanism | Contract suite | M-05 submit → running (30 runs) |
|---|---|---|---|---|
| PowerShell 7.5.13 (.NET tool; PSReadLine 2.3.6) | **Full** | `-NoLogo -NoExit -Command <inline kernel>`; the kernel replaces `PSConsoleHostReadLine` and `prompt` | 27 tests (round 3: +5): all pass, 1 of them pinning a known gap (PSReadLine history); `exec` and bash's traps n/a | p50 0.31–0.40 ms, p95 0.44–0.74 ms (three runs, round 2) |
| Windows PowerShell 5.1.19041 (PSReadLine 2.0.0) | **Full** | same text | same as PowerShell 7 | p50 0.73–0.97 ms, p95 0.85–1.21 ms (three runs, round 2) |
| Git Bash 5.2.15 (MSYS2) | **Prompt** | none: MSYS2 cannot open the channel (below) | Full-level suite skipped; `kernel.bash` exercised through a test-only relay: 26 of 27 pass (below) | p50 21.8 ms, p95 23.0 ms through the test relay (two extra MSYS2 pipe crossings; not representative of bash) |
| bash 5.2.21, Linux arm64 (EC2) | **Full** | `--rcfile` loop in `PROMPT_COMMAND` | see "Linux round results" | p50 1.74 ms, p95 1.91 ms |
| zsh 5.9, Linux arm64 (EC2) | **Full**, completion through compsys (M3-05) | `ZDOTDIR` chain + `zle-line-init`; output marker | see "Linux round results", "M3-05" | p50 0.28 ms, p95 0.33 ms |
| fish 3.7.0, Linux arm64 (EC2) | **Prompt** (M3-05): the Full kernel is not adopted, its gap cannot be closed with fish 3.7 | Full: `vendor_conf.d` + `fish_prompt` event; hand-over through a key binding; output marker. Prompt: `prompt.fish` | see "Linux round results", "M3-05" | Full kernel: p50 2.6 ms, p95 2.8 ms; Prompt level end to end: `bench.md` |
| PowerShell 7.6.9, Linux arm64 (EC2) | **Full**, with the profile-program gap | same text as Windows; channel reopened close-on-exec | see "Linux round results" | p50 0.57 ms, p95 3.7 ms |
| PowerShell 7 and 5.1, Windows Server 2025 (EC2, in-box ConPTY) | Full; the in-box ConPTY cannot place the output | same | 21 of 66 fail, all on output placement | p50 0.52 ms / 1.2 ms |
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
`SKIP` and passes. Windows result, round 3: `cargo nextest run -p console-pty -p console-kernel
-p console-mux -p consoled -p console-shell` with the test relay enabled → 933 tests: 930 passed;
failed: the known MSYS2 type-ahead gap (relay) and an ASCII check of the scripts (two `…` in a
comment, fixed, unit tests 28 of 28 pass after); timed out: `console-pty::fidelity
volume::markers_in_volume::inbox` (Spike E's in-box ConPTY volume test, not changed here; alone
it passes in 102 s of its 120 s, so the timeout was load from the parallel run). PowerShell 7 and
5.1 each run 27 contract tests with real sessions; bash, zsh, fish skip on Windows.

**bash through the test relay** (column 5): to exercise `kernel.bash` before Linux is
available, the suite can run it on Git Bash with the channel carried by a test-only native relay
(`pty-fixture relay`, started by bash as a coprocess; set `CK_TEST_RELAY_FIXTURE` to a copy of
the fixture). This is **not a product path** (Git Bash is Prompt level, see below) and its
numbers include the relay's hop; it is evidence that the bash loop's logic works on bash 5.2:
26 of 27 pass. Running it found two bugs in `kernel.bash` (finding 6) and, in round 3, a lost
run after a late Ctrl-C (review round 3, item 6).

| Test | Spec | pwsh 7.5 | PS 5.1 | bash (test relay) |
|---|---|---|---|---|
| startup_output_and_profiles: profile output lands before the hello marker, its definitions work | §4.4.7, §4.1 | pass | pass | pass |
| markers_enclose_exactly_the_output; nothing visible between runs; the prompt (`CKPROMPT`) never drawn | §4.4.2–3, §4.5.1 | pass | pass | pass |
| definitions_persist_across_runs (variable, function, alias) | §4.4.1 | pass | pass | pass |
| directory_and_environment_persist (`dir é 日本`, env var seen by a child) | §4.1 | pass | pass | pass (after fix, finding 6) |
| exit_statuses: 0; native 3 and 5; builtin failure 1, not a stale native code | §4.4.3 | pass | pass | pass |
| type_ahead_is_discarded_and_counted | §4.4.4 | pass | pass | **fail**: typed text never ran, but only 1 of 15 bytes counted under MSYS2 |
| interrupt_returns_to_the_loop_with_state_intact (shell builtin and a program) | §4.4.5 | pass (run ends 7–22 ms after Ctrl-C) | pass (6–14 ms) | pass (15 ms; exit 0 reported: the loop lost the status, fixed in the Linux round) |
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
| incomplete_and_empty_text (round 3) | §4.4.1 | pass (exit 1, `ParserError`) | pass | pass (exit 2, syntax error) |
| interrupt_at_the_end_of_a_run (round 3) | §4.4.3, §4.4.5 | pass | pass | pass (after the SIGINT fix) |
| the_loop_survives_runs_that_replace_its_parts (round 3) | review 7 | pass | pass | n/a |
| user_traps_and_the_channel (round 3) | §4.3, review 2 | n/a | n/a | pass |
| text_round_trips_exactly (round 3) | §4.3, review 9 | pass (via `add-history`) | pass | pass (CR dropped by MSYS2's parser, expected there) |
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
* **Channel:** the inherited descriptors are moved to 62 and 63; every call into the user's code
  (startup files, runs, `PROMPT_COMMAND` entries, completion functions, prompt expansion, the
  DEBUG trap) executes with both closed (`62<&- 63>&-`: bash saves them close-on-exec and
  restores them afterwards), so no program the shell starts inherits them (round 3, item 2).
* **Loop:** `PROMPT_COMMAND` holds the loop first (then the user's entries, which bash never
  reaches): the status first, then, at the top level only, `while :; do while { <guard> }
  62<&- 63>&-; { <user hooks when due> } 62<&- 63>&-; __ck_next; do { __ck_int_user;
  __ck_debug_on && builtin eval -- "__ck_status $__ck_last; $__ck_text"; } 62<&- 63>&-; done;
  done`. The guard takes the status, ignores SIGINT again and takes and removes the DEBUG trap;
  the hooks run at the top level, as bash runs them (Linux round, item 1). bash runs `PROMPT_COMMAND` at the top level, so the text runs in
  the global scope. On Ctrl-C in user code bash abandons the command, returns to its read loop,
  and runs `PROMPT_COMMAND` again: the loop is re-entered and ends the interrupted run first
  (`$?` is 130). SIGINT is ignored in the kernel's own code (round 3, item 6). Readline never
  runs; `PS1` is never drawn. A `break` in a run leaves only the inner loop.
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

### zsh and fish: run on Linux (EC2)

* **zsh:** `ZDOTDIR=<dir>/zsh` with `.zshenv`, `.zprofile`, `.zshrc`, `.zlogin` that each load the
  user's file of the same name and keep `ZDOTDIR` on Console's directory until the first prompt.
  `.zshenv` opens the channel first, as close-on-exec descriptors (`zsh/system` `sysopen`). zsh has
  no hook at the top level, so the loop drives ZLE: `zle-line-init` (SIGINT ignored while it
  waits) takes the next `Run`, drops and counts type-ahead (`zselect`/`sysread`), writes the
  start marker, sets `BUFFER` and accepts it; zsh then executes it as typed (history, history
  expansion, aliases, global scope). ZLE always draws the line it accepts, so the kernel's first
  `preexec` function writes the **output marker** (`O`, k0 addition) after that display; the last
  `precmd` function writes the end marker. Incomplete text lands in zsh's continuation buffer
  and is ended by the next `zle-line-init` (status 1); empty text is ended by the kernel. No
  `complete` (recorded gap).
* **fish:** `vendor_conf.d` file through `XDG_DATA_DIRS` (restored at once). The `fish_prompt`
  event (SIGINT observed while it serves) ends the run that ran, keeps the user's prompt for
  `render-prompt` and empties it, and waits for the next `Run`. fish applies a `commandline`
  change made in an event handler only around key bindings (found on EC2: every run executed an
  empty line, while `commandline --is-valid` saw the text), so the hand-over goes through a
  binding: the handler drains type-ahead (GNU `dd iflag=nonblock`), stores the text, and writes
  the standard status query `CSI 5 n`; the terminal's fixed answer `CSI 0 n` arrives as input,
  and its binding puts the text on the command line and executes it (`fishprobe.rs` compared
  this with queuing `execute`, history recall, and `up-line`: only the binding ran the command).
  **Host duty:** the terminal emulator answers `CSI 5 n` (every terminal does; the harness
  does). `fish_preexec` writes the start marker; `fish_postexec` keeps the status; the next
  `fish_prompt` event writes the end marker (so every `fish_postexec` handler's output belongs
  to the run). fish cannot make the inherited descriptors close-on-exec (next point).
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
* **Output marker** `… O;RUN_ID;TOKEN …` (Linux round): optional, between the start and the end
  marker; zsh and fish write it. **Host rule:** only the first `O` after the start marker counts
  (a later one is not a boundary, and is stripped like a marker with a wrong token); the run's
  output starts after it, and what lies between the start marker and it is the shell's display
  of the accepted command line, shown as the command. Without an `O` the output starts at the
  start marker. The session engine implements this.
* **The channel's end is not the shell's exit.** The host learns that the shell exited from the
  process (the pseudoterminal's child), never from the channel ending: a program that the
  user's own startup configuration started may keep the channel's descriptors open after the
  shell has gone (pwsh on POSIX), and the channel may end while the shell still runs (a kernel
  that was replaced).
* **Who may hold the channel (K-0 principle).** Programs started by runs (and by the hooks and
  completion functions the kernel calls) never inherit the channel: required, and tested for
  every shell (`programs_cannot_reach_the_channel`, `programs_the_shell_starts_and_the_channel`).
  Programs that the user's own startup configuration starts (a profile, an rc file, a system
  startup file) are trusted like that configuration itself: it already runs as the user, before
  the kernel exists, and could do anything the kernel does. A kernel that cannot keep the
  channel from programs started by runs (fish today) is not adopted at Full level.
* **Threat model.** The channel and its tokens protect against two things: programs the user
  runs inheriting the channel by accident, and output (a file printed with `cat`, a program's
  own escape sequences) forging run boundaries. They do **not** protect against hostile code
  running as the same user: such code can open the shell's descriptors through
  `/proc/<pid>/fd` (Linux) or duplicate its handles (`DuplicateHandle` with the user's own
  rights on Windows), read the pipes, and write markers. Code that runs inside the shell
  process (runs, prompt hooks, completion functions, a DEBUG trap) can read the current run's
  token from the kernel's variables; a run's token is single use and dies with the run, which
  limits what that code can forge to the run it is part of.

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
   process group): the run ends and the loop is re-entered as designed, but `$?` was 0, not 130 (the loop's own bug, not MSYS2: fixed in the Linux round).
   The host classifies the run as Interrupted because it sent the interrupt (§3.4), not from the
   status. Also under MSYS2 the type-ahead read counted 1 of 15 typed bytes (nothing ran). Both on
   a Prompt-level shell; the Linux behaviour is pending.
8. **Startup output needs an in-band boundary.** The channel and the terminal are two streams; a
   `hello` on the channel arrives before the profile's last bytes have crossed ConPTY. Hence the
   `init` message and the hello marker (deviation below).

## Review round 3

The independent review asked for changes (one blocker). What was done, and where the evidence
is. "Windows" means tested on this PC; "Linux round" means written now and tested on EC2.

1. **Blocker — incomplete input (all shells).** Text the shell would not run at once now ends
   as a run of its own and never waits for, or leaks into, the next run.
   * PowerShell: the kernel parses the text first (`Parser::ParseInput`); if any error is
     `IncompleteInput`, it writes the start marker, `ParserError: <message>`, and the end marker
     with exit 1 itself, and never returns the text to the host loop. Empty or blank text ends
     with exit 0 the same way. Windows: `incomplete_and_empty_text` passes on both PowerShells;
     with the check removed it fails (the console host shows its `>> ` continuation prompt).
   * bash: `eval` of incomplete text is a syntax error ("unexpected end of file", status 2); bash
     never asks for a continuation line here. Confirmed on bash 5.2 and through the test relay.
   * zsh: an accepted incomplete line goes into zsh's continuation buffer (`PREBUFFER`), not to
     `preexec`. The next `zle-line-init` sees `PREBUFFER` non-empty with the run still pending,
     writes both markers (exit 1, `zsh: incomplete input`), and discards the buffer with
     `send-break`. Empty text: zsh would run nothing and call no hook, so the kernel ends the run
     itself (exit 0). Linux round.
   * fish: `commandline --is-valid` returns 2 for incomplete text (an open block or quote); the
     kernel then ends the run itself (exit 1, `fish: incomplete input`) and clears the command
     line. Empty text: exit 0, same way. Linux round.
2. **bash: the channel closed for every call into user code** — runs (`{ builtin eval -- … ; }
   62<&- 63>&-`), `PROMPT_COMMAND` entries, completion functions, `${PS1@P}`, and the user's
   DEBUG trap. The DEBUG trap is now set only for runs; bash scopes it to functions (a function
   entered while it is set does not see it, and what the function does to it is undone on
   return; checked on bash 5.2), so the kernel reads and removes it at the top level of the loop,
   or in a function entered without it after a hook set it (bash-preexec installs its trap from
   its first prompt hook). The POSIX probe test now also starts probes from a `PROMPT_COMMAND`
   hook (bash; `precmd` hook in zsh) and from a completion function (bash); all must report
   `absent` (Linux round). Windows, through the test relay: the new `user_traps_and_the_channel`
   (a DEBUG trap installed by a prompt hook fired only with descriptor 62/63 closed, and still
   fires in runs; a run sees the user's own SIGINT disposition) passes.
   **System startup files run before the kernel with the inherited descriptors open:**
   `/etc/bash.bashrc` (bash built with `SYS_BASHRC`, as on Debian and Ubuntu, reads it before
   any `--rcfile`), `/etc/zshenv` (`/etc/zsh/zshenv`), and, for fish, fish's own `config.fish`
   and `vendor_conf.d` files that sort before `console-kernel.fish`. Meaning: a program such a
   file starts in the background keeps the channel's descriptors for the session, so it could
   read `init` (and with it the hello token) or later `run` messages, and the host would not see
   the channel end when the shell exits. These files belong to the administrator, and the
   common ones only set variables and functions. The Linux round checks the distribution's
   files; a probe from a system file needs root on the EC2 builder.
3. **allexport:** `local -; set +a` in bash's `__ck_next`, `setopt localoptions noallexport` in
   zsh's hooks, and the kernel's variables unexported explicitly. The test
   `nothing_secret_in_environments_or_command_lines` now turns on `set -a`/`setopt allexport`
   before it checks (Linux round; through the relay on Windows: pass).
4. **A user `-NoProfile` is refused** in the PowerShell plan (with an inline text that is the
   shape Defender flagged, ADR-008 Amendment B); such a profile runs at Prompt level. Unit test.
5. **`InheritedPipe::claim` is an `unsafe fn`** with a `# Safety` section (the caller guarantees
   that the name came from the parent and that nothing else in the process owns it).
6. **The end marker is never lost.** Every kernel writes the end marker (and `finished`) first
   and clears the run state last. PowerShell: `PSConsoleHostReadLine` ends a run still open
   (Ctrl-C between the run's end and `prompt`), and the percent-encoding works in chunks
   (`[Uri]::EscapeDataString` and `UnescapeDataString` refuse long strings on .NET Framework,
   that is Windows PowerShell 5.1: encoding in 8,192-character chunks that never split a
   surrogate pair, decoding in 30,000-character chunks that never split `%XX` or a UTF-8
   sequence; 200 KB round-trip, item 9). bash: Ctrl-C in the prompt hooks re-enters the loop, which goes on with
   the end marker without running the hooks again. Windows: `interrupt_at_the_end_of_a_run`
   (eight Ctrl-Cs from just before to just after a run's end, each followed by a check run)
   passes on both PowerShells and through the relay.
   **It found a lost run in bash:** a late Ctrl-C could hit after the kernel had read the next
   `run` and before its start marker, so that run never started and never ended. Fix: SIGINT is
   ignored in the kernel's own code, and the user's disposition (their `trap … INT`, or the
   default) is in place for every call into user code. Negative check: without the fix, 1 of 3
   test runs failed ("did not start"); with it, 10 of 10 passed. zsh and fish: an accepted run
   that never started (Ctrl-C between the two, or a line the shell would not run) is ended by the
   next `precmd`/`fish_prompt` with both markers (Linux round).
7. **Loop integrity (PowerShell).** `prompt` checks `PSConsoleHostReadLine` and puts the
   kernel's back, `PSConsoleHostReadLine` does the same for `prompt` (a theme's prompt is kept for
   `render-prompt`), and both put back the kernel's state variable. Every cmdlet the kernel calls
   is module-qualified (`Microsoft.PowerShell.Management\Set-Item`,
   `Microsoft.PowerShell.Core\Add-History`), or replaced by .NET (`[DateTime]::Now`, no
   `Where-Object`). Windows: `the_loop_survives_runs_that_replace_its_parts` (runs that remove
   `PSConsoleHostReadLine`, remove `$global:__ConsoleKernel`, re-import PSReadLine, shadow
   `Set-Item`/`Add-History`/`Where-Object` with functions and `Get-Date` with an alias, and set a
   theme prompt; after each one a run works, and `add-history` and `is-complete` still work) passes
   on both PowerShells.
8. **Host rules for the start (k0), as the harness implements them:** accept only the first
   `hello` (a second is ignored); hand over the new pipes only after the in-band hello marker
   with the init token has arrived; time out if `rebound` does not come. **The window before the
   rebind:** PowerShell runs the profiles before the kernel text, while `init` waits in the
   inherited pipe and the inherited handles are inheritable. A program a profile starts can
   therefore read `init` before the kernel does (the kernel then never says hello, and the host
   times out and starts the session at a lower level), or write to the channel before the
   rebind. After the rebind it holds only dead pipes (`programs_cannot_reach_the_channel`). The
   POSIX kernels read `init` before any of the user's files (but see item 2 for system files).
9. **k0 framing.** Both sides decode from bytes (a shell may send a path that is not UTF-8; it
   arrives with U+FFFD for the bad bytes); both read lines through a bounded reader (host:
   `LineReader`, a longer line is skipped and reported as `TooLong`; bash `read -n 1048577`;
   fish `read --nchars 1048577`; PowerShell's `StreamReader.ReadLineAsync` has no bound, so the
   kernel drops a longer line after reading it; zsh's `read` has no bound. Those two rely on the
   host, the trusted side, never sending more than 1 MiB); `encode` refuses NUL and lines over
   1 MiB.
   `text_round_trips_exactly`: `%`, `+`, `%25`, quotes, backslash, CR, tab, non-ASCII and
   astral characters, and 200 KB of text arrive byte for byte (SHA-256 of what the shell got),
   NUL is refused before sending. Windows: pass on both PowerShells and through the relay, where
   **MSYS2 bash's parser drops CR from command text** (the variable holding the text keeps it,
   `igncr` is off): an MSYS2 trait; the test expects it there only. On Linux the test also cds
   into a directory whose name is not UTF-8.
10. **`Pty::spawn_inheriting`** documents the inheritance race: another thread that creates a
    process with inheritance between the creation of the pipes and the spawn inherits them too;
    the session host serialises process creation.
11. **zsh `complete`: a recorded gap.** zsh's completion system runs only inside a completion
    widget and lists its matches on the screen; capturing them needs a second pseudoterminal
    (`zsh/zpty`, as zsh-capture-completion does). The zsh kernel does not announce `complete`; the
    host uses its own path and command completion. **fish's prompt between runs: fixed.** The
    kernel no longer defines an empty prompt in its `vendor_conf.d` file (which also stopped the
    autoload of the user's `functions/fish_prompt.fish`); at the first `fish_prompt` event, before
    fish draws anything, it keeps the user's prompt (from `config.fish`, the autoloaded file, or
    fish's default) for `render-prompt`, which fish now announces, and then empties the prompt.
12. **C-2.0:** run ids are `console_domain::ids::RunId`, the level is `LaunchSpec::level`
    (`KernelLevel`); the bootstrap refuses to plan anything but `Full` (`NotFullLevel`).

## Linux round (EC2)

Builders: `cargo xtask remote run` (Linux arm64: Ubuntu 24.04, bash 5.2.21, zsh 5.9, fish
3.7.0; PowerShell 7.6.9 fetched by the suite, see below; Windows: Windows Server 2025, standard
user `console-runner`, the **in-box** ConPTY because the builder has no pinned build). Every
run's first line was checked: each tested a commit of this branch (the shared `xtask.exe`
located its checkout from its build path until the lead's fix; these runs set
`CARGO_MANIFEST_DIR` to this worktree's `xtask`). Results are in "Linux round results" below.

**How the suite gets what the builder lacks.** With `--config env.CK_REMOTE_BUILDER='1'` (a
disposable builder; nowhere else) the suite fetches pinned tools into a cache under the
temporary directory with the system's `curl`, checks each SHA-256 (git: the commit), and uses
them only from the test's own home (`tests/contract/tools.rs`): **PowerShell 7.6.9** for Linux
(the release tarball; this is how pwsh is installed on the builder: no package manager, no
root), starship 1.27.0, bash-preexec 0.7.0, oh-my-zsh at a commit of 2026-10-27, oh-my-posh
31.9.1 (Windows). Versions were at least two weeks old when pinned. `CK_CONPTY=inbox` makes the
suite use the in-box ConPTY; `CK_TEST_RELAY_FIXTURE=auto` finds the test relay in the build
directory.

**What the Linux round changed** (lead's items 1–10, and what the runs found):

1. **bash and bash-preexec.** Two causes, both fixed and tested with bash-preexec 0.7.0: the
   run's `eval` was a piece of `PROMPT_COMMAND` of its own (bash-preexec ignores such a
   command), and the kernel ran the user's prompt hooks from inside its functions, where
   bash-preexec's `__bp_interactive_mode` deliberately does nothing (it turns preexec on only
   when called from the top level). The hooks now run at the top level of the loop, as bash
   runs them. `PROMPT_COMMAND` now holds the loop first and then the user's entries, which
   bash never reaches but user code sees and may change (bash-preexec rebuilds it; starship
   keeps the old value and replays it from its own hook, where the loop's text does nothing:
   it runs only at the top level). A run sees the previous run's `$?`.
2. **bash and `set -u`.** An expansion error aborts all of `PROMPT_COMMAND`, and bash then
   reads the terminal (checked on bash 5.2): in the kernel's own code that ends the loop. The
   kernel's code runs with nounset off; inside `eval` such an error ends only the `eval`, so
   runs, hooks, completion functions and prompt expansion all go through `eval`.
   `histchars` may be unset; `history -p` runs only when the text has a history character.
   Tested with a heavy `.bashrc` (Ubuntu's skeleton, bash-completion, 300 aliases and
   functions, `set -o vi`, `HISTCONTROL=ignoreboth`, `unset histchars`, `set -u` last): an
   unbound variable in a run ends that run with status 1 and the next run works.
3. **SIGINT guards.** zsh ignores SIGINT inside `zle-line-init` (`localtraps`). fish keeps an
   `--on-signal SIGINT` handler while its `fish_prompt` handler serves the channel, so a
   Ctrl-C does not cancel the handler and leave fish reading the terminal.
4. **fish, empty text:** checked before anything else (`string collect --allow-empty`).
5. **fish, `fish_postexec`:** the run ends at the next `fish_prompt` event, after every
   `fish_postexec` handler, so their output belongs to the run.
6. **fish, the prompt:** emptied at every prompt event (a run may define one, as starship's
   init does); the vendor file defines no prompt of its own any more, which had also stopped
   fish from autoloading the user's `functions/fish_prompt.fish`.
7. **zsh, `preexec` order:** the kernel's `preexec` function is kept first (it writes the
   output marker, below).
8. **fish type-ahead:** asked to be pinned as a gap; it became necessary to fix it instead
   (with the binding hand-over below, fish would otherwise run a typed line before the run):
   the handler drains the terminal with GNU `dd iflag=nonblock` and counts it. Pinned as a gap
   where GNU `dd` is missing (macOS).
9. **bash allexport:** the user's options are never changed at the top level; the kernel turns
   allexport and nounset off only inside its own function (`local -`), and its calls into user
   code from there (completion, prompt expansion) get the user's options back.
10. **PowerShell:** removing both `prompt` and `PSConsoleHostReadLine` in one run hangs the
    session (Known differences).

**Found by the runs, and fixed:**

* **zsh: ZLE always draws the line it accepts.** There is no way to keep it from drawing it,
  so the command's text appeared between runs. The start marker is now written in
  `zle-line-init` just before the line is accepted (type-ahead is counted there too), and a new
  **output marker** `ESC ] 7711 ; O;RUN_ID;TOKEN ESC \` (k0, optional, written by zsh's first
  `preexec` function) says where the run's own output starts: between the start marker and it
  is ZLE's display of the command, which a host shows as the command, not as output. Shells
  that never write it have their output start at the start marker. (Contract change request.)
* **zsh:** a word starting with `=` undergoes `=` expansion even on the right of `==` inside
  `[[ ]]` (`'='*` now); `precmd` overwrote the saved user prompt with the kernel's own empty one.
* **fish: a `commandline` change made in an event handler never reaches fish's line reader**
  (fish 3.7 records it for checks such as `commandline --is-valid`, which worked, but applies
  it only around key bindings), so every run executed an empty line. A probe of six ways
  (`fishprobe.rs`) found one that works: a key binding. The handler writes the status query
  `CSI 5 n`; the terminal's fixed answer `CSI 0 n` is bound to a function that sets the command
  line and executes it. History recall did not work: fish 3.7 has no `history append`.
* **fish:** `commandline -t` with an argument replaces the current token (the completion reply
  had no token); fish draws the command line before running it, so fish also writes the output
  marker. `add-history` is offered only from fish 4.
* **bash:** after Ctrl-C the run reported status 0: the loop's own first commands reset `$?`
  before the guard read it. Round 2 had put this down to MSYS2; it was the loop. The status is
  now taken first (130 on Linux).
* **zsh:** reading type-ahead with `read -t 0 -k` inside ZLE cost 10 ms per run (M-05 p50 10.5
  ms); reading it only while ZLE's `PENDING` count is positive brought it to 0.28 ms. ZLE may
  already hold typed keys in its own buffer, so a `select` on the terminal is not enough (it
  counted 0 and ZLE would have run the typed line).
* **PowerShell on POSIX:** the inherited descriptors are not close-on-exec, so every program
  PowerShell starts would hold the channel. The kernel opens the pipes again through
  `/dev/fd/N` (.NET opens files close-on-exec; `File.OpenHandle`, PowerShell 7.2+) and closes
  the inherited descriptors. A program a profile started (before the kernel ran) keeps them:
  POSIX has no rebind. Pinned as a known gap.
* **PowerShell 7 under AllSigned (Windows):** start-up stops at "Do you want to run software
  from this untrusted publisher?" for PSReadLine's own format file (Microsoft is not among the
  user's trusted publishers), so the kernel never runs. Windows PowerShell 5.1 starts under
  AllSigned and Restricted, and PowerShell 7 under Restricted. Pinned.

## Linux round results

**Linux arm64** (EC2 run `20261116-191403-22c4` at `b7e2cf8`, `nextest run -p console-kernel -p
console-pty`, builder opt-in; repeated at `626aaf1`, run `20261116-193314-a98d`, same result): **269 of 269 pass**: 33 contract tests for each of bash, zsh,
fish and pwsh (each with real sessions; a test that does not apply to a shell prints `SKIP`),
the fish injection probe, the unit tests, and the whole console-pty suite (with the corrected
`c10_spawn_errors_are_typed`: a non-executable script is `AccessDenied`, as the error contract
says; the test had expected the older `Os` form).

| Contract test | bash 5.2 | zsh 5.9 | fish 3.7 | pwsh 7.6.9 |
|---|---|---|---|---|
| markers, definitions, directory/environment, exit statuses, history of runs, background output, multi-line, secrets (with `set -a`), wrong-token marker, code page (n/a), `exec`/`exit` end the session | pass | pass | pass | pass |
| type_ahead_is_discarded_and_counted | pass | pass (`read -k` while `PENDING`) | pass (GNU `dd`; Linux only) | pass |
| interrupt_returns_to_the_loop (exit after Ctrl-C) | pass (130, 5.6 ms) | pass (130, 0.8 ms) | pass (130, 1.3 ms) | pass (130 for `sleep`, 11 ms) |
| interrupt_at_the_end_of_a_run (eight late Ctrl-Cs) | pass | pass | pass | pass |
| incomplete_and_empty_text | pass (status 2) | pass (status 1) | pass (status 1) | pass (status 1) |
| completion_through_the_shells_system (first, then later requests) | pass (37 ms, 4 ms) | **gap pinned** (no `complete`) | pass (297 ms, 21 ms) | pass (156 ms, 13 ms) |
| history: `add-history` | pass | pass | **not offered** (fish 3 has no `history append`) | pass |
| programs_the_shell_starts_and_the_channel | pass | pass | **gap pinned** (the program holds both pipes) | pass |
| programs_cannot_reach_the_channel (profile probe / run probe) | absent / absent (also a hook and a completion function) | absent / absent (also a `precmd` hook) | **live / live, gap pinned** | **live / absent, gap pinned** (profile runs before the kernel) |
| user_hook_output_belongs_to_the_run | pass | pass | pass | n/a |
| a_run_that_sets_the_prompt | pass | pass | pass | pass |
| user_traps_and_the_channel; bash_preexec_sees_each_run; heavy_and_strict_bash_configuration (hello after 197 ms) | pass | n/a | n/a | n/a |
| prompt_frameworks (framework prompt from `render-prompt`; completion with it) | starship `❯`; 3.7 ms | oh-my-zsh robbyrussell `➜` | starship `❯`; 22 ms | starship `❯`; 113 ms |
| M-05 submit → running, p50 / p95 (30 runs) | 1.74 / 1.91 ms | 0.28 / 0.33 ms | 2.56 / 2.76 ms | 0.57 / 3.71 ms |

The fish probe (`fishprobe.rs`, same run): of six ways for a `fish_prompt` handler to make the
reader run a line, only the key binding fed by the terminal's status answer ran it; queuing
`execute` after `commandline -r`, and history recall (`history-search-backward`, `up-line`,
with or without `history merge`), executed an empty line.

**Dependents on Linux** (run `20261116-181604-cbc0` at `bc0f3d2`): console-pty passed; consoled
failed almost everywhere at start (console-platform refuses `/tmp/.tmp…` as "not a private
directory of the current user", M0-11 is fixing it), console-mux `session_live` failed two tests
(`a_forced_end_takes_the_shell_and_what_it_started`: "the output was read to its end";
`two_clients_typing_at_once_never_interleave_inside_a_line`: timeout), console-shell `piped`
failed `fish_interactive` and `zsh_interactive` (the old integration). None of them uses
console-kernel; this WP changed no code they run (console-pty: an `unsafe fn` signature and
documentation).

**Windows Server 2025, in-box ConPTY** (EC2, standard user, runs at `7a1f194`, `b7e2cf8`,
`90b72b5`, `77a6a98`): the builder has no pinned ConPTY, so the suite ran through the in-box one
(`CK_CONPTY=inbox`), which ADR-015 calls degraded. With the full parallel run 945/969 and 938/970
passed; with three threads, the two PowerShell instances failed 21 of 66 (Windows PowerShell 5.1:
7, PowerShell 7: 14), every failure the same: the markers and the exit status arrive, the run's
text is not between them. The harness's diagnostic shows where it goes: `ck-policy-ok\r\n`
arrived after its run's end marker; for other runs nothing came within 300 ms. That is ADR-015's
in-box behaviour (markers overtake their text, or the text is lost); on this PC's pinned
ConPTY the same tests pass. **The kernel works there; the in-box ConPTY cannot place its
output.** Further, on the builder:

* **Execution policies** (the test sets the process-scope policy for its own PowerShell, only
  on the builder): Windows PowerShell 5.1 starts the kernel under `Restricted` and `AllSigned`
  (the profile is refused, as it should be); PowerShell 7 under `Restricted`. Under `AllSigned`
  PowerShell 7 stops at "Do you want to run software from this untrusted publisher?" for its
  own PSReadLine format file, so the kernel never runs (**gap, pinned**; the host times out on
  hello and falls back to Prompt level, where the user sees the question).
* **oh-my-posh 31.9.1 with PSReadLine options** (vi mode, prediction source, menu completion)
  in the test's profile: Windows PowerShell runs, its theme prompt comes back from
  `render-prompt`; the first completion took **21 s** (oh-my-posh and a cold `TabExpansion2` on
  a loaded builder; in another run more than 30 s): the warm-up completion (finding 4) matters
  more with themes. PowerShell 7's framework test failed only on the in-box ordering.
* M-05 through the in-box ConPTY: PowerShell 7 p50 0.52 ms, p95 0.76 ms; Windows PowerShell
  p50 1.2 ms, p95 1.9 ms.
* Git Bash through the test relay: as on this PC, except bash-preexec (MSYS2 reports no
  terminal on standard output, so bash-preexec never runs preexec; skipped there).

## Round 5 (review of the Linux round)

1. **Blocker: the PowerShell text per platform.** The Linux round had put the POSIX branch
   (`File.OpenHandle`, `DangerousGetHandle`, `SetHandleAsInvalid`, `[IntPtr]`) into the one
   `-Command` text, so Windows carried it too, and PowerShell's script-block logging on this PC
   recorded it as suspicious: 108 Warning events 4104 with the kernel text in six hours (52 of
   them naming those three words; the other parts of the same long blocks, logged in pieces).
   A further 64 came from a test's own hashing command (`[Security.Cryptography.SHA256]`).
   Now `kernel.ps1` has platform sections (`# [windows]`, `# [posix]`, `# [all]`) and
   `powershell_text(windows)` builds each platform's text without the other's. The POSIX branch
   uses no handle APIs at all: a `FileStream` opened on `/dev/fd/N` (close-on-exec, as .NET opens
   every file), and the inherited descriptor closed by disposing an `AnonymousPipeClientStream`
   over its number. A unit test checks both texts for the words PowerShell reports (a subset of
   its list), and the test hashes through a file and `Get-FileHash`. Evidence on this PC:
   "Round 5 results".
2. **bash `set -e`:** the kernel gave a run the previous status as `$?` by running a command
   that returns it; under errexit a non-zero status ended the shell. Under errexit (and for
   empty text, item 9) the kernel no longer does that. The test then found a second cause: the
   `eval` that runs the text is judged by errexit by its own status, so any non-zero run ended
   the shell, also `! true`, which errexit ignores when typed. The text now gets a last line of
   the kernel's own that keeps its status (`__ck_rc=$?`), so the `eval` ends with 0; a real
   failure (`false`) still ends the shell under errexit, as typed. Remaining difference: under
   errexit, text that does not parse ends the shell (the `eval` returns 2). Test: `set -e`,
   `! true` (status 1), then a run works.
3. **zsh `HIST_VERIFY`** (oh-my-zsh sets it): with it, a run with a history expansion (`!!`)
   went back into the line editor instead of running. `zle-line-finish` (which runs after the
   line is accepted and before zsh expands it) turns it off, and the first `precmd` function
   turns it back on; both without `localoptions` (the kernel's other functions restore every
   option they change, which would undo it). A user's `zle-line-finish` is still called. Test:
   `!!` in the prompt-framework test (bash and zsh).
4. **fish:** `__ck_inject` (the binding that runs when fish reads the terminal's answer) writes
   the start marker, so the host forwards no live input before fish has consumed the answer.
   fish stays not adopted at Full (Proposed decision).
5. **pwsh on Linux: Full**, gap documented; the K-0 principle and "the channel's end is not the
   shell's exit" are in the k0 section.
6. **Threat model:** in the k0 section.
7. **Host rule for `O`:** in the k0 section.
8. **bash, the loop evaluated by user code:** the loop's text now runs only while descriptor 63
   is open, instead of only when `FUNCNAME` is empty. The channel is closed for all user code,
   so a top-level hook that evaluates a saved `PROMPT_COMMAND` (`eval "$saved"`) gets nothing,
   while bash's re-entry after a Ctrl-C runs it (bash restores the descriptors before; the
   interrupt tests show it). A flag, as asked, cannot tell the two apart: the abort that leads to
   a re-entry leaves any flag set. Test: a run that makes `PROMPT_COMMAND` evaluate its saved
   value, then two runs.
9. **bash, empty text after a failed run** now reports 0. Test: `incomplete_and_empty_text`
   runs a failing command first, for every shell.

## Round 5 results

* **This PC (Windows 10, pinned ConPTY, Defender on), only the PowerShell contract tests**
  (`pwsh scripts/cargo-slot.ps1 nextest run -p console-kernel --test contract --test-threads 3
  -E 'test(/^pwsh::/) | test(/^powershell::/)'` at `bfb1f03`, 20:55:39 to 20:56:10): **66 of 66
  pass** (PowerShell 7.5 and Windows PowerShell 5.1, 33 each). `Get-WinEvent -LogName
  Microsoft-Windows-PowerShell/Operational` afterwards: **no 4104 event of any level** since
  the start (before: 108 Warning events with the kernel text and 64 with the test's hashing
  command in the six hours up to 20:54). `Get-MpThreatDetection`: nothing (ten hours). Nothing
  of the run left running.
* **Linux arm64** (EC2 run `20261116-200142-be97` at `aac81c4`, `nextest run -p console-kernel
  -p console-pty`): **270 of 270 pass**, with the new tests (errexit, a hook replaying a saved
  `PROMPT_COMMAND`, empty text after a failure, `!!` with oh-my-zsh and with starship). The
  run before it (at `bfb1f03`) found the second errexit cause (round 5, item 2). M-05 p50 /
  p95: bash 1.66 / 2.39 ms, zsh 0.29 / 0.35 ms, fish 3.2 / 3.3 ms, pwsh 0.74 / 3.8 ms.

## Round 6

1. **bash, the status line:** the last line that keeps a run's status (`__ck_rc=$?`) completed
   unfinished text (`echo a &&`, `make ||`, `ls |` ran their first part) and was swallowed by an
   unterminated here-document. It is now added only under errexit, and not when the text (its
   trailing blanks removed) ends in `&&`, `||`, `|`, `|&` or a backslash, or contains `<<`; such
   text fails as incomplete (`eval`: syntax error, status 2) or runs as bash's `eval` runs it.
   An unterminated here-document is not a syntax error for `eval`: bash reads it to the end of
   the text (with a warning) and runs it (Known differences). Tests: `echo ck-incomplete-and &&`
   and an unterminated here-document in `incomplete_and_empty_text`.
2. **zsh, `zle-line-finish` recursion:** the kernel's widget calls a user widget that may itself
   call the kernel's (`add-zle-hook-widget line-finish …` or a framework loaded again in a run
   wraps the widget it finds). The kernel's widget now runs once per call. Test: a run that uses
   `add-zle-hook-widget`, then runs and `!!`. Also: zsh's incomplete check is now "a run is
   still in progress when zsh asks for a line", which also covers an unterminated here-document
   (zsh may continue it without `PREBUFFER`).
3. **The word-list test** uses PowerShell's whole list (119 words, compared ignoring case and
   anywhere in the text, as PowerShell does) and asserts that each platform's text sets `$in`
   and `$out` exactly once (a mistyped section marker would leave a section in both texts).

**Evidence:** Linux arm64, EC2 run `20261116-202400-1928` at `20e6b65`, `nextest run -p
console-kernel -p console-pty`: **270 of 270 pass**. Unterminated here-document: bash runs it
(exit 0, "here-document … delimited by end-of-file", the body, nothing of the kernel's); zsh
exit 1 ("zsh: incomplete input"); pwsh exit 1 ("The string is missing the terminator: '@").
`echo ck-incomplete-and &&` ends without running in bash, zsh and fish. No local test runs this
round (the PC's memory); the PowerShell texts are checked by the unit test on the builder.

## Known differences from typing at a prompt

* **PowerShell:** a run that replaces `prompt` ends without an exit status once; the debugger's
  nested prompt (`[DBG]:`) would read debugger commands from the next `Run`; PSReadLine features
  that act while typing (predictions, key handlers) do not apply (Console's editor replaces
  them); PSReadLine history gap (finding 3); incomplete text ends with exit 1 and the parser's
  message (at a prompt PowerShell would wait for more lines). **A run that removes both
  `prompt` and `PSConsoleHostReadLine`** (for example `Remove-Item Function:\prompt,
  Function:\PSConsoleHostReadLine`) leaves PowerShell with its built-in prompt and its
  built-in line reader: no end marker comes, and PowerShell reads the terminal, so the session
  hangs until the host interrupts or ends it. Each of the two puts the other back
  (round 3, item 7), so removing one is survived; removing both in one run is not.
* **bash:** `$_`, `$LINENO`, and `BASH_COMMAND` reflect the loop; a user DEBUG trap fires for the
  run's commands and for the loop's commands right after a run (with the channel closed), never
  between runs. `bash-preexec` sees each run's text (from history) only because the run's
  `eval` is a piece of `PROMPT_COMMAND` of its own: bash-preexec ignores a command that equals a
  piece of `PROMPT_COMMAND` (split at `;` and line ends), and the round-3 loop's plain
  `builtin eval -- "$__ck_text"` was one, so preexec never fired (review of round 3; fixed in
  the Linux round, tested with bash-preexec 0.7.0); SIGINT is ignored
  between runs (Ctrl-C there does nothing, as in PowerShell), and a Ctrl-C during a completion
  function ends that request without a reply (the host sees `ready`); `PS0` is never shown;
  `HISTCONTROL=ignoredups`/`erasedups` and `HISTIGNORE` are not applied (`ignorespace` is);
  `break 2` in a run would leave the loop; under `set -e` a run does not see the previous run's
  status as `$?` (setting it would end the shell), and text that does not parse ends the shell; bash runs `PROMPT_COMMAND` with `interactive` cleared
  internally (no "There are stopped jobs" warning on `exit`); when bash prints job notifications
  ("[1]+ Done") inside the loop was not observed (no test; EC2).
* **zsh:** incomplete text ends with exit 1; no `complete` (item 11); ZLE's display of the
  command line lies between the start and the output marker (a host shows it as the command);
  type-ahead that ZLE already read is dropped too; the first `precmd` function turns
  `HIST_VERIFY` back on if it was on when the run was accepted, even if the run itself turned
  it off.
* **fish:** incomplete text ends with exit 1; no `add-history` before fish 4; the inherited
  descriptors reach every program fish starts (gap, pinned); type-ahead is dropped only where
  GNU `dd` exists (Linux), and a partly typed line is replaced by the run; the terminal must
  answer `CSI 5 n`; fish's display of the command line lies between the start and the output
  marker.
* **PowerShell on Linux:** a program a profile starts keeps the channel's descriptors (no
  rebind on POSIX; gap, pinned). A number in `CONSOLE_KERNEL_CHANNEL` that is not a pipe of
  the right direction makes the kernel give up (PowerShell then runs as an ordinary shell), and
  the descriptor with that number is closed later, when .NET finalises the handle it wrapped;
  only a wrong variable leads there (the host sets it).
* **bash, here-documents:** an unterminated here-document runs (bash's `eval` reads it to the end
  of the text, with a warning); typed at a prompt, bash would wait for the delimiter.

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
6. ~~`run_id` is a plain UUID; `LaunchSpec` has no level.~~ Resolved in round 3 by C-2.0:
   `RunId` and `LaunchSpec::level` are used.
7. **Interrupted** is decided by the host (it sent the interrupt), not by the exit status, which
   differs per shell and platform (PowerShell 1 or `0xC000013A`; POSIX shells 130; the MSYS2
   "bash 0" of round 2 was the loop's own bug, fixed in the Linux round).
8. **Output marker** (k0 addition): `ESC ] 7711 ; O;RUN_ID;TOKEN ESC \`, optional, between the
   start and the end marker: the run's own output starts there; before it is the shell's
   display of the accepted command line (zsh and fish draw it, and nothing can stop them). A
   run without it has its output start at the start marker.
9. **Host duties for fish:** the terminal emulator answers `CSI 5 n` with `CSI 0 n` (standard;
   the run is handed to fish's reader through that answer).

## Not covered here

macOS (compile-checked only: clippy for `aarch64-apple-darwin` is clean); Linux x64 sessions
(compile and clippy only); Windows 11 and the pinned ConPTY on an EC2 builder (not installed
there); Windows on ARM64; WSL2; system startup files with a background program
(`/etc/bash.bashrc`, needs root on a builder); fish's `begin … end N<&- M>&-` wrapping (the
descriptor gap stays open); PowerShell 7 with PSReadLine's history file (finding 3).

## Proposed decision

* **D-02 per shell:** PowerShell 7 and Windows PowerShell 5.1 run at **Full** level on Windows
  through the `PSConsoleHostReadLine` kernel loop above (pinned ConPTY; through the in-box
  ConPTY the kernel works but the output cannot be placed: the in-box fallback stays the
  degraded mode ADR-015 describes). Git Bash (and any MSYS2/Cygwin shell on Windows) runs at
  **Prompt** level: MSYS2 cannot open inherited handles and its only IPC is named pipes.
  **bash and zsh on POSIX: Full** (Linux evidence above; every contract test passes, with zsh's
  `complete` a listed gap). **pwsh on POSIX: Full** (lead's decision, round 5), with the
  documented gap that programs started by the user's own profile keep the channel (trusted like
  the profile; see the K-0 principle). **fish: not adopted at Full** (lead's decision, round 5):
  programs started by runs reach the channel, which the K-0 principle forbids; fish runs at
  Prompt level until that gap is closed. Its kernel stays in the tree with its tests. macOS:
  the same per shell, to be confirmed on a Mac builder.
* **Kernel protocol ADR (K-0):** the channel, framing, text-field encoding, messages, markers
  (OSC 7711, ST), and tokens exactly as in "The kernel channel contract (k0)", plus the `init`
  message and the hello marker, **and the Windows `rebind`** (hello carries the kernel's process
  id; the host hands the new ends over not inheritable to a process of the session's job, sends
  nothing but `rebind` until `rebound`, then closes the first pipes).
* **Accept the PSReadLine history gap for M1** with its follow-up (EC2 or test-local history
  file only), and the warm-up completion.
* **k0 additions:** the output marker (deviation 8) and the host's duty to answer `CSI 5 n`
  for fish (deviation 9).
* **fish's descriptor gap:** both channel tests pin it (a program fish starts holds both pipes).
  Next step to adopt fish: try the `begin … end N<&- M>&-` wrapping on a builder.
* **K-0 additions from round 5:** the host rule for `O`, the channel's end not being the shell's
  exit, the principle of who may hold the channel, and the threat model (all in "The kernel
  channel contract (k0)").
* **Execution policies:** document PowerShell 7 under `AllSigned` as a Prompt-level case (the
  publisher question), and keep the hello timeout as the fallback trigger.
* **Code page 65001 is set by the kernel loop before every run** (Full level); the session
  engine decides the Prompt/Raw mechanism.

## Cold start on a fresh Windows builder (M0-25)

Symptom: on a new builder `powershell::completion_through_the_shells_system` failed at 32 s
(the harness waits 30 s) and `pwsh::...` passed at 46 s; on a developer PC both take about a
second. Measured on two fresh Windows builders (image `ami-0cf9b241fdcb3b12c`, as
`console-runner`, `-NoProfile`), by starting each shell twice in a row:

| | first start (before the script runs) | first `TabExpansion2` | later starts | later `TabExpansion2` |
|---|---|---|---|---|
| Windows PowerShell 5.1 | 33.8 s | 4.3 s | 0.7 s | 1.1 s first, 0.08 s after |
| PowerShell 7.6 | 17.0 s | 2.5 s | 0.4 s | 0.7 s first, 0.014 s after |

Cause: the disk, not PowerShell and not Console. The builder's volume is restored lazily from
the image, so the first read of every block is a network fetch. Reading the PowerShell trees
before starting anything took 11.8 s for 17 MiB (`System32\WindowsPowerShell`) and 54.9 s for
283 MiB (`C:\Program Files\PowerShell`); the next starts then took 1.9 s and 1.2 s wall. The
`ModuleAnalysisCache` file is already in the image (identical timestamp on both builders), so
it is not the module-analysis cache; the completion code is not on the path (the kernel
answers in about the shell's own `TabExpansion2` time).

Fix for the tests: the harness read each Windows shell's installation once before the first
start (`warm_shell_files`), until the Windows image hydrated the shell trees at boot (M1-06);
the pre-read is gone since M1-10 (both PowerShell completion tests passed on the first run of a
freshly launched builder, see "Prompt level (M1-10)").

For M1: a first completion on cold storage can take tens of seconds. The spec's completion
deadline is 150 ms with "a late answer is discarded" (§4.8); the daemon must apply the
deadline, cancel or ignore the late reply by `req`, and never block the kernel loop or the
UI on it. A kernel busy in a slow `TabExpansion2` cannot take a run request meanwhile.

## M1: the session host drives the kernels (M1-02)

What the session host does with K-0 since M1 (`crates/console-session/src/engine_full.rs`, the
driver in `apps/console-host/src/kernel.rs`); the harness of this suite stays the reference
for the kernels themselves.

* **Start.** The host computes the plan (files in `<data>/integration/<version>-<digest of the
  scripts>`, `console_kernel::bootstrap::integration_version`), starts the shell with the two
  inherited pipe ends, and writes `init`. Everything before the hello marker with the init
  token is start-up output. The kernel is ready once the marker, `hello`, and the first
  `ready` have arrived; on Windows it first moves to a second channel (`rebind` only after the
  marker; the first channel's reader stops after `hello` and `ready` and closes the host's
  end). `CONSOLE_KERNEL_SESSION_ID` (spec §6.7) now passes the plan (it used to be dropped with
  every `CONSOLE_KERNEL_*`; the plan replaces only its own four variables).
* **Fallback (spec §4.2).** No ready kernel within 20 s *(tunable)*, counted only while the host
  takes output (a hello that waits in the terminal for a daemon is not given up), a `hello` that
  is not K-0, a failed or late `rebind`, or a channel that ends first: the host closes its ends of
  the channel and the session runs at Raw level as the launch's fallback run (host 1.1
  `launch.raw_run`): the host sends `kernel_hello` Raw and `run_started` for it by itself, with
  the screen as it is (it shows what the shell waits for). A launch without a fallback run does
  not fall back (its output stays start-up output). A kernel that starts later finds the channel
  ended: the host's write ends are closed at once, and each read end as soon as its reader wakes
  (at the kernel's next line, which goes nowhere); a kernel write after that fails (bash and zsh
  ignore SIGPIPE in the kernel's own code, so the failed write does not end the shell). **Every
  kernel then gives the terminal back** instead of exiting, so a user who answered the question
  that held the startup files (the AllSigned publisher question, a `Read-Host` in a profile, a
  `read` in `.bashrc`) goes on in an ordinary shell: PowerShell gets its own read step
  (PSReadLine's, if it was loaded) and the user's prompt; bash its PROMPT_COMMAND entries,
  SIGINT and SIGPIPE dispositions, and DEBUG trap, then PS1 and readline; zsh its prompts,
  precmd and preexec functions, line widgets, and prompt options, then ZLE reading the
  terminal. Host test `a_kernel_without_hello_in_time_continues_at_raw_level` (all four shells).
* **Runs.** A fresh token per run; a marker with another token, or out of order (a second start,
  an end before the start, an output marker after the first), is removed and logged at debug
  level. The run ends when both its end marker and its `finished` have arrived (two streams);
  meanwhile the host takes no terminal output; `finished` gets 1 s *(tunable)*. Live input and
  interrupts that arrive before the start marker wait for it, in one queue (the kernel takes
  Ctrl-C as a key between runs and discards type-ahead); at the start marker they are written in
  their order through the input writer (Ctrl-C as the byte `0x03`). The host decides
  `Interrupted`. The start marker's type-ahead count goes into `run_started` (host 1.1).
* **Completion (host 1.1).** A daemon's `complete` goes to the kernel as K-0 `complete` only
  while the kernel is idle (its `ready` after the last run line has arrived, no run handed over)
  and no completion is outstanding; otherwise it is answered `busy` at once (`unavailable` for a
  kernel without `complete`: zsh, Raw level, a closed channel). Items: the kernel's, each
  replacing the K-0 `replaced` text (which must end the text before the cursor, otherwise no
  items), without empty items or items with control characters, at most 4,096. An answer goes
  back only on the connection its question came on. A question waits for the kernel at most 1 s
  *(tunable; the longest daemon deadline)*, then it is answered `busy` and the late answer is
  dropped by its request number; the kernel counts as busy until it answers. A run submitted
  during a completion is handed over but its `run` line waits in the host until the kernel is
  done with the completion (its answer, or its `ready`). An interrupt for that held run is the
  way out of a completion that does not end (host.md "Completion"): Ctrl-C goes to the kernel
  and the run is withdrawn, `Interrupted` without `run_started`. bash runs completion functions
  with the user's SIGINT disposition, so Ctrl-C abandons the completion and the kernel says
  `ready` again (the host answers that question `busy`). **Known difference: PowerShell's
  `TabExpansion2` cannot be stopped.** PowerShell takes Ctrl-C as a key while idle, and its
  console host stops no pipeline inside `PSConsoleHostReadLine` (ConsoleHost's break handler
  stops only its executor's pipelines; an exception there would also make the console host
  fall back to its own `ReadLine`), so `TabExpansion2` runs to its end and the key is discarded
  as type-ahead at the next run; until then each run submitted waits and can be withdrawn, and
  one that never returns holds the kernel until terminate or kill. One
  throw-away `complete` (`Get-ChildIt`) warms the shell's completion system once the kernel has
  been idle for 1 s *(tunable)* with no run handed over, so that a first run does not wait
  behind it.
* **PSReadLine history (finding 3 closed).** `AddToHistory` still fails until PSReadLine's own
  `ReadLine` has run once (its history and file lock are created there, `DelayedOneTimeInitialize`
  in its `ReadLine.cs`, BSD-2-Clause, read for this). So the kernel calls `AddToHistory` when
  PSReadLine is initialized and otherwise appends each run (and `add-history` text) to
  `(Get-PSReadLineOption).HistorySavePath` as PSReadLine writes it: line breaks as a backtick
  and LF, under PSReadLine's named mutex (`PSReadLineHistoryFile_` and the FNV-1a hash of the
  path, lower case on Windows, each character as its low byte then its high byte), only with
  `HistorySaveStyle` `SaveIncrementally`, not when its add-to-history handler keeps the line in
  memory only (the default handler does that for lines that look like secrets), and not a
  repeat under `HistoryNoDuplicates`. Test `psreadline_history_gets_every_run` (a test-local
  `HistorySavePath`). Only while the session has the PSReadLine module loaded (`Get-Module`; a
  user who removed it is never given it back) and its options come from
  `PSConsoleReadLine::GetOptions()`. The append is only for the PSReadLine versions a builder
  verifies, 2.0 and 2.4: test `psreadline_history_lock_is_psreadlines_own` reads PSReadLine's
  own lock name by reflection (`GetHistorySaveFileMutexName`), compares it with the kernel's,
  holds the lock from another process of the session, and checks that the kernel skips the line
  meanwhile and that the file stays whole: passed on EC2 with 2.0.0 (Windows PowerShell 5.1) and
  2.4.5 (PowerShell 7.6, Windows and Linux). With any other version (2.3 included, although its
  code is the same as in 2.0.0 and 2.4: no builder has it) the line stays in the session
  history only. On POSIX a .NET named mutex is local to
  the Unix session (PSReadLine's lock does not exclude another terminal either); the kernel
  takes the same lock as PSReadLine there.

* **A late Ctrl-C (M1-10 review round 4).** Contract test `interrupt_at_the_end_of_a_run`
  failed now and then (Windows PowerShell 5.1, a Ctrl-C 15 ms after a 300 ms run's end): the
  next run ended at once with no output. The console host had made the Ctrl-C a signal (the
  run had Ctrl-C as a signal, `TreatControlCAsInput` off), and PowerShell's break handler,
  which stops the pipeline running at that moment, ran only after the next run had been read:
  it stopped the read step (the run was started and ended empty) or the next run itself. The
  kernel now takes Ctrl-C as a key from the moment the run's pipeline ends (the first thing its
  prompt does), and after a run that failed (`$?` false) or that no prompt of the kernel's
  ended (a stopped pipeline), where a late signal comes from, it says `ready` only 100 ms
  *(tunable)* after the end: a late stop lands in that wait, where it only starts the read
  step again; the next run is read after it. After a run that succeeded it says `ready` at
  once (queued runs, Run all, and a Tab right after a run pay nothing; M-05's 15 ms). A
  Ctrl-C typed in that wait is a key, discarded at the next run like other type-ahead.
  **Narrowed, not closed:** a stop that comes more than 100 ms late, or after a run that
  succeeded although the Ctrl-C reached it, can still land inside `Serve` after a `run` line
  was read; that run then ends at once without running. Contract test
  `interrupt_at_the_end_of_a_run` covers it (Ctrl-C from 240 to 345 ms into a 300 ms run).

## Prompt level (M1-10)

cmd.exe and Git Bash (any MSYS2 or Cygwin bash on a Windows host) run at **Prompt** level
(ADR-102), and a Full-level PowerShell whose kernel does not start continues at Prompt level
before Raw (spec §4.2). Code: the prompt markers in `src/marker.rs`, the plans in
`src/bootstrap.rs`, `src/scripts/prompt.bash`, the Prompt prompt of `kernel.ps1` (`$toPrompt`),
the host side in `crates/console-session/src/engine_prompt.rs`. Tests: `tests/contract/prompt.rs`
(the shells from their plans in the pinned ConPTY, bytes printed as evidence),
`apps/console-host/tests/prompt.rs` and `full.rs` (through the host binary),
`engine_prompt_tests.rs` (the engine).

**Markers** (OSC 7711, no per-run token, so unverified, spec §4.9): `A;STATUS;DISCARDED;NONCE`
first in every prompt (the status of the line before, empty for cmd; type-ahead the prompt
dropped), the directory as OSC 9;9, `B;NONCE` last in the prompt, and (Git Bash) `C;NONCE`
first in `PS0`. NONCE (32 hex digits) is made by the integration for the session and kept where
no program the shell starts can read it (bash: variables never exported, which `PS1`/`PS0` only
name, made with allexport and xtrace off, also when `SHELLOPTS` turned them on, and `A` made
the same way; PowerShell: the global state); the host learns it from the first prompt that
settles and takes no marker without it as a boundary. cmd has none: its `PROMPT` is in every
program's environment. A PowerShell transcript (often on by Group Policy) records the prompt
text with `B;NONCE` in it (the prompt function returns it); `A` is written with
`[Console]::Write` and is not in the transcript, so printing a transcript forges no prompt
today (a `B` alone is no boundary); a later change that moves `A` into the returned text would
change that. A program that reads the transcript file learns the nonce, like one that reads the
shell's variables.

| Shell | How the prompt is marked | Status | Echo of the typed line | Type-ahead |
|---|---|---|---|---|
| cmd.exe | `PROMPT` in the launch environment wraps the user's (default `$P$G`); `/k <System32>\chcp.com 65001` (Console's own text, no file) | none (`Unknown`, §3.4) | the run's output starts at the first line that ends with the typed line | read by cmd right after its prompt, which therefore never settles: the line runs as part of the run it was typed into |
| Git Bash | `--rcfile prompt.bash`: loads the user's files (login files when asked), `PROMPT_COMMAND` first keeps `$?`, last drops type-ahead and makes `A` and the directory (`cygpath -w`, only after a `cd`); `PS1` starts with `A` and ends with `B`; `PS0` starts with `C`; bracketed paste on; `chcp.com 65001` once | `$?` | everything up to `C`; without `C` (a line bash did not run) only lines that end with the typed text | dropped and counted at the next prompt |
| PowerShell (kernel did not start) | the kernel wraps the user's `prompt` (no channel, a closed one, or a language mode that forbids the kernel); the prompt text is made before `A` | `$?` and a native program's `$LASTEXITCODE`, as for an end marker | as cmd (PSReadLine draws the line) | dropped and counted, except after a kernel let go of a channel that ended (the session may be at Raw level) |

**Whose prompt, and when to type** (review rounds 1 and 2). A cmd prompt counts once it has
*settled*: `B` is the last shown text and the terminal shows nothing for 150 ms *(tunable)*;
escape sequences (the console host's `CSI 6 n`, cursor moves) are not shown text, and the
prompt's own last line shown again (an in-box ConPTY repaints it on resize) is no other text.
The first bash or PowerShell prompt counts the same way, and its nonce becomes the session's
(start-up output that looks like a prompt and is followed by a question teaches nothing; a
later prompt marker replaces one that has not settled; the wait for the first prompt, with its
fallback to Raw level, goes on until one counts); later prompts with the nonce count at their
`B`. A run is typed only at a prompt that counts, after
150 ms without shown text (after a bash or PowerShell prompt shown text restarts the wait; after
a cmd prompt only the next prompt does): one bracketed paste and Enter when the shell has
bracketed paste on (Git Bash), otherwise one line and Enter at a time, the next at the next
prompt or at the continuation prompt (`More? `, `>> `) once that is the last shown text and the
terminal is quiet. What the terminal shows from `A` is held: dropped with the prompt, output if
`B` does not follow within 2 s *(tunable)* or a cmd prompt does not settle. A run whose `C`
(bash) or echo (cmd, PowerShell) never came ends `Unknown`; one the host interrupted
`Interrupted`, and so does one a Ctrl-C key it wrote ended (review rounds 3 and 4, also at
Full level: the status is 130 or STATUS_CONTROL_C_EXIT, or the run ended within 1 s of the key
with no other key after it, whatever its status). `run_started` when the text is
typed. A run that waits for the prompt is withdrawn by an interrupt (never typed). A prompt
marked while a Full-level kernel starts no longer ends that start (a profile can print one); it
is replayed once the host gives up on the kernel (unless text was shown after it), and a shell
with Prompt level to continue at gets the hello timeout also without a fallback run.
**Evidence** (EC2 Windows Server 2025, pinned ConPTY, runs `20261120-024009-5dc0`,
`20261120-025357-9fe9`):

* The pinned ConPTY asks the terminal for the cursor position (`CSI 6 n`) whenever a console
  program starts to read, and draws the echo at the answered position. cmd's prompt arrives in
  one piece with the markers in order (`A`, OSC 9;9, prompt text, `B`). PSReadLine redraws the
  typed line once per character it takes (21 redraws for `Write-Output 'ck-one'`), on one row.
* Git Bash: readline turns bracketed paste on before every prompt; a pasted two-line text runs
  as one line with one prompt after it and one `C` per command; the job notice (`[1]+ Done`)
  comes before the next prompt, inside the next run. Under MSYS2 a Ctrl-C gives `$?` 130 (the
  status bug of finding 7 was the loop's, fixed in the Linux round): interrupt to prompt 129 ms
  (probe), interrupt to `run_finished` 206 ms through the host; cmd 9-10 ms.
* **MSYS2 type-ahead (finding 7's "1 of 15 bytes"):** a timed `read -N 4096 -t 0.001` returns
  after the first byte (MSYS2 reads the console a byte at a time and the timeout ends the
  read), so the first version dropped one byte and bash ran the rest (`cho ck-typed-ahead`:
  command not found). The prompt now reads on while a read gets anything (10 ms timeout).
* First prompt: cmd 47-137 ms, Git Bash (login shell) 0.8-1.3 s, PowerShell from its Prompt plan
  0.6-2.6 s.
* **ConPTY's coordinates.** The host clears its emulator's screen at every prompt (the prompt is
  not output), while the console host keeps its own buffer. The two agree again because the
  pinned ConPTY asks the terminal for the cursor position when a program starts to read and
  the emulator answers. When the host takes no terminal output for a while (no daemon reads:
  spec §6.5), that query goes unanswered in time, and the console host then draws at its own
  coordinates: in one test whose daemon did not read for 1.5 s, the next run's echo landed
  below its output, so the echo was not the first line and stayed in the output. A daemon
  reads continuously, so this needs a daemon that stops reading while a prompt is drawn; the
  same clear happens at every Full-level boundary (spec §5.3). Not fixed here; a follow-up in
  the M1-10 report.
* Type-ahead through the host: Git Bash drops and counts all of it (22 bytes: `echo
  'ck-typed-ahead'` and Enter); PowerShell's Prompt-level prompt too (30 bytes:
  `Write-Output 'ck-typed-ahead'` and Enter).
* **Round 1** (runs `20261120-041753-ca04`, `20261120-042456-b839`, and the gate in the report):
  markers as in the table, the nonce in `A` and `B` (bash and PowerShell, also in `C`); first
  prompt cmd 37 ms, Git Bash 749 ms, pwsh 943 ms, Windows PowerShell 2.4 s. cmd read a line
  typed ahead into `ping` only after its prompt had been quiet for 150 ms (both runs), so the
  prompt settled, the line ran as background output between the two runs, and the next run had
  exactly its own output. A cooked read's echo (`[Console]::ReadLine`, `set /p`, `read`) is
  drawn with an absolute cursor position at the answered position, and the program's output
  after it comes before the shell's next prompt marker (probe "read after a forged prompt").
  Interrupt to `run_finished` through the host: cmd 160 ms (the 150 ms quiet included), Git
  Bash 227 ms, pwsh 27 ms.
* **Round 2** (gate runs in the report): a profile that prints a prompt with a nonce and then
  asks (`read -r -s -p`, `Read-Host -AsSecureString -Prompt`) leaves the session waiting for a
  prompt that settles; with a 4 s hello timeout it fell back to Raw level, the question in the
  fallback run, nothing typed. A typed line of 158 characters: cmd's echo and PSReadLine's both
  wrap as one line and are found. After such a line PSReadLine pads its next redrawn line with
  blanks to the margin, and the console host continues the run's first output in that wrapped
  row: echo and output arrived as one line (`Write-Output 'ck-still-works'`, 51 blanks,
  `ck-still-works`), the run's output went to background output, and the run ended `Unknown`.
  The host now finds an echo whose blanks end a row and takes the rest of the line as output.
* **Rounds 3 to 5** (gate runs in the report): Ctrl+C typed into a run as a key (no
  `interrupt`) ends it `Interrupted` when it ended the program (its status says so, or the run
  ends within 1 s of the key with no key after it, whatever its status: Linux `ping`, which
  prints its summary and exits 0; PowerShell's `Start-Sleep`, `$?` false): `ping -t` under PowerShell 7
  and 5.1 at Full level (M1-08's desktop Scenario F had `Failed` with STATUS_CONTROL_C_EXIT),
  cmd, Git Bash, and PowerShell at Prompt level; `sleep 600` under bash, zsh, and pwsh on
  Linux (no 130). The Python REPL takes Ctrl+C and goes on: after `exit()` the run is
  `Succeeded` (bash, zsh on Linux).
* A learned nonce seen again on a later prompt is the shell's (review round 4): it is never
  learned again for the session.
* **Resizes and pastes (M2-13;** MSYS runtime 3.6.10, bash 5.3.15, runs
  `20261120-205209-a2ac`, `20261120-211426-ac1c`): readline handles SIGWINCH only once it reads
  typed text. After a resize at the idle prompt nothing is shown, even 1 s later; the next
  paste brings the redraw of the prompt's last line (`\r\e[K\r$ ` and `B` once more), and when
  that redraw comes between the paste's `ESC` and `[200~`, readline takes the `ESC` alone
  (visible bell) and runs `[200~echo …` (exit 127): 1 of 32 pastes after a resize and 150 ms of
  quiet, 1 of 32 typed 0-30 ms after one, 0 of 12 a second after one; none without a resize
  (52), with a resize right after the paste or while the run ran (44), or while the shell
  started (8). The host now types a
  space and a backspace before bash's next paste after a resize (readline redraws then), holds
  a resize while bash has not taken a paste, and drops a `B` drawn again at the prompt with its
  row (before: 6 `$` background cells in 50 runs through the daemon with 10 resizes).

**Known differences at Prompt level** (beyond Full level's):

* Boundaries and status are unverified. bash and PowerShell: a program cannot forge a boundary
  (the nonce), but anything that reads the shell's variables can, and start-up output that
  prints a prompt and then reads without showing text (`read -s` without `-p`), or has a
  silent step after it, can be taken for the first prompt, like cmd's below. Then the shell's
  own prompts carry another nonce: when one settles while a typed run was never shown taken
  (bash: no `C` with the learned nonce; PowerShell: no echo) and the learned nonce was never
  seen on a later prompt, the run ends `Unknown` and the shell's nonce is learned; a PowerShell run whose echo was seen keeps waiting for a prompt with
  the learned nonce (the host logs "prompt markers with an unknown nonce keep settling"; ending
  the run's program does not help, ending the session does).
* A genuine first prompt that never settles (a start-up background job prints within 150 ms
  after it, every time) is never taken: with a fallback run the session falls back to Raw level
  after the hello timeout; without one it waits (after a Full-level start that was given up,
  for the hello timeout too, then without a level).
* cmd: a prompt printed by a
  program counts if it is the last thing shown before the program reads the terminal without
  showing anything (`set /p x=` without a question) or shows its question only after the quiet
  period: the next run is typed into that program.
  A cmd started inside a run inherits `PROMPT`, and its settled prompt ends the run.
* cmd: shown text at an idle prompt (a `start /b` program's output) holds the next run until
  the next prompt, which only typing brings (an interrupt withdraws the waiting run); a partial
  line typed ahead (no Enter) shows after the prompt, so the run it was typed into stays live
  until the user ends the line or interrupts; `echo off` in a run hides the prompt and with it
  the markers; a run that changes the code page leaves it changed; Tab in the typed text
  completes file names, as typed.
* Continued lines are typed at `More? `/`>> ` when that is the last shown text: a program the
  first line started that asks with text ending in `More? `/`>> ` would get the next line.
* Git Bash: a prompt framework that rewrites `PROMPT_COMMAND` order (bash-preexec's install)
  can move the kernel's first entry, so `$?` may be the framework's; a run that replaces
  `PROMPT_COMMAND` ends the marking. Type-ahead is dropped also in a session that fell back to
  Raw level (a rare path: the first prompt did not come in time).
* PowerShell at Prompt level: a run that replaces `prompt` ends the marking. After a fallback,
  the replayed prompt's directory is not taken (the launch's stays until the next prompt).
* The echo rule (cmd, PowerShell): a typed line the shell shows differently (cmd's Tab
  completion) never starts the run's output: the run ends `Unknown` with its output as
  background output. The live screen of a run shows the echoed line on its first row while the
  run is live (only its finished output drops it).
* A Raw-level session that fell back from Prompt level keeps the shell's prompt markers; they
  are removed from its output and make no boundary.

## M3-05: zsh's completion, fish's channel, fish at Prompt level

### zsh: `complete` through compsys

The gap of round 3 (item 11) is closed: the zsh kernel announces `complete` and answers it with
zsh's own completion system, inside ZLE, without a second pseudoterminal (`zshrc.zsh`,
`__ck_complete`). Between runs the kernel sits in its `zle-line-init` widget, from which it can
call widgets: it puts the text into `BUFFER` (cursor at the end of the text before it), calls a
completion widget of its own (`zle -C __ck_complete_widget complete-word __ck_completer`), and
empties the buffer again. `__ck_completer` runs `_main_complete` with `compadd` replaced by a
function that asks the builtin for the matches a call would add (`compadd -O`), records each as
zsh would insert it in place of the current word (`$IPREFIX`, the `-i`, `-P` and `-p` prefixes,
the match quoted with `${(q)…}` unless `-Q`), and then adds them as usual, so that compsys sees
matches (no fallback completers, no "no matches" message). Then `compstate[insert]` and
`compstate[list]` are emptied: nothing is inserted, listed, or drawn, and `nobeep nolistbeep`
keep the bell silent. What each item replaces is the current word up to the cursor
(`$IPREFIX$PREFIX`). A shell whose startup files did not run `compinit` gets it at the first
request (`compinit -D -i`: no dump file, insecure directories left out silently, never a
question). Completion functions run with the channel closed to their programs (the kernel's
descriptors are close-on-exec, as before).

Evidence (Linux arm64): run `20261123-031845-1766` (`nextest run -p console-kernel`, 246/246):
`ech` → `echo` in three requests (35, 17, 17 ms; the first loads compsys), a file name with a
space → `ck-file\ one.txt`, a completion defined by a run (`compdef`) → `ck-alpha ck-beta`,
nothing visible between the runs around the requests; run `20261123-032912-bb7c` with the
builder's tools (`CK_REMOTE_BUILDER=1`): with oh-my-zsh (its own `compinit`, the git plugin)
`ech` in 28 ms and `git chec` → `checkout checkout-index check-attr check-ignore check-mailmap
check-ref-format` in 33 ms (`replaced` = `chec`).

Known differences: matches that compsys adds with a suffix (`-S`, a directory's `/`) come without
it; a word in quotes (`'my fi`) is completed without its opening quote in `replaced`.

### fish: the channel and `begin … end N<&- M>&-`

Round 5 left fish at "not adopted" with one way to try: wrap each run in a block that closes the
inherited descriptors for everything the block starts. Measured on EC2 (run
`20261123-031845-1766`, `fishprobe::fish_channel_and_block_redirections`, fish 3.7.0): the probe
(`probe.rs`) reports `absent` or `live` for both descriptors; each run's text was wrapped as the
kernel would wrap it.

| Where the program starts | Both descriptors |
|---|---|
| a run, unwrapped (today's kernel) | live |
| a run's command in the block | absent |
| a function the run calls, a pipeline, a background job (`&`), `eval`, `fish -c` | absent |
| a **command substitution** in the run (`echo (prog)`) | **live** |
| a command substitution with its own `N<&- M>&-` | absent |
| an `--on-variable` handler the run triggers (`set -g v 1` in the block) | **live** |
| `fish_preexec`, `fish_postexec`, `fish_prompt` handlers | **live** |
| `fish_command_not_found` (an unknown command in the block) | **live** |
| a completion's `-a '(…)'` during `complete -C` | **live** |

fish runs command substitutions and event handlers with an I/O chain of their own, not the
block's, so the block's redirections do not reach them. fish 3.7 has no other means: no
close-on-exec, no `exec` with only redirections, and the descriptors must stay open in fish for
the kernel's own reads. **The gap cannot be closed with fish 3.7**: programs started by runs (a
command substitution is one) and by the handlers fish calls around a run keep reaching the
channel, which the K-0 principle forbids. fish's Full-level kernel stays not adopted, with its
tests: `plan` gives fish the Prompt-level integration also for a launch that asks for Full level, and
only `plan_with_unadopted_kernels` (`#[doc(hidden)]`, for the contract suite and these probes) plans
the kernel. §13.6 keeps fish's row.

### fish at Prompt level

Spec §4.2 runs a shell that fails Spike K at Prompt level. `prompt.fish` (a `vendor_conf.d` file
in a data directory of its own, `fish-prompt-data`, so that a Full-level fish of the same build
never loads it) marks fish's prompts the way `prompt.bash` marks Git Bash's: `A;STATUS;DISCARDED;
NONCE` and the directory as OSC 7 before the user's prompt, `B;NONCE` after it, `C;NONCE` at
`fish_preexec`. The nonce is 128 bits from `/dev/urandom`, in a global variable that is never
exported; type-ahead is dropped and counted with GNU `dd`, as in the Full kernel; the right and
mode prompts are emptied (fish draws them after `B`). Evidence: run `20261123-033757-2d14`,
`prompt::fish_marks_its_prompt`: first prompt in 381 ms, `A`/`B` with one nonce, the user's
prompt between them, no right prompt after `B`, `C` once per accepted two-line paste, status 0,
1 and 3, the nonce in no program's environment, a run's own `fish_prompt` wrapped at the next
prompt.

**The prompt fish draws is the markers alone.** After a visible prompt fish moves its cursor
back over the line: `ESC [K`, `CR`, `ESC [11C` follow `B` (the same run's evidence, a prompt 11
columns wide). The session host's Prompt-level engine takes the `CR` for text shown after the
prompt, so fish's first prompt (which must settle before the host trusts the nonce) was
cancelled and no prompt ever counted: no `kernel_hello` (the end-to-end M-05 of fish timed out
waiting for the kernel to be idle, same run). Console's editor shows no prompt of fish's anyway,
so `prompt.fish` now draws only the markers: the user's `fish_prompt` still runs (a theme's
state, a hook), its output discarded. Then fish writes nothing after `B` (run
`20261123-040244-d118`: `fish_carriage_returns_after_the_first_prompt 0`; Ctrl-C ends a run with
130 in 4 ms; 20 bytes of type-ahead dropped and counted), and the host takes the first prompt:
`kernel_hello` at Prompt level and a run through the real host (same run). `level_of` runs fish
on POSIX hosts at Prompt level; `console-host::prompt`
`fish_runs_at_prompt_level_through_the_host` checks runs, statuses, `cd`, two lines and `exit`
through the host, and the end-to-end M-05 measures it (`bench.md`).

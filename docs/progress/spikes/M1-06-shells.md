# M1-06 — Shell integration against real shells (Spike A, part 1)

Work package M1-06 · spec §5.4, §5.5 items 3–5, §6.6, §14.3 Spike A · ADR-008, ADR-021 · 2026-11-14

Machine: Windows 10 Home 22H2 (build 19045), 12 cores. Shells: PowerShell 7.5.13 installed as
a .NET tool (PSReadLine 2.3.6), Windows PowerShell 5.1.19041 (PSReadLine 2.0.0), Git Bash
(bash 5.2.15, MSYS2), cmd. Every session ran through the pinned ConPTY 1.25.261109001
(`console_pty::pin::dev_dir()`, hashes checked by the harness). zsh and fish are not
installed. Other builds and the machine's user ran programs at the same time, so every
timing below is indicative only.

Every session ran with `USERPROFILE`, `HOME`, `APPDATA` and `LOCALAPPDATA` pointing into a
fresh temporary directory. No user file was read or written: profiles, rc files and history
files were the tests' own. No test opens a window (a pseudoconsole has none; helper programs
are started with `CREATE_NO_WINDOW`).

## 0. Blocked: review finding 1, and what happened on this machine

**Finding 1 is open.** PowerShell runs the user's profiles before the `-Command` text, so a
program that a profile starts inherits `CONSOLE_NONCE` (pinned by the test
`known_gap_a_program_started_by_a_profile_inherits_the_nonce`, pwsh 7.5 and 5.1).

The fix that was decided, to start PowerShell with `-NoProfile` and to load the four profile
files from the inline text after the nonce has left the environment, was written: each
profile ran as a nested pipeline on the current runspace, dot-sourced into the global scope,
with errors merged into `Out-Default`, which keeps PowerShell's behaviour for an error in a
statement (the profile goes on) and for a `throw` (only that profile ends). It is commit
`552e733` and it is **not in use**:

- **Microsoft Defender refuses to start PowerShell with that command line.** It classifies
  it as `Trojan:Win32/ClickFix.ZZI!MTB` and `CreateProcessW` fails with "Access is denied",
  for `powershell.exe` and for `pwsh.exe`, with every combination of user arguments the
  tests use.
- **What that did on this machine:** in one test run every PowerShell session was refused
  (27 tests), and one more in a manual reproduction, at 21:49 on 2026-11-14. Defender
  recorded them as two detections of that one threat with ten command lines. Every recorded
  resource is a command line; nothing was executed, nothing was quarantined, no file was
  touched (read from `Get-MpThreatDetection` and the Defender
  event log; no Defender setting was read for writing or changed). **The machine's user may
  find these entries in Defender's protection history and may have seen notifications.
  They come from this test run and need no action.**
- **What was not done:** no variant was tried to find out which construct Defender objects
  to. That would mean running candidate command lines against a person's live antivirus,
  one alert per attempt, while they use the machine. It needs the user's decision.
- **What is in the branch now:** the launch that ran all day without a detection
  (`-NoExit -Command <text>`, PowerShell loads the profiles itself), plus the exit-code fix
  of finding 11. It was checked with one test first and then twice with the whole suite:
  no Defender event.

This is a product finding, not only a test problem: an inline PowerShell text that loads
profile files looks like an attack to the most common antivirus on Windows. The same may hold
for other long inline texts in future. Options for the decision:

1. With the user's consent, find the construct that triggers the detection (candidates: the
   nested pipeline `[powershell]::Create(…).AddScript(…).Invoke()`, the dot-sourcing of a
   path built at run time, `Clear-History` for the bootstrap's history entry, the combination
   with `-NoProfile`), then choose a form that is not flagged, and report the false positive
   to Microsoft.
2. Keep profile loading by PowerShell and deliver the nonce to PowerShell some other way than
   the environment, so that nothing a profile starts can inherit it: for example a named pipe
   that the bootstrap reads once (the pipe name is not secret if the pipe serves one read to
   the session's own process). This needs code in the session host and one more ADR-008
   change, and the text that reads the pipe has to pass the same antivirus.
3. Accept the gap for PowerShell and say so: programs that the user's own profile starts can
   read the nonce of that session.

## 1. Results: shell × test

Tests are in `crates/console-shell/tests/live` (through ConPTY) and `tests/piped.rs`
(through pipes). "pass" means the test asserts the behaviour and passed in the final runs.

| # | Test | pwsh 7.5 | PowerShell 5.1 | Git Bash | cmd |
|---|---|---|---|---|---|
| 5 | Start-up `H`, `W`, `P`, `I`; command → `X` (exact line), `E;0`, `W`, `P`; failing command → its code; empty or blank line → `W`, `P` only | pass | pass | pass | — |
| 6 | `cd` reported with `W` in the shell's own syntax, including a directory named `dir é 日本` | pass (`C:\…`) | pass (`C:\…`) | pass (`/tmp/…`, MSYS2 syntax) | pass (OSC 9;9) |
| 7 | Output without trailing newline: `E` right after the output, next `P` after `E`, only markers in between | pass ¹ | pass ¹ | pass | — |
| 8 | Ctrl-C during a command, and on a line being edited | pass: `E;1` | pass: `E;1` | pass: `E;130` | pass: next prompt |
| 9 | Nonce invisible to programs run from the prompt, and absent from the output outside OSC 7711 | pass | pass | pass | pass (cmd gets no nonce) |
| 10 | Profiles load exactly once, in order, and leave what they leave without Console; `-ExecutionPolicy Restricted` still integrates; `-NoProfile` respected; a profile that throws | pass ² | pass | — | — |
| 10 | **Known gap:** a program a profile starts sees `CONSOLE_NONCE` | pinned | pinned | — | — |
| 11 | Non-ASCII output is UTF-8; a native program's UTF-8 bytes round-trip; code page 65001; typed non-ASCII arrives intact in `X` | pass | pass | pass | pass (`type` of a UTF-8 file, `chcp`) |
| 12 | Nested shell without injection is silent | pass (→ Git Bash) | pass (→ Git Bash) | pass (→ `"$BASH"`) | — |
| 13 | cmd `PROMPT`: `D`, `A`, OSC 9;9, `B` with `aid=cmd` and `level=prompt` around each command; no exit code; no OSC 7711 | — | — | — | pass |
| — | Exit code is not taken from a stale `$LASTEXITCODE` (`-ErrorAction Ignore`, same native code twice) | pass | pass | — | — |
| — | Multi-line command in `X` with its line feed; 3500-byte line cut at 3000 with flag `t` | pass | pass | pass | — |
| — | The user's own `PROMPT_COMMAND` (string, array) and a function called from `PS1` see `$?` and `PIPESTATUS` of the user's pipeline (`false \| true \| (exit 3)` → `1 0 3`, negated pipelines too), on the path for bash ≥ 5.1 and on the one for older bash; live and through pipes | — | — | pass | — |
| — | Integration directory named `it &%TEMP%!x$y 'q' (z);=,^ é日本` | no directory | no directory | pass | pass |
| — | Open channel without a nonce (remote variant): OSC 133 with `aid`, OSC 9;9 / OSC 7, no OSC 7711 | pass | pass | pass | — |
| — | User startup files load once (`.bash_profile` / `.bash_login` for login, `.bashrc` otherwise); user `PS1`, `PROMPT_COMMAND`, aliases keep working | — | — | pass | user `PROMPT` kept: pass |
| — | `DEBUG`-trap hook (the path for bash < 4.4), forced on bash 5.2 | — | — | pass | — |
| — | A line hidden from history is not guessed (`X` without a command line) | — | — | pass | — |
| — | Manual install in `~/.bashrc` plus injection: one hello, verified channel only | — | — | pass | — |
| — | Cursor-position requests: present at every prompt; unanswered, every command waits | — | pass | — | — |

¹ Between the output and `E` the console host inserts `CSI 6 n` and a `CSI row;col H`
  (§3.1). They come from the host and print nothing; the test removes them before comparing.
² PowerShell 7.5 itself refuses PSReadLine under `Restricted` (§2.1): the session then has
  prompts, exit codes and the directory but no `X`, and the hello says `partial`.

**Test runs.** Final code: `nextest run -p console-shell`, `128 tests run: 128 passed,
0 skipped`, three times in the last round, and Defender recorded nothing during them (read from
its event log afterwards). Four of the 128 pass without checking anything because their shell is
missing, and say so on standard error (visible with `--success-output final`):

```
SKIP: zsh is not installed on this machine; its piped test did not run.
SKIP: zsh is not installed on this machine; its syntax check did not run.
SKIP: fish is not installed on this machine; its piped test did not run.
SKIP: fish is not installed on this machine; its syntax check did not run.
```

Runs that failed during this work package for reasons outside the integration, recorded
rather than left out:

1. One run with seven start-up timeouts during a stall of the whole machine (tests that never
   use ConPTY were 15 to 100 times slower in the same run). The reviewer saw the same kind of
   failure under synthetic load. Since then no wait has a limit of its own: every wait may
   use what is left of one budget per test (95 s for all its sessions together; teardown
   steps get 2 s each once it is used up), which keeps the whole test under nextest's 120 s.
   A slow machine no longer fails a test that would have finished, and a shell that really
   hangs still fails with its output in the message, not by a kill.
2. One run in which the harness's process-tree check took processes of the machine's user
   for descendants of a session (§3.2). Fixed.
3. One run in which Defender refused every PowerShell session (§0).

zsh and fish: scripts and plans are written and unit-tested; their live and syntax tests skip
here. **Unverified, pending CI.** The bash tests in `tests/piped.rs` run here and are written
to run on Linux and macOS as well (pending CI).

## 2. Answers the brief asked for

### 2.1 Does the profile load by itself with `-NoExit -Command`?

**Yes: every profile, exactly once, in PowerShell's order, before the `-Command` text runs,
in PowerShell 7.5 and in Windows PowerShell 5.1** (two profile files in the test; their
function, alias, variables with and without a scope prefix, prompt function, and `$PROFILE`
with its note properties are the same as in a PowerShell started without Console). The text
does not load them again.

That order is also the problem of §0: the nonce is still in the environment while the
profiles run.

How it is checked without touching a user file: PowerShell derives `$PROFILE` from the
Documents folder, and Windows derives that from `%USERPROFILE%` (the registry value is
`%USERPROFILE%\Documents`). The session's `USERPROFILE` points at a temporary directory, so
the profiles are files the test wrote.

Under `-ExecutionPolicy Restricted`:

- **Windows PowerShell 5.1:** prints the usual "cannot be loaded because running scripts is
  disabled" for the profile, once; PSReadLine loads; the inline text runs; the session is
  fully integrated (`H … full`, `X`, `E`).
- **PowerShell 7.5:** before anything of Console's runs, PowerShell asks "Do you want to run
  software from this untrusted publisher?" for PSReadLine's own `PSReadLine.format.ps1xml`
  (default answer: do not run), then prints "Cannot load PSReadline module. Console is
  running without PSReadline." and the profile refusal, once. The text still runs and
  degrades as designed: `H;pwsh;<pid>;1;partial`, then `P`, `I`, `E` with the exit code, `W`,
  and no `X`. PowerShell asks the same question again whenever a command loads another module
  (seen with `Get-ExecutionPolicy`). This is PowerShell's behaviour with or without Console;
  it was seen in the hermetic test home and with a pwsh installed as a .NET tool, and should
  be re-checked with an MSI install.

The policy is never changed: the plan adds only `-NoExit -Command <text>`.

**History (finding 6).** PowerShell records the `-Command` text as entry 1 of `Get-History`,
in 7.5 and in 5.1 (measured: one entry before the user has typed anything). It is the engine
history of that session only, not PSReadLine's history file. It is not removed: that needs
`Clear-History` inside the launch text, a command that wipes traces and that antivirus
heuristics look for, and after §0 no such thing is added without a decision. The script does
count on the entry: the first prompt reports no command for it.

### 2.2 What Ctrl-C (byte 0x03) produces

| Shell | During a running command | On a line being edited |
|---|---|---|
| pwsh 7.5 | `E;1`, then `W`, `P`, `I` | `W`, `P`, `I`; no `X`, no `E` |
| Windows PowerShell 5.1 | `E;1`, then `W`, `P`, `I` | `W`, `P`, `I`; no `X`, no `E` |
| Git Bash | `E;130`, then `W`, `P`, `I` | `W`, `P`, `I`; no `X`, no `E` |
| cmd | `^C`, then the next prompt: `133;D;aid=cmd`, `133;A;aid=cmd`, OSC 9;9, `B` | not tested |

All four rows are asserted by tests. An interrupted command always ends with an `E` (cmd: a
bare `D`); a cancelled edit gives a new `P` and no command.

### 2.3 Gating of the live tests

`tests/live` is behind `#![cfg(windows)]` (it uses `console_pty::conpty`, a Windows-only
module) and inside that behind a run-time check for each shell and for the pinned ConPTY,
which prints a visible `SKIP:` line. The library has no OS-specific code. `tests/piped.rs`
and `tests/hygiene.rs` build on every platform and skip at run time. Their one `cfg(windows)`
is in `tests/support/mod.rs`: the process-creation flag that starts helper programs without a
window exists only on Windows. `cargo xtask hygiene` (rule 6) reports exactly these two
places until `crates/console-shell/tests/` is on its allow-list.

## 3. Findings other work packages need

### 3.1 The terminal must answer `CSI 6 n` (pinned ConPTY)

After output that the pinned console host passes through without interpreting (every
OSC 7711, also OSC 133), the host no longer knows where the cursor is. The next time a
program reads the cursor position (PowerShell and PSReadLine at every prompt and after every
command, MSYS2 bash at every prompt), the host sends `ESC [ 6 n` to the terminal and waits
for the report.

Measured by `powershell::unanswered_cursor_requests_delay_every_command` (Windows PowerShell
5.1, five commands each way, busy machine): 12 requests for 6 prompts in both sessions;
command round trip with answers (the harness reports row 1, column 1) minimum 13 ms, median
21 ms; without answers minimum 512 ms, median 524 ms. The test asserts the requests and a
lower bound of 400 ms for the unanswered session.

Seen once and not reproduced in a test: in a session without answers (pwsh 7.5, the prompt
right after a command interrupted with Ctrl-C), three characters typed during that wait were
lost and the session did not react for more than 120 s.

So the daemon's terminal has to answer DSR 6 from its own cursor promptly, in order, on the
session's input. After the report the host emits a `CSI row;col H`; with a truthful report
this should be a no-op, which the session-controller work package has to confirm (the harness
does not model a screen).

### 3.2 Other facts

- **Process ids.** `H`'s process id is the shell's own (`$PID`, `$$`). It is the id of the
  process Console started only for Windows PowerShell. Git's `bin\bash.exe` and a pwsh
  installed as a .NET tool are launchers that start the real shell, and MSYS2 numbers
  processes itself. Use the id as the `aid` only.
- **Marker order at a prompt:** `E` (if a command ran), `W`, `P`, prompt text, `I`. `W` is
  sent at every prompt, not only after a change. `H` comes once, before the first `W`.
- **`I` can repeat** when the shell redraws its prompt. Treat `I` in the input state as a
  no-op.
- **Native programs under PowerShell:** the console host emits an OSC 0 title between the
  program's output and `E`.
- **Git Bash exports `PS1`** (its `/etc/bash.bashrc`). The scripts never put the nonce into
  `PS1` or `PS0`: both only name shell variables, which a nested shell does not have.
- **Startup files in Git Bash.** bash is built with a system bashrc and reads
  `/etc/bash.bashrc` by itself before `--init-file`. In login emulation `/etc/profile`
  sources it again, so that system file is read twice. The user's own files are read once.
- **`PIPESTATUS` (corrected in the last review round).** bash gives `$?` and `PIPESTATUS`
  back after `PROMPT_COMMAND` has run, so the next command line and a command substitution
  in `PS1` see them whatever a hook did. Inside a **string** `PROMPT_COMMAND` it does not:
  what follows Console's hook saw `PIPESTATUS=(3)` instead of `(1 0 3)`. The earlier
  statement here that the hooks break nothing was wrong; the earlier tests read the value
  at the next command line, where bash had already put it back. Now:
  - bash 5.1 and later: Console turns a string `PROMPT_COMMAND` into an array with the
    user's text as one entry. bash runs every entry of an array with the user's statuses.
    Visible to the user: `PROMPT_COMMAND` is an array; text appended with `+=` lands in the
    first entry, which still works.
  - bash older than 5.1: the string stays, and between the hook and the user's text runs a
    pipeline of subshells of the same shape, which is the only thing that sets `PIPESTATUS`
    for the commands after it (a function or `eval` leaves one entry). It costs one fork per
    command of the user's pipeline, only after a pipeline, only when the user has a
    `PROMPT_COMMAND`. **Limit:** a pipeline of more than eight commands is given back as
    its result only (`PIPESTATUS` has one entry). This path was run on bash 5.2 by forcing
    it, not on an older bash.
  - A negated pipeline (`! a | b`) keeps the statuses of its commands and its own result.
  - zsh: precmd functions that run after Console's are expected to see `pipestatus`
    untouched, because zsh restores it after each hook function. That is reasoning, not a
    test result; the piped zsh test asserts it, pending CI.
- **A process tree built from parent ids is not trustworthy on Windows.** Process ids are
  reused, and a process keeps the id its parent had at creation. The harness once took a
  game launcher that the machine's user had started for a descendant of a Git Bash session
  and failed the test. Nothing was done to it: the harness only reads the process table, and
  a session ends through its own Job Object. The harness now accepts a parent link only when
  the child is not older than the parent and compares creation times when it asks whether a
  process is still alive. `console-pty`'s test helper `host_children` filters by parent id
  and name only and can give the same false failure.
- **`detect_shell`** does not call `System32\bash.exe` (also `Sysnative`, `SysWOW64`) bash:
  it is the WSL launcher. It sees only the text, so a bare `bash` is still "bash": callers on
  Windows must pass the resolved path, and `plan_injection` plans nothing for a bare bash in
  a Windows session. The tests never start a bare `bash` on Windows; they use Git's path or
  `"$BASH"`.

### 3.3 Who can see the nonce (finding 3)

| | pwsh 7.5, PowerShell 5.1 | bash | zsh (unverified) | fish (unverified) | cmd |
|---|---|---|---|---|---|
| Programs the user runs from the prompt | clean (tested) | clean (tested, Git Bash) | clean by design | clean by design | no nonce at all |
| The user's start-up files and what they start | **see it** (§0) | clean: the wrapper takes the nonce before it sources them (tested: `.bash_profile` and `.bashrc` start a child and both report no nonce) | clean by design: the `.zshenv` shim takes it first | unverified, **probably exposed to the user's own `conf.d` snippets**: fish is expected to read its directories one after the other (user, system, vendor), so they run before `000-console.fish` whatever its name | — |
| System start-up files that run before the integration | all profiles (they are all "before") | `/etc/bash.bashrc` where bash is built with a system bashrc (Debian, MSYS2): sees it (by construction; not tested, the file is not ours to change) | `/etc/zshenv`: sees it | system and vendor snippets that sort earlier: see it | — |
| Code running inside the shell | `& $__ConsoleShell.Text 'P' ''` returns a marker with the nonce; no variable or table holds it | `set`, `declare -p` print `__console_nonce` | `typeset -H`: value hidden in listings, readable by name | `set` prints `__console_nonce` | — |
| Output outside OSC 7711 | never (checked on every byte of every live test) | never (same) | — | — | — |

**Windows launcher shims:** Git's `bin\bash.exe` and a pwsh installed as a .NET tool are
launchers that start the real shell and stay alive as its parent. The script removes the
variable from the real shell's environment; the launcher process keeps the environment it
was started with, nonce included, for the life of the session. A process of the same user
that may read another process's memory can take it from there. This is the Windows
counterpart of the `/proc/<pid>/environ` exposure below, limited to those two launchers.

Code inside the shell is an accepted residual: it runs as the user, in the session, and can
already do everything the user can. A user who pastes a `set` listing publishes the nonce of
that one session.

**Linux and macOS:** the environment a process was started with stays readable by processes
of the same user for as long as the process lives (`/proc/<pid>/environ` on Linux, `ps e` on
macOS and Linux), whatever the shell does to its own variables afterwards. So on those
systems removing the variable does not take the nonce away from same-user processes. On
Windows the environment block is the live one; after the removal the value is gone from it.

### 3.4 Requirement on the OSC scanner (finding 12)

OSC 9;9 (cmd's `$P`, PowerShell's open channel) and the window title carry paths as **raw
UTF-8**. The second and third byte of a UTF-8 character can be `0x9C`, the 8-bit string
terminator: `本` is `E6 9C AC`. A scanner that treats `0x9C` as `ST` cuts such a path in two.
The scanner must end an OSC only at `BEL` or at the two-byte `ESC \`, and must not interpret
C1 controls in a UTF-8 stream. The live tests run a directory named `dir é 日本` through
OSC 9;9 for cmd; `tests/live/harness.rs::scan_osc` is written that way. OSC 7711 and OSC 7
are not affected: their arguments are base64url or percent-encoded ASCII.

## 4. Deviations from ADR-008 and the spec (proposals; the ADR is not edited here)

Marked **[ADR]** where ADR-008 needs an amendment.

1. **[ADR] PowerShell and the profiles.** As decided in the review, the bootstrap should load
   the profiles after the nonce is gone; that is blocked (§0). Today PowerShell loads them
   and the gap of §0 exists. ADR-008 decision 5 has to record the outcome of the decision
   in §0.
2. **[ADR] `H` has a fourth argument:** `full` or `partial` (prompts, exit codes and
   directory, but no command lines). Absent means `full`.
3. **[ADR] `X` may come without an argument:** output start, command line unknown
   (`OutputStart { command: None }`), see §4a.
4. **[ADR] Truncation flag is ASCII `t`** as `X`'s second argument (the parser also accepts
   `…`). Scripts cut the command line at 3000 bytes; the parser tolerates a character cut in
   half when the flag is present.
5. **Command text keeps LF and TAB** (already ADR-021 decision 4); a directory keeps no
   control character.
6. **[ADR] fish (unverified):** the plan starts fish with `--features no-mark-prompt`, the
   documented per-session switch for fish's own OSC 133 (feature `mark-prompt`, fish 4.0;
   the `no-` form is documented from 4.0.6), and the script reports every boundary on the
   verified channel (`P`, `X`, `E`, `W`, `H`; no `I`: fish has no hook after the prompt
   text). Open: (a) fish 4.0.0–4.0.5 may not honour `no-mark-prompt`. (b) fish documents
   **no way to turn off its OSC 7** (sent at every prompt since 4.3); least-bad: the session
   controller drops an open-channel OSC 7 that arrives while no open-channel context is
   active in a session whose verified shell has sent `W`. (c) Whether a fish older than 4.0
   accepts an unknown name in `--features` is not stated in its documentation and must be
   checked in CI before fish sessions are enabled.
7. **[ADR] cmd `PROMPT`** carries a fixed `aid` and a prompt-level declaration (ADR-021
   decision 2). Exact bytes at every prompt (`ST` = `ESC \`):
   `ESC]133;D;aid=cmd ST`, `ESC]133;A;aid=cmd ST`, `ESC]9;9;<cwd> ST`, prompt text,
   `ESC]133;B;aid=cmd;level=prompt ST`. The variable's value is
   `$e]133;D;aid$Qcmd$e\$e]133;A;aid$Qcmd$e\$e]9;9;$P$e\$P$G$e]133;B;aid$Qcmd;level$Qprompt$e\`
   (`$Q` is cmd's code for `=`). See §4b for the rest of cmd.
8. **`InjectionRequest` has an `env` field** (the session environment, read only): zsh's
   `ZDOTDIR`, fish's `XDG_DATA_DIRS` and cmd's `PROMPT` are chained to, not replaced.
9. **Only plainly interactive invocations are injected.** Other arguments (`-c`, a script
   file, `-Command`, `-File`, `--norc`, `--rcfile`, …) give `IntegrationLevel::None`:
   program and arguments unchanged, no nonce.
10. **Open-channel forms** of the remote variant: `133;A;aid=<pid>`, `133;B;aid=<pid>`,
    `133;C;aid=<pid>`, `133;D;<code>;aid=<pid>`, and `133;D;aid=<pid>` without a code; OSC 7
    for POSIX shells, OSC 9;9 for PowerShell on Windows. No command line on the open channel.
11. **bash login emulation** also runs `~/.bash_logout` at exit when the user has no `EXIT`
    trap; the system bashrc may be read twice (§3.2).
12. **bash older than 4.4** uses a `DEBUG` trap, only when the user has none (otherwise the
    hello says `partial`). A command line that is only a subshell `( … )` is not seen by a
    `DEBUG` trap and gets no `X`/`E`.
13. **PowerShell exit code:** 0 when `$?` is true; `$LASTEXITCODE` when a native program ran
    in this command line (PowerShell stores a new object for it each time, so the script
    compares references, not numbers) and left a non-zero code; else 1. `E` has no code when
    the line executed nothing (no history entry).
14. **[ADR] Where the nonce lives inside the shell** (§3.3): PowerShell a closure; zsh a
    variable with `typeset -H`, and the input-start marker comes from the line editor's
    `line-init` hook, not from `PS1`; bash and fish a plain shell variable.
15. **bash turns a string `PROMPT_COMMAND` into an array** on bash 5.1 and later, so that the
    user's entries keep seeing `PIPESTATUS` (§3.2).

### 4a. bash and `HISTCONTROL=ignoreboth` (finding 5): no correct source exists

bash gives a script the accepted command line in one place only: the history list. With
`ignoredups` alone, a line that was not recorded equals the newest entry, and the script
reports it. With `ignorespace` or `ignoreboth` (Ubuntu's default) "not recorded" has two
causes, a repetition or a leading blank, and nothing bash exposes tells them apart:

- `PS0`, `PROMPT_COMMAND` and prompt escapes (`\!`, `\#`) see numbers, not the line.
- `BASH_COMMAND` in a `DEBUG` trap is the first simple command, printed again from the parse
  tree: no leading blank, aliases expanded, the rest of the line missing.
- `READLINE_LINE` exists only inside a `bind -x` command.

Two ways to get the line anyway were rejected because they change the user's shell:

- binding Enter to a macro that runs a `bind -x` capture before `accept-line`: it replaces
  the user's own Enter bindings in three keymaps, makes older bash versions redraw the
  prompt, and misses lines that are accepted another way (`operate-and-get-next`,
  `edit-and-execute-command`);
- adding a sentinel entry to the history at every prompt so that every typed line is
  recorded: the sentinel is what the user gets when they press Up.

So a repeated command under `ignoreboth` is reported as `X` without text, and the text is
never guessed. The session controller can fall back to the text on screen between `I` and
`X`, labelled as not verified. zsh and fish hand the line to their hooks; PowerShell returns
it from `PSConsoleHostReadLine`.

### 4b. cmd (finding 8)

- **`chcp 65001`** is run once at start by `<integration_dir>\console-init.cmd`
  (`@chcp 65001>nul`), because cmd has no start-up file and the PTY adapter passes what
  follows `/K` as data. What the user can notice: `chcp` answers 65001 instead of the OEM
  page (437 or 850); programs that read or write the console as bytes now do so in UTF-8,
  so `type` of a UTF-8 file is right and `type` of a file in the OEM page is wrong, the
  reverse of a plain cmd window; batch files saved in the OEM page with non-ASCII text in
  them are read as UTF-8. Programs that use the Unicode console API are not affected.
- **When the user passed arguments to cmd** (`/K something`, `/D`, …) the plan leaves them
  alone and adds nothing: the session stays in the OEM code page and spec §6.6 is not met
  for it. Closing that needs the session host to set the code page, or a rule for merging
  with the user's `/K`.
- **A user `PROMPT` that already carries OSC 133 or OSC 9;9** (a Windows Terminal setup) has
  those sequences taken out, and Console's own are put around the remaining text, so that
  `Partial` means the same for every cmd plan: `aid=cmd`, `level=prompt`, each boundary
  once. Other sequences in the user's prompt (title, colours) stay. **This is best effort:**
  a filter on the text, not a parser of cmd's prompt codes. It takes `$$e]133;…` (a literal
  dollar sign followed by text) for a sequence, it ends a sequence at the first terminator
  (a payload with a sequence inside it leaves its tail behind), and it does not see
  sequences written with raw ESC bytes. Three tests pin these cases as they are.

## 5. ADR-008 amendment request: nonce transport on Linux and macOS (not implemented)

Proposed text for decision 4:

> On Linux, macOS and inside WSL2 the nonce is **not** passed in the environment, because the
> initial environment of a process stays readable by every process of the same user
> (`/proc/<pid>/environ`, `ps e`) for the life of the shell. The session host passes it in
> one of two ways, chosen per shell:
>
> 1. **An inherited descriptor.** The host creates a pipe, writes the nonce and closes the
>    write end, and starts the shell with the read end as descriptor 3 and
>    `CONSOLE_NONCE_FD=3`. The injected script reads one line from the descriptor, closes it,
>    and unsets the variable, before it sources any user file. The descriptor number is not
>    a secret. Nothing the shell starts later inherits an open descriptor.
> 2. **A one-shot file**, for shells whose start-up cannot read from a descriptor early
>    enough: a file with mode 0600 in a per-user directory with mode 0700, its path in
>    `CONSOLE_NONCE_FILE`. The script reads it, removes it, and unsets the variable, before
>    it sources any user file. The host removes the file itself if the shell has not done so
>    within a few seconds, and then treats the session as not integrated.
>
> On Windows the nonce stays in `CONSOLE_NONCE`: the environment block of a process is its
> live one, and the script removes the variable before the first prompt.
>
> Residual on every platform: a process of the same user that may read the shell's memory
> can read the nonce. The nonce authenticates presentation metadata only.

Three things the amendment has to say as well:

- **The descriptor is reachable from outside until it is read.** On Linux a process of the
  same user can open `/proc/<pid>/fd/3` between the spawn and the script's read. A pipe can
  be read once: if a thief reads first, the script finds nothing and the session is not
  integrated. The theft fails closed, but the thief has a nonce nobody else uses, so the
  host must treat "the shell read nothing" as "this nonce is burnt".
- **Prefer a FIFO in `$XDG_RUNTIME_DIR` to a regular file** for form 2: the directory is
  per user, mode 0700, on a memory file system; a FIFO gives the same read-once behaviour
  as the pipe and leaves nothing on disk. A regular file is the fallback where there is no
  runtime directory (macOS).
- **`console-pty` needs a contract change** for form 1: `SpawnSpec` has no way to pass an
  extra inherited descriptor to the child today.

This also closes the bash and zsh rows "system start-up files" of §3.3 only in part: a
system bashrc that runs before `--init-file` would still inherit the open descriptor. The
descriptor form therefore needs the read end to be closed by the wrapper as its first
statement, and the system file's own children remain a gap that only a shell hook before
system start-up files could close.

## 6. The reviewer's proposal "rekey at hello" (assessment only; not implemented, not run)

The proposal: the nonce in the environment (N0) is only a bootstrap token. The script makes
a second nonce N1 inside the shell and sends one hello, `H;…;N1`, authenticated by N0. The
controller accepts exactly one such hello and from then on only N1; a second hello with N0
makes the session `Unverified`.

**What it buys.** Today whoever learns the environment nonce can forge verified markers for
the life of the session. With rekeying, N0 is worth something only until the first hello.
Everything that leaks N0 later (the initial environment on Linux and macOS, the Windows
launcher shims) can then only send a second hello, which turns the session `Unverified`: a
downgrade that is visible, not a forgery. A program that a PowerShell profile starts is in a different position, because it
runs **before** the script: it can send the first hello with a nonce of its own. The real
script's hello is then the second one and the session becomes `Unverified`. So that gap
changes from "can forge silently" to "can deny verification", which is fail-closed.

**What each script would need: a cryptographic random source inside the shell.**
- PowerShell 5.1 and 7: `System.Security.Cryptography.RandomNumberGenerator`. No obstacle,
  but it changes the bootstrap text, which has to pass the antivirus question of §0 first.
- bash 5.1 and later: `SRANDOM` (32 bits per read, four reads). Older bash has nothing
  built in: `/dev/urandom` through `od` or `head`, one fork at start-up.
- zsh: no built-in source that is documented as cryptographic; `/dev/urandom` through
  `sysread` (module `zsh/system`) or a fork.
- fish: `random` is not cryptographic; `/dev/urandom` through `od`, one fork.
- cmd: not applicable (no nonce).

**Flaws and conditions I see.**
1. **A session whose script never says hello.** If the script does not run or stops early
   (constrained language mode, an `exec` in a start-up file, a crash), a program that knows
   N0 can send the only hello and is then verified for good. The controller needs a rule for
   that, for example: a hello counts only if it arrives before the first prompt marker and
   carries the process id the host expects where the host can know it; or the plan tells the
   controller that this session cannot integrate.
2. **N1 is as listable inside the shell as N0 is today** in bash and fish (`set`). Nothing
   changes there.
3. **N1 travels through the terminal stream in the hello.** Anything that records the raw
   stream has it, as it has the nonce of every marker today. No change.
4. **The hello becomes a message with a secret argument** and with "exactly once"
   semantics: `parse_verified` needs the bootstrap token and the session nonce as two
   inputs, and the controller needs the one-hello state. ADR-008 decisions 2 and 4 change.
5. It does not remove the need for §5 on Linux and macOS, but it makes that amendment much
   less urgent: with rekeying, reading `/proc/<pid>/environ` later yields only a downgrade.

I see no flaw that makes it worse than today, and it closes the PowerShell profile gap far
enough to be acceptable without `-NoProfile`, provided condition 1 is handled.

## 7. Not verified

- zsh and fish in any form (not installed): scripts, the `ZDOTDIR` shims, the fish feature
  switch, the order of fish snippets, and their remote snippets. Pending CI.
- bash on Linux and macOS; bash older than 5.1 itself (the `DEBUG` hook and the pipeline
  that rebuilds `PIPESTATUS` were run on bash 5.2 by forcing those paths).
- PowerShell on Linux and macOS (OSC 7 form of the open channel).
- The PowerShell and fish remote install snippets end to end (the PowerShell one parses
  under both PowerShells; the bash one was run end to end through pipes).
- PSReadLine's prompt colouring after a failed command behind the wrapped
  `PSConsoleHostReadLine`.
- Constrained language mode (the script returns before doing anything).
- PowerShell 7 from an MSI install under `Restricted`.
- Which construct of commit `552e733` Defender objects to (§0).

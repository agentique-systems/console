# M1-15 — Rekey at hello (ADR-008 Amendment B) in `console-shell`

Work package M1-15 · spec §5.4 rule 2, §6.6, §13.1 · ADR-008 Amendments A and B · 2026-11-14

Machine: Windows 10 Home 22H2 (build 19045). Shells: PowerShell 7.5 installed as a .NET tool,
Windows PowerShell 5.1, Git Bash (bash 5.2.15, MSYS2), cmd. zsh and fish are not installed.
Every live session ran through the pinned ConPTY in a temporary home directory. Other builds
and the machine's user ran programs at the same time.

## 1. What changed

The value a shell finds in its environment is no longer the session nonce. It is a
**bootstrap token** (N0, `CONSOLE_BOOTSTRAP_TOKEN`) that is good for one thing: the injected
script makes the **session nonce** (N1) inside the shell and announces it once.

```text
hello:          ESC ] 7711 ; <N0> ; H ; <shell> ; <pid> ; <version> ; <level> ; n=<N1> ST
every marker:   ESC ] 7711 ; <N1> ; <verb> [ ; args ] ST
```

`<N0>` and `<N1>` are 32 lowercase hex digits (128 bits). `<level>` is `full` or `partial` and
is required in a hello. `n=<N1>` is the fifth argument; later arguments are ignored. The
grammar, the 4 KiB limit and the other verbs are ADR-008's. `INTEGRATION_VERSION` is now `2`.

Two additions to the grammar (round 2 of this work package added the first use by PowerShell
and the second form):

- **`H` under N1** restates the hello. bash uses it to correct `full` to `partial`, PowerShell
  to correct `partial` to `full` when PSReadLine is loaded after start-up (§3). It can never
  change the nonce or the process id.
- **`H` under N0 without `n=`**, level `none`:
  `7711 ; <N0> ; H ; <shell> ; <pid> ; <version> ; none`. A script that cannot make a nonce
  spends the token with it (§3, §4).

**Spec §5.4 rule 2 per shell** (the reviewer's judgement, adopted): **bash: met**, tested on
Git Bash, unverified on unix. **zsh:** as bash by construction, unverified. **PowerShell:
narrowed**: a program that a profile starts has a head start until the injected text says
hello, and is the sole announcer if that text never runs. **fish: narrowed** in the same way
for snippets fish reads before Console's, by reading only, unverified.

How shells are started did not change. The PowerShell launch arguments are the same
(`-NoExit -Command <text>` after the user's own); the text differs by the rekey lines and by
the removal of the hello at its end.

## 2. Controller side: `SessionAuth`

`SessionAuth::new(token)`, `.expect_pid(pid)`, `accept(&mut self, payload: &[u8]) -> AuthOutcome`,
`state()`, `poison_reason()`, `shell_pid()`, `level()`, `revoke()`.

| State | Payload | Outcome | Next state |
|---|---|---|---|
| `Unused` | hello under N0 that is acceptable | `Verified(Hello)` | `Verified` |
| `Unused` | hello under N0 that is not acceptable | `Poisoned(InvalidHello)` | `Poisoned` |
| `Unused` | anything else, including N0 with another verb | `Rejected` | `Unused` |
| `Verified` | marker under N1 | `Verified(marker)`, or `Rejected` when malformed | `Verified` |
| `Verified` | any hello under N0 | `Poisoned(ConflictingHello)` | `Poisoned` |
| `Verified` | anything else, including N0 with another verb | `Rejected` | `Verified` |
| `Poisoned` | anything | `Poisoned`, with the reason of the first cause | `Poisoned` |
| any | `revoke()` | — | `Poisoned` (`Revoked`, unless poisoned already) |

Acceptable: well-formed fields; N1 is 32 lowercase hex digits, not all zero, not N0; the
process id is the bound one when the controller bound one.

**`PoisonReason`** and what each should tell the person at the session (also in the type's
documentation):

| Reason | When | For the person |
|---|---|---|
| `ConflictingHello` | a hello under N0 after a valid one | "Two senders announced themselves as this session's shell; one is a program that got hold of the start-up token. Console cannot tell which is the shell and trusts neither." A visible notice: this is the reason that points at something imitating the shell. |
| `InvalidHello` | the first hello under N0 cannot be accepted | "The shell integration announced itself in a way this version does not accept." Usually harmless: an older script is still installed, or the shell had no secure random source and said so. A status line, not an alarm. A damaged or deliberately malformed hello gives the same reason. |
| `Revoked` | the controller called `revoke()` | "Console ended verification itself": the shell exited, or did not announce itself in time. |

**The type holds neither secret.** It keeps SHA-256 fingerprints of N0 and N1 and compares
fingerprints in constant time (`subtle`). The fingerprint of N0 is kept while the session is
`Unused` and `Verified` (it is what recognises a second hello) and is dropped, with the one
of N1, when the session is poisoned. The fingerprint type has no `==` (a compile-time check
in the tests): the constant-time comparison is the only one.

`Debug` of an outcome and of a marker shows a command line and a working directory as their
lengths (`<15 bytes>`), so a caller that logs an outcome cannot log what a user typed.

**No oracle.** For a payload whose first field has no authority the outcome depends on the
payload's shape only (`MissingNonce` for a lone field, `NonceMismatch` otherwise, `Oversized`
before anything is read). N0 with a verb other than `H` gets the same `NonceMismatch` as a
random value, in both live states. A specific parse error is returned only to a sender that
presented N1.

### 2.1 Decision: a hello under N0 is final (the token is burnt)

A hello that presents N0 and cannot be accepted **poisons** the session. It does not leave
the token usable.

- *If it left the token usable (availability):* whenever the genuine hello is refused (a
  script defect, a damaged sequence, a process id the controller did not expect), the token
  stays good. Another holder of N0 can then send the only acceptable hello and is the
  verified sender from then on: a silent forgery.
- *Burning (safety):* a holder of N0 can poison a session with a deliberately malformed
  hello. It can do that anyway with a well-formed second hello, so burning gives an attacker
  nothing new. The scripts check their nonce before they send it, so a genuine hello that
  is not acceptable should not occur.

The brief's baseline ("rejected and consumes nothing") is therefore not what is built; the
outcome for such a hello is `Poisoned(InvalidHello)` (the review agreed). A hello from a
script of version 1 (no `n=`) is such a hello: a stale script on disk gives a poisoned
session, not a trusted one.

### 2.2 For the adapter to the session engine

Read at `worktree-agent-a1e7cadbd960469ca`, head `f705e58`
(`crates/console-blocks/src/engine/marker.rs`): `MarkerVerifier::verify(&mut self, payload:
&str) -> Verification { Verified(VerifiedMarker), Rejected, Poisoned }`. The adapter calls
`accept(payload.as_bytes())`.

| From `accept` | For the engine |
|---|---|
| `Verified(marker)` | `Verified`, `aid` = `shell_pid()` as decimal text (read after the call), event below |
| `Rejected(MarkerError::UnknownVerb(_))` | `Verified` with `VerifiedEvent::Other` (authentic, a verb of a later version) |
| any other `Rejected(_)` | `Rejected` |
| `Poisoned(reason)` | `Poisoned`, with the same reason: `ConflictingHello`, `InvalidHello`, `Revoked` |

| `console_shell::VerifiedMarker` | Engine event |
|---|---|
| `Hello { shell, pid, version, level }` | `Hello { shell, version }`; `pid` is the `aid`; `level` has no field in the engine and is kept by `SessionAuth::level()` |
| `PromptStart` | `PromptStart` |
| `InputStart` | `InputStart { prompt_level }`, with `prompt_level = (level() == Partial)`: no output start will follow |
| `OutputStart { command: Some(text), truncated }` | `OutputStart { command: Some(CommandText { text, truncated }) }` |
| `OutputStart { command: None, .. }` | `OutputStart { command: None }` |
| `CommandEnd { exit }` | `CommandEnd { exit }` |
| `Cwd(path)` | `Cwd(path)` (already decoded and stripped of control characters) |

Notes for the engine and console-mux:

- **`&str` is fine at the seam.** Every authentic payload is ASCII. If the scanner converts
  lossily or strips control characters first, a payload can only stop matching.
- **The scanner must drop an over-long OSC 7711, not cut it.** A payload cut inside the
  base64 text of `X` could still decode, to a shorter command line.
- **On `Poisoned`, the `Verified` label is withdrawn from the whole session**, closed blocks
  included (ADR-021, amendment on losing verification; §4).
- A session in the `Partial` level under PowerShell still sends `E` with an exit code; whether
  the engine's prompt-level context keeps that code is for the adapter's tests to show.
- **After `Poisoned(InvalidHello)` from a script that spent its token, open-channel markers
  follow** (OSC 133, OSC 7 or 9;9): the script goes on reporting there. Whether the engine
  segments by them after a lost verification is the engine's decision; if it ignores them,
  such a session shows generic output blocks.

### 2.3 What the session host must do (also in the crate documentation)

1. Remove every `CONSOLE_…` variable (`is_reserved_env`) from the inherited environment and
   from a launch spec's overrides, set the session's own, then apply `InjectionPlan::env`.
2. Never log `InjectionPlan::env` (it holds N0 as a plain string; `Debug` of the plan redacts
   it, the field does not), and drop the plan and the environment block right after the spawn.
3. Call `revoke()` when the shell process exits, and when no hello arrived within a start-up
   deadline. Suggested default: 60 s from the spawn *(tunable)*: first prompts took 1 to 3 s
   in these tests, and this machine stalled every process for up to a minute under load. A
   start-up that waits for the person exceeds any deadline; the session then runs without
   integration and its status should say why.
4. On `Poisoned`, withdraw the label from the whole session and show the reason.

## 3. Scripts

Every script has two renderings. The **injected** one (what a launch plan starts) reads the
token; the **manual** one (remote hosts, a user's own startup file) has no line that names
it. For bash and zsh the difference is the launch wrapper, which was a separate file already.
PowerShell and fish have no wrapper: their source marks the lines with `# >>> injected only`
/ `# <<< injected only`, and the manual rendering is the source without those blocks. A unit
test checks that no manual rendering and no remote install snippet contains the token's
name, a random source, or a hello under a token.

Order in every injected rendering (unit-tested on the text): token out of the environment in
the first statements → nonce from the cryptographic source → hello → hooks.

| Shell | Where the rekey runs | Random source | Fork | Where N1 lives | Level in the hello |
|---|---|---|---|---|---|
| pwsh 7, Windows PowerShell 5.1 | first statements of the inline text (after the profiles, which PowerShell runs first) | `[System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes(byte[16])` | no | the closure, as before; in no variable | `full` when PSReadLine's function exists, else `partial`; restated as `full` under N1 when PSReadLine is loaded later |
| bash ≥ 5.1 | launch wrapper, **before any user file** | `SRANDOM`, four reads, only where `/dev/urandom` is readable | no | `__console_nonce`, not exported | `full`; restated as `partial` under N1 if a user file took the `DEBUG` trap (bash < 4.4 only) |
| bash < 5.1 | same | sixteen single-byte `read`s from `/dev/urandom` | no | same | same |
| zsh (unverified) | `.zshenv` shim, **before any user file** | one `read -k 16 -u 0` from `/dev/urandom` | no | `__console_nonce`, `typeset -H`, not exported | `full` |
| fish (unverified) | first lines of the vendor snippet | `od -An -tx1 -N16 /dev/urandom`, with `od` taken from `/usr/bin/od` or `/bin/od` and only then from `PATH` | one | `__console_nonce`, global, not exported | known: `full` when `base64` and `tr` exist |
| cmd | — (no token, no nonce) | — | — | — | — |

No script uses `RANDOM`, fish's `random`, the clock, or a process id (unit-tested on the
text). A script validates its nonce (32 hex digits, not all zero, not the token).

**A script that cannot make a nonce spends the token** (round 2): it sends the hello without
`n=` and with the level `none`, which the controller answers with `Poisoned(InvalidHello)`,
and goes on reporting on the open channel. Before, such a session kept a live token for
whoever had inherited it. Tested live for pwsh, Windows PowerShell and Git Bash and through
pipes for bash (`test05`, `…_the_token_is_spent`); zsh and fish skip.

fish and `od`: I know of no way to read binary data from `/dev/urandom` with fish built-ins
(`read` and `string` work on text and cannot hold a NUL byte), so fish keeps the one external
program; that it cannot be done is my reading of the documentation, not a test result. The
absolute candidates keep a `PATH` that an earlier snippet changed out of the choice where
`od` is in a usual place. **Unverified either way: fish is not installed here.**

What the documentation says, and what was run:

- `RandomNumberGenerator.Create()` and `GetBytes(Byte[])`: Microsoft Learn lists both for
  .NET Framework 1.1 to 4.8.1 and every .NET (checked 2026-11-14). `GetBytes(Int32)` is
  .NET 6+ and is not used. Run on pwsh 7.5 and Windows PowerShell 5.1.
- `SRANDOM` (bash(1), man7.org, checked 2026-11-14): "expands to a 32-bit pseudo-random
  number"; "The random number generator is not linear on systems that support /dev/urandom
  or arc4random(3)"; "If SRANDOM is unset, it loses its special properties". The script
  therefore requires `/dev/urandom` and treats four equal reads as "no source". That bash
  takes the numbers from the kernel (`getrandom`, `/dev/urandom`) is the brief's statement
  and my reading of bash's source from memory; the source was not read again here. Run on
  bash 5.2.
- bash's byte-wise `read -r -d '' -n 1` under `LC_ALL=C`: checked against all 256 byte
  values on bash 5.2 (a scratch script, not a test in the tree). The `/dev/urandom` path is
  forced on bash 5.2 by tests (`CONSOLE_REKEY_SOURCE=urandom`); it was not run on an older
  bash.
- zsh `read -k num -u n`: documented as reading characters, which are bytes without
  `MULTIBYTE` (zsh manual, checked 2026-11-14). **Not run.**
- fish: `od -An -tx1 -N` is POSIX. **Not run.**

`CONSOLE_REKEY_SOURCE` is a switch for tests, read and removed next to the token: `none`
(behave as without a source) and, for bash, `urandom`. It can take the source away or pick
the other cryptographic one, never a weaker one. No plan sets it, and the session host's
environment rule (§5) keeps it out of real sessions.

**Removed:** the paths by which a script loaded from a profile or rc file picked up an
inherited nonce (`console.ps1` read `CONSOLE_NONCE` in every rendering; `console.bash` and
`console.zsh` read `CONSOLE_NONCE` and the wrapper's hand-over variable). The manual
renderings now use a nonce only when it is a variable of this very shell that the wrapper
set after its hello, and drop a variable of that name that came from the environment.

**A defect of WP M1-06 found and fixed on the way** (bash older than 4.4): the check "install
the `DEBUG` trap only when the user has none" ran inside a function, where bash reports no
`DEBUG` trap unless `functrace` is on. The user's trap was replaced and the level was never
`partial`. The check now runs at the top level of the file. Limit that remains: a manual
install that is sourced from `~/.bashrc` cannot see a `DEBUG` trap either (`source` hides
it), so on such an old bash it still replaces one.

## 4. "A hello that never comes", and what a hello proves

A hello proves that its sender holds N0. **It does not prove that the sender is the shell.**

- **The process id in a hello is a claim.** `SessionAuth::expect_pid` makes the controller
  refuse (poison on) a hello under N0 that states another id than the process it started. A
  program that the shell started can look up its parent's id and state it:
  `test02_a_forger_that_says_hello_first…::windows_powershell` does exactly that, and its
  hello is accepted as the first. The binding stops a sender that does not state the id
  (`test02_a_forger_with_another_pid…`). It is a consistency check, not authentication.
- **Where not even that is possible:** Git for Windows' `bin\bash.exe` is a launcher and the
  shell reports an MSYS2 process id; a `pwsh` installed as a .NET tool is a launcher. The
  controller cannot name the shell's id in advance there, and the harness binds only
  Windows PowerShell. A sound binding (one a child of the shell cannot satisfy) is not
  possible for any shell inside Amendment B: it would need a channel only the shell can
  read, which is what the amendment decided against.

What the design guarantees, and what the tests show against real shells:

| Situation | Result | Test |
|---|---|---|
| Holder of N0 forges a marker with N0, before or after the hello | `Rejected` | test02, test03 |
| Holder says hello **after** the genuine one | `Poisoned`; nothing verified again | test02 "after" (pwsh, 5.1), test03 "after" (Git Bash) |
| Holder says hello **before** the genuine one | holder is the verified sender until the genuine hello, which poisons | test02 "before" (pwsh, 5.1), test03 "before" (Git Bash, a stage in front of the planned shell) |
| Program started from `~/.bashrc` | inherits no token (the wrapper said hello first) | test03 |
| The script runs but has no cryptographic source | the script spends the token: `Poisoned(InvalidHello)`, nobody is verified | test05 (pwsh, 5.1, Git Bash; piped bash) |
| The genuine script never runs | **a holder can send the only hello and stays verified until the controller revokes** | none: this is the residual |

When does the genuine script never say anything?

1. It cannot run: PowerShell in constrained language mode (the text returns at once; not
   tested, and not changed in round 2).
2. The shell's start-up never reaches it: a PowerShell profile that exits, blocks for ever,
   or runs another interactive shell as its last statement (that nested shell and everything
   in it inherit N0 for as long as it runs); a system-wide bashrc or `/etc/zshenv` that does
   the same.

What is built against it:

- **The hello is as early as each shell allows.** bash and zsh say it before any user
  startup file; a user file that exits or `exec`s no longer leaves the token unspent.
  PowerShell and fish have no earlier point than their first statements.
- **A script that runs but cannot rekey spends the token** (§3).
- **`SessionAuth::revoke()`** for what only the controller can know: the shell process has
  exited (whatever still writes to the session is not the shell), or no hello arrived within
  the start-up deadline (§2.3). The deadline has a cost: a slow but honest start-up (a
  profile that asks for a passphrase) then loses integration for the whole session, because
  the scripts send OSC 7711 instead of OSC 133.
- **Burn on any hello under N0** (§2.1).

### 4.1 The price of withdrawing trust: anyone with the token can un-verify a session

ADR-021's amendment makes a poisoned session lose the `Verified` label on **everything**,
earlier blocks included. That is what makes the head start of §4 harmless after the fact.
It also means, stated plainly:

- **Whatever holds N0 can strip the `Verified` label from a session's genuine history at any
  time**, by sending one hello under it. It needs no other ability than writing to the
  session's terminal.
- Who holds N0: on Windows, what a PowerShell profile started, and the launcher programs
  that stay alive with the start-up environment (Git's `bin\bash.exe`, a .NET-tool `pwsh`).
  **On Linux and macOS: every process of the same user**, through `/proc/<pid>/environ`
  (`ps e` on macOS). Removing the variable in the shell does not help there: until the script
  has removed it the live environment has it, and afterwards the kernel still shows the
  initial environment block the process was started with, for as long as the shell lives.
  Such a process still has to write into the session's terminal to use it, which a process
  of the same user generally can (the PTY's slave device is the user's).
- So on unix the verified label of a session is deniable by any same-user process for the
  whole life of the session. It cannot be forged that way, only removed, and the removal is
  visible (`ConflictingHello`).
- The label is therefore an attestation that can be withdrawn, never a permanent property.
  Anything that acts on `Verified` (automation, agent permissions) must check it at the time
  it acts, and nothing should treat "was verified a minute ago" as a fact.

Closing this would need a transport for N0 that other processes cannot read (the descriptor
of M1-06 §5), which Amendment B set aside. Nothing is built for it here.

## 5. Which `CONSOLE_*` variables a session may inherit (spec §6.6)

**None.** `console_shell::is_reserved_env(name)` is true for every name that starts with
`CONSOLE_` (ASCII case ignored, as Windows compares names). The session host:

1. removes every reserved variable from the base environment and from a launch spec's
   overrides;
2. sets the ones spec §6.6 and §8.2 name, with this session's values: `CONSOLE_SESSION_ID`,
   `CONSOLE_CROP_SOCKET`, `CONSOLE_CROP_TOKEN`;
3. applies `InjectionPlan::env` on top.

A plan sets these reserved names and no others (unit-tested): `CONSOLE_BOOTSTRAP_TOKEN`
(every shell but cmd), `CONSOLE_BASH_LOGIN`, `CONSOLE_USER_ZDOTDIR`, `CONSOLE_FISH_INJECT`,
`CONSOLE_FISH_XDG_DATA_DIRS`. The scripts remove all of them before the first prompt.
`CONSOLE_NONCE` no longer exists.

Why none: a daemon started from inside a Console session, or from a shell that a gate
configured with `CONSOLE_…` variables, would hand a session another session's identity and
CROP capability or a script switch; and a session without a script (cmd, `None` plans) has
nothing that would take a stray token out again.

The fragile test: `cmd::test13_cmd_prompt_markers` asked `set CONSOLE_` and failed whenever
the runner had any such variable. It now asks for `CONSOLE_BOOTSTRAP_TOKEN` and
`CONSOLE_NONCE` by name, and the harness builds session environments by the rule above.

## 6. Who can see what (replaces M1-06 §3.3)

| | N0 (bootstrap token) | N1 (session nonce) |
|---|---|---|
| Programs the user runs from the prompt | gone from the environment (tested: pwsh, 5.1, Git Bash) | never in an environment or on a command line (tested, incl. the command lines of the session's processes) |
| User startup files and what they start | PowerShell profiles: **see it**; bash, zsh: clean (tested for bash); fish `conf.d` of the user: probably see it | bash, fish: readable as a shell variable by the file itself, not by what it starts; PowerShell: not in a variable |
| System startup files that run first (`/etc/bash.bashrc`, `/etc/zshenv`), launchers, `/proc/<pid>/environ` | **see it** | never |
| Code running inside the shell | — | bash, fish: `set`/`declare -p` list it; zsh: by name; PowerShell: `& $__ConsoleShell.Text` returns a marker with it (unchanged, accepted) |
| Anything that records the raw terminal stream | in the hello | in the hello and in every marker (unchanged; F-41 stays) |
| The daemon's memory | **yes, until the spawn**: `InjectionPlan::env` holds it as a plain `String`, and so does the environment block the session host builds from it; neither is overwritten by this crate (the caller drops them promptly and never logs them, §2.3). The `BootstrapToken` overwrites its digits on drop (best effort). `SessionAuth` holds only a fingerprint, through `Unused` and `Verified`, and nothing once poisoned. | never as text: `SessionAuth` holds a fingerprint. The payload buffers of the scanner hold it while a marker is processed. |

Seeing N0 is worth one hello, with the results of §4, and the ability to un-verify the
session (§4.1). The unix transport by descriptor (M1-06 §5) is superseded for forgery:
reading N0 from `/proc/<pid>/environ` after the hello yields a downgrade at most. It is not
superseded for §4.1 and for the residual of §4.

## 7. Microsoft Defender

Read-only checks with `Get-MpThreatDetection` (no setting read for writing, none changed, no
exclusion). The newest entries before, during and after all runs are the two of 21:49 from
WP M1-06.

| Run | Window (local time, 2026-11-14) | Process creation | New detection |
|---|---|---|---|
| one live test, pwsh (`shells::test05_boundaries::pwsh`) | 23:22:42 – 23:24:20 (the test itself 2.9 s) | not refused | none (checked 23:24:24) |
| one live test, Windows PowerShell (`…::windows_powershell`) | 23:24:30 – 23:24:39 | not refused | none (checked 23:24:44) |
| first full suite | 23:24:54 – 23:25:48 | not refused | none (checked 23:26:51) |
| second full suite | 23:26:51 – 23:29:36 | not refused | none (checked 23:30:07) |
| reworked manual-install test alone, pwsh | 23:29:57 – 23:30:02 | not refused | none (checked 23:30:07) |
| the same, Windows PowerShell | 23:30:16 – 23:30:20 | not refused | none (checked 23:30:25) |
| third full suite | 23:31:55 – 23:32:46 | not refused | none (checked 23:32:53) |
| fourth full suite (final code of round 1) | 23:34:02 – 23:34:53 | not refused | none (checked 23:35:14) |

Round 2 (2026-11-15; the inline text changed by the lines that spend the token and restate
the level):

| Run | Window (local time, 2026-11-15) | Process creation | New detection |
|---|---|---|---|
| one live test, pwsh (`shells::test05_boundaries::pwsh`) | 00:02:08 – 00:02:46 (the test itself 2.2 s) | not refused | none (checked 00:02:51) |
| one live test, Windows PowerShell | 00:02:57 – 00:04:12 (the test itself 1.5 s; the rest was waiting for the build slot) | not refused | none (checked 00:04:17) |
| full suite | 00:04:23 – 00:05:01 | not refused | none (checked with the next row) |
| full suite (final code, no `CONSOLE_*` variable set) | 00:06:38 – 00:07:16 | not refused | none (checked 00:07:41) |

The forging programs of the tests are `cmd.exe` running a batch file from the test's home
and bash; no test starts a PowerShell from a profile. No live test passes
`-ExecutionPolicy Bypass` any more: `powershell::open_channel_without_a_nonce` now models the
manual install as a user has it (the script in `$HOME\.config\console`, one line in
`$PROFILE`, PowerShell started with `-NoLogo` only) and prints a visible `SKIP` where the
machine's own policy does not load profile scripts.

## 8. Tests

`nextest run -p console-shell`: `176 tests run: 176 passed, 0 skipped` on the final code, and
in the two runs before it (86 unit and property tests, 5 hygiene, 18 piped, 67 live through
ConPTY). The first full run had 4 failures, all fixed: three were the harness's own
(`test09` started its second session before it had ended the first), one was the M1-06 defect
of §3. Eight tests pass without checking anything because their shell is missing, and say so:

```
SKIP: zsh is not installed on this machine; its piped test did not run.      (3 tests)
SKIP: fish is not installed on this machine; its piped test did not run.     (3 tests)
SKIP: zsh is not installed on this machine; its syntax check did not run.
SKIP: fish is not installed on this machine; its syntax check did not run.
```

`powershell::open_channel_without_a_nonce` printed no `SKIP` on this machine: both
PowerShells loaded the test's profile under the machine's own policy.

| Brief | Where | pwsh 7.5 | PowerShell 5.1 | Git Bash | zsh, fish |
|---|---|---|---|---|---|
| 1 state table, property test, constant time | `src/auth.rs`, `src/token.rs` (unit) | — | — | — | — |
| 2 profile-started program cannot forge; hello before / after | `live/rekey.rs` test02 | pass | pass (bound pid; plus the wrong-pid case) | — | — |
| 3 the same for bash | `live/rekey.rs` test03 | — | — | pass (`~/.bashrc`; holder from before the wrapper, after; a stage before the wrapper, before) | — |
| 4 fresh N1 per session, clean environment, command lines, listings | `live/shells.rs` test09; `piped.rs` | pass | pass | pass (live and piped) | skip |
| 5 no cryptographic source | `live/rekey.rs` test05; `piped.rs` | pass | pass | pass (live and piped) | skip |
| 6 nested shell with an inherited token | `live/rekey.rs` test06; `piped.rs` | pass | pass | pass (live and piped) | — |
| 7 piped zsh and fish | `piped.rs`; script text in `src/scripts.rs` (unit) | — | — | — | skip (text checks pass) |
| 8 all M1-06 live tests | `live/**` | pass | pass | pass | — |
| 9 cmd test, environment rule | `live/cmd.rs` test13; `src/inject.rs` (unit) | — | — | — | cmd: pass |

`/etc/bash.bashrc` itself was not used: it is the system's file. The stage in front of the
planned shell has the same position (before the wrapper, with the token in its environment).

### 8.1 Round 2

`nextest run -p console-shell`: `182 tests run: 182 passed, 0 skipped`, twice, the second
time on the final code with no `CONSOLE_*` variable in the runner's environment (88 unit and
property tests, 5 hygiene, 18 piped, 71 live). The same eight tests skip at run time (zsh,
fish). No PowerShell test printed a `SKIP`.

| Follow-up | Where | Result |
|---|---|---|
| A script without a random source spends the token | `live/rekey.rs` test05 (pwsh, 5.1, Git Bash); `piped.rs` `…_the_token_is_spent`; `src/scripts.rs` (text) | one OSC 7711, `Poisoned(InvalidHello)`, open channel works; zsh, fish skip |
| Poison reasons | `src/auth.rs` (state table, property test with the reason in the model); every live forger test asserts its reason | `ConflictingHello` after a valid hello, `InvalidHello` for a first hello that is not acceptable (also the wrong pid where bound), `Revoked`; the first cause stays |
| Manual install in a profile plus injection (PowerShell) | `live/rekey.rs` `the_manual_install_in_a_profile_plus_injection_reports_once` | pwsh, 5.1: one hello, `Verified`, exact marker runs, no OSC 133 or 9;9 next to them, code page 65001 |
| PSReadLine loaded after start-up | `live/rekey.rs` `powershell_restates_its_level_when_psreadline_is_loaded_later` | pwsh, 5.1: hello `partial`, then `H … full` under N1 at the prompt after `Import-Module PSReadLine`, then `X`/`E` |
| `Debug` shows no session text | `src/auth.rs` `debug_of_an_outcome_shows_lengths_and_no_session_text` | pass |

Found on the way and fixed: the command that loaded PSReadLine lost its command end (the
prompt hook installed the read-line hook before it decided whether the command that had just
ended was read through it). It now ends with `E` like every prompt-only command.

The second new test takes PSReadLine out in the profile (`Remove-Module PSReadLine`), which
worked on both PowerShells here: PowerShell had loaded it before the profiles ran. Where it
has not, the test prints a `SKIP` and the restated hello is not exercised.

## 9. Not verified

- zsh and fish in any form: the rekey code in `zsh-env.zsh` and `console.fish` was written
  from the documentation and has never run, including the lines that spend the token and
  fish's search for `od`. Their piped tests assert the hello, two nonces for two sessions, a
  clean environment and the no-source case, and skip visibly here.
- A manual PowerShell install of an older script version followed by the injected text: the
  injected text switches the hooks that are there, and an older table does not restate its
  level.
- bash older than 5.1 itself (both of its paths were forced on 5.2), bash on Linux and macOS.
- PowerShell in constrained language mode; PowerShell 7 from an MSI install (there the hello
  could be bound to the spawned process).
- Timing: `SessionAuth::accept` was not measured. Its comparisons are constant-time by
  construction (fixed-length digests through `subtle`), not by measurement.

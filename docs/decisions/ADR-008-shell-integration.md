# ADR-008: Shell integration — OSC 133/7 as the open channel, nonce-authenticated OSC 7711 as the verified channel

Status: Accepted (2026-11-14); to be validated by Spike A and Scenario L · Spec: §5.4, §13.1, §18

## Context

The spec fixes the principles: markers are presentation-only; injection is automatic and never
edits user files; metadata is `Verified` only when it arrives on the locally injected channel
with the per-session nonce; everything else is shown but labelled `Unverified`. It leaves open
the number and format of the Console-private OSC and how the nonce covers block boundaries.
Research: `docs/progress/research/M1-research.md` sections R1 and R2.

## Decision

1. **Two channels.**
   - *Open channel:* standard OSC 133 `A`/`B`/`C`/`D[;exit]` (with `aid=`), OSC 7, and OSC 9;9.
     Accepted from any source (remote hosts, fish's native markers, programs that print them).
     Always `Unverified`.
   - *Verified channel:* **OSC 7711**, emitted only by Console's injected scripts, carrying the
     session nonce. Blocks and metadata created from it are `Verified`.
     The injected scripts emit the verified channel **instead of** OSC 133, so a boundary is
     never reported twice.
2. **OSC 7711 format.** `ESC ] 7711 ; <nonce> ; <verb> [ ; <arg> ]… ST` (BEL also accepted).
   Arguments that may contain arbitrary text are base64url without padding, so a payload can
   never contain `;`, ESC, or control characters.

   | Verb | Arguments | Meaning |
   |---|---|---|
   | `H` | shell name, shell PID, integration version | Hello: integration is active (once per shell start) |
   | `P` | — | Prompt start (133 `A`) |
   | `I` | — | Input start (133 `B`) |
   | `X` | base64url(command line) | Output start (133 `C`) with the exact accepted command line |
   | `E` | exit code, or empty | Command end (133 `D`) |
   | `W` | base64url(cwd in the shell's own path syntax) | Working directory |

   The shell PID is the `aid`: markers from another PID on the verified channel nest (§5.4 rule 3).
   Unknown verbs are ignored (forward compatibility). The whole sequence is limited to 4 KiB
   *(tunable)*; longer command lines are sent truncated with a trailing `…` flag argument.
3. **Number.** 7711 is unused in the terminals checked on 2026-11-14 (terminfo.dev OSC table,
   Ghostty `osc.zig`, WezTerm `osc.rs`; taken numbers include 633, 777, 1337, 5522, 7770, 7777).
   There is no registry; the number is re-checked before beta.
4. **Nonce.** 128 random bits, hex. Passed to the injected script in the environment variable
   `CONSOLE_NONCE` (through the session host's channel for WSL2), copied into a shell-local
   variable, and removed from the environment before the first prompt, so child processes do
   not inherit it. It never appears on a command line. A wrong or missing nonce makes the
   sequence `Unverified` data that is ignored (it is not downgraded to a marker: only OSC 133
   is the open channel). The daemon compares nonces in constant time.
5. **Injection** per shell follows spec §5.4's table; the mechanisms and their pitfalls are in
   the research notes. Scripts are generated at build time from sources in `console-shell`,
   are LF-only for POSIX shells, and are written to a versioned per-user directory.
   PowerShell receives its bootstrap as inline `-Command` text (works under `Restricted`).
   Whether the bootstrap must dot-source `$PROFILE` or the profile already loads is settled by
   test in the `console-shell` work package and recorded here.
6. **Remote and manual installs** use a nonce-free variant of the same scripts that emits the
   open channel (OSC 133 with `aid`, OSC 7): their blocks are `Unverified` by construction.
7. **cmd.exe** has no script hook: its `PROMPT` string emits open-channel markers only, so cmd
   blocks are `Unverified` and have no exit code (spec §5.4 table, §11.5).

## Rejected

- Adding the nonce as an extra parameter to OSC 133: mixes the channels, and another terminal
  in the path (tmux, an SSH hop into Console) could log or replay it.
- Emitting both OSC 133 and the private OSC locally: every boundary would arrive twice and
  need de-duplication.
- Treating natively emitted markers (fish ≥ 4) as verified: any program can print them.

## Consequences

- The marker scanner must hand OSC 7711 to the session controller with its raw payload; the
  controller checks the nonce and sets `verified` on the events it feeds to segmentation.
- A user who captures raw PTY output (for example with `script`) records the nonce of that one
  session. It authenticates presentation metadata only and expires with the session.
- cmd.exe sessions never show verified boundaries (accepted difference, spec §11.5).

## Amendment A (2026-11-14, WP M1-06) — accepted refinements

- **Hello level.** `H` carries the integration level the script reached (`full`, `partial`), so
  the controller knows what to expect from a shell whose hooks could not all be installed.
- **`X` without a command line.** `X` is sent without text when the shell has no trustworthy
  record of the line (for example bash under `HISTCONTROL=ignoreboth` for a repeated or
  space-prefixed line). Command text is then absent, never guessed (spec §5.4 rule 6).
- **Truncation flag.** A command line cut at the payload limit is marked with the flag `t`
  instead of an in-band ellipsis.
- **fish.** fish ≥ 4 emits its own OSC 133; the plan starts fish with
  `--features no-mark-prompt` so only Console's markers remain (ADR-021 amendment). fish's own
  OSC 7 cannot be turned off; the controller ignores an open-channel OSC 7 once the verified
  shell has reported its directory. Unverified on a real fish (pending CI).
- **cmd.exe.** Prompt-level markers carry `aid=cmd` and `level=prompt`; the start-up command is
  a batch file (`/K <dir>\console-init.cmd`) that also selects code page 65001. Markers of the
  same kinds already present in the user's `PROMPT` are replaced (best effort).
- **Where the nonce lives in each shell** after start-up is documented in
  `docs/progress/spikes/M1-06-shells.md` §3.3. Code running inside the shell (sourced scripts,
  prompt themes) can read it in bash and fish (`set`) and can call the emitter in PowerShell:
  accepted; the adversary this channel defends against is a program the user runs, not code the
  user loads into the shell.

## Amendment B (Accepted 2026-11-14) — rekey at hello

Decided by the lead on the human's delegation ("we need to build Console in a way that is safe
and secure; the rest is up to you"). It replaces decision 4's claim that removing the variable
keeps child processes from inheriting the secret.

**Problem.** Decision 4 says the script removes the nonce from the environment "so child
processes do not inherit it". That does not hold for everything that runs before the script:
programs started by a PowerShell profile (PowerShell loads profiles before the injected
bootstrap), system start-up files (`/etc/bash.bashrc`, `/etc/zshenv`), fish `conf.d` snippets,
launcher shims that keep the start-up environment, and on Linux and macOS the initial
environment readable through `/proc/<pid>/environ`. Loading the PowerShell profiles from the
bootstrap instead was tried and is classified as malware by Microsoft Defender
(`Trojan:Win32/ClickFix.ZZI!MTB`); it is withdrawn.

**Proposal.** The environment value becomes a one-time **bootstrap token** N0, not the session
nonce:

1. The script reads N0, removes it from the environment, generates a fresh 128-bit nonce N1
   inside the shell process from the platform's cryptographic random source, and sends
   `H ; … ; N1` authenticated by N0.
2. The controller accepts exactly one hello authenticated by N0. From then on only markers
   authenticated by N1 are verified; N0 authenticates nothing else, ever.
3. A second hello authenticated by N0 (something else inherited the token and raced or
   followed the real script) makes the session **unverified** for its remaining life: the
   controller cannot tell which sender is the shell, so it trusts neither. Fail closed.
4. A nested or manually installed integration that finds an inherited N0 gets no upgrade: its
   hello is the second one.

**Why it is sound.** N1 never exists outside the shell process and the PTY stream; nothing that
ran before the script can know it. An attacker holding N0 can at most be first, which the
real script's later hello exposes (rule 3), or be second, which changes nothing but the
session's trust level downward. No return channel to the shell is needed, the way each shell is
started does not change, and no file or pipe is involved.

**Costs.** Controller state (token consumed, nonce learned, poisoned flag); a cryptographic
random source in every script (PowerShell `RandomNumberGenerator`, bash ≥ 5.1 `SRANDOM` or
`/dev/urandom`, zsh, fish); the nonce still travels in clear in the PTY stream, so the rule
that OSC 7711 payloads are kept out of everything stored, logged, or shown (STATUS F-41)
stays. The changed PowerShell bootstrap must run once under the machine owner's antivirus with
their consent before it is adopted (given by delegation on 2026-11-14).

**Rule for security software (binding).** Console's launch lines and scripts are never tuned
against an antivirus. A new or changed integrated launch is run as it is designed; if security
software refuses or flags it, the run stops at the first refusal, no variant is tried to get
past the detection, and the design is reconsidered (or a false positive is reported to the
vendor by the human). The withdrawn profile-loading launch (commit 552e733 on the M1-06 branch)
is never run again and is kept out of `main`'s history.

**Independent of the choice:** an integrated launch can be refused by security software on any
user's machine at any time. The session host falls back to a plain, non-integrated spawn when
process creation is denied, and says so in the session's status.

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

# ADR-102: Console owns command input; Full-level kernels take commands over a private kernel channel (protocol K-0)

Status: Recorded 2026-11-18 (D-02, spec §19.1), from Spike K (M0-04, merged; lead decisions in
`docs/progress/STATUS.md`). Parts of K-0 differ from spec §4.3 text and are **proposed spec
changes awaiting the product owner** (STATUS, open question 3); work proceeds as written here
meanwhile.
Spec: §3.3, §4.1–§4.10, §5.2, §5.8 item 4, §6.7, §12.2, §12.3, §13.1 rule 5, §13.6, §15.1
Evidence: `docs/progress/spikes/K.md` (all figures below are from it unless marked);
`docs/progress/spikes/E1.md` (marker form).
Replaces: ADR-008 (shell integration: OSC 133 open channel and nonce channel), deleted with
this record. Carried over from it: the OSC number 7711, the rule for security software, and the
Defender incident (below).

## Context

The earlier design typed commands into the shell's line editor and recovered boundaries from
prompt markers (ADR-008 decisions 1–7). That is incompatible with a notebook where Console
submits text and knows its boundaries (§4.3, §4.4, ADR-101). Spec v2.0 requires Full-level
kernels to receive commands over a kernel channel through a kernel loop, and requires the
bootstrap to work under the platform's default security settings and under Microsoft Defender
(§4.4 items 8 and 9, §12.3). Spike K tests whether each shell can do this.

## Options

1. **Type the command into the shell's line editor** (rejected in §19.1): boundaries, exit
   status and text must be inferred; PSReadLine, zle and readline redraw the line; type-ahead
   and paste interact with the editor.
2. **Console as its own shell** (rejected in §19.1).
3. **A kernel loop inside the user's own shell, fed over a private channel (chosen).**
4. **A native relay process for MSYS2 shells** (considered for Git Bash in K.md, rejected by
   the lead): MSYS2 pipes are Windows named pipes, which §4.3 forbids for the channel.

## Decision

### Levels per shell (D-02, Spike K)

| Shell | Level | Evidence |
|---|---|---|
| PowerShell 7.5, Windows PowerShell 5.1 on Windows | **Full** (pinned ConPTY) | 33 contract tests each, 66 of 66 pass on Windows 10 22H2 (this PC, Defender on, no 4104 or threat events), round 5 |
| bash 5.2, zsh 5.9 on Linux arm64 | **Full** | 270 of 270 pass (EC2, run `20261116-202400-1928` at `20e6b65`, includes console-pty); zsh has no `complete` (recorded gap) |
| pwsh 7.6.9 on Linux arm64 | **Full** with a profile-program gap (lead, round 5) | same run |
| Git Bash and any MSYS2 or Cygwin shell on Windows | **Prompt** | MSYS2 bash cannot open inherited handles (descriptors 0–2 only; "Bad file descriptor"), and its only IPC is named pipes |
| fish 3.7 on Linux arm64 | **Not adopted at Full; Prompt** (lead, round 5) | children of runs inherit the channel (below) |
| cmd.exe | Prompt (spec) | — |
| macOS (any shell) | not run | compile and clippy only |

If Full fails to start, Console falls back to Prompt or Raw, tells the user once per surface,
and never changes the user's policy (§4.2).

### The channel (K-0)

- **Transport:** two anonymous pipes (`CreatePipe`, `pipe2`) created by the session host before
  the shell starts; the shell's ends are inherited, nothing else is. Never a named endpoint.
  Their numbers go in `CONSOLE_KERNEL_CHANNEL=<from host>,<to host>`; nothing secret is in the
  environment.
- **Framing:** one message per line, LF-terminated, at most 1 MiB; the first word names the
  message and fields are separated by one space. Later versions only append fields; receivers
  ignore extra fields and unknown messages.
- **Text fields:** `=` followed by percent-encoded text; hosts encode everything outside
  `A–Z a–z 0–9 - . _ ~`; shells encode `%`, space, LF, CR. Chosen because every shell can
  decode and encode it with built-ins (`[Uri]::UnescapeDataString`; `printf %b`;
  `string unescape --style=url`). JSON needs a parser in bash; length-prefixed raw text needs
  byte-exact reads that bash 3, zsh and fish do not share.
- **Messages:** host → shell `init`, `rebind`, `run`, `complete`, `is-complete`, `add-history`,
  `render-prompt`; shell → host `hello` (with the kernel's process id), `rebound`, `ready`,
  `finished`, `completions`, `completeness`, `prompt`. Source: `crates/console-kernel/src/message.rs`.
- **Markers (in-band):** `ESC ] 7711 ; <verb>;… ESC \` with printable-ASCII payloads of about
  100 bytes, each written with one write of its own (Spike E, ADR-111). Verbs: `H;TOKEN`
  (hello), `S;RUN_ID;TOKEN;DISCARDED` (start; DISCARDED is the type-ahead byte count),
  `E;RUN_ID;TOKEN;EXIT` (end), and optional `O;RUN_ID;TOKEN` (the run's own output starts).
  The scanner also accepts BEL as terminator. 7711 was chosen and checked against the OSC
  numbers of the major terminals in ADR-008 on 2026-11-14 (taken: 7, 8, 9, 52, 133, 633, 777,
  1337, 5522, 7770, 7777); it was **not re-checked online** in Spike K and must be re-checked
  before beta.
- **Tokens:** 128 bits from the OS random source, 32 lower-case hex digits, single use (one per
  run, one for hello), travel only over the channel, compared in constant time. A marker with a
  wrong token is no boundary; it is stripped and logged at debug level (§4.3).
- **`init` and the hello marker:** the host sends `init { token }` and the shell answers with the
  in-band hello marker, so the end of start-up output (§4.4 item 7) is found at a byte position.
  The channel and the terminal are two streams, and a `hello` on the channel arrives before the
  profile's last bytes have crossed ConPTY (Spike K finding 8).
- **`rebind` (Windows):** an inherited handle stays inheritable in the shell, and .NET and
  MSYS2 start every program with handle inheritance, so every program a profile starts would
  hold the channel. After `hello … PID` and `ready` on the first channel, the host creates a
  second pipe pair and hands the shell's ends to process `PID` **not inheritable**
  (`DuplicateHandle` into a process it opens only if `IsProcessInJob` says it is in the
  session's Job Object; the kernel need not be the process the host started, for example a
  .NET-tool `pwsh` launcher), sends `rebind` and nothing else until `rebound` arrives on the
  new channel, and closes its ends of the first pipes. The kernel disposes the first streams.
  Whatever still holds an inherited handle holds a dead pipe. POSIX kernels never get `rebind`:
  they close the descriptors for every program they start instead.
- **Host rules:**
  - Only the first `O` after a start marker counts; a later one is stripped like a wrong-token
    marker. The run's output starts after it; what lies between the start marker and `O` is the
    shell's display of the accepted command line (zsh and fish draw it, nothing can stop them),
    shown as the command. Without `O`, output starts at the start marker.
  - The channel ending is not the shell exiting: the host learns of exit from the process (a
    program the user's startup configuration started may keep the descriptors open after the
    shell is gone, as pwsh on POSIX does).
  - Write a run's live input only after its start marker; everything in the terminal's input
    before it is type-ahead, which the kernel drains right before the marker and counts in it.
  - Whether a run was `Interrupted` is decided by the host (it sent the interrupt), not by the
    exit status, which differs per shell and platform (1 or `0xC000013A` for PowerShell, 130 for
    POSIX shells).
  - The emulator answers `CSI 5 n` with `CSI 0 n` (fish's hand-over depends on it).
  - The kernel adds each `run`'s text to the shell's own history; the host does not send
    `add-history` for a `run` (it stays for text that is not run).
  - The code page is the kernel's job: PowerShell sets 65001 before every run (§5.8 item 4;
    only a process attached to the console can set it). For Prompt and Raw sessions the session
    engine needs another attached process: not decided here.
- **Who may hold the channel (principle):** programs started by runs, and by the hooks and
  completion functions the kernel calls, never inherit it; this is required and tested for
  every shell. Programs the user's own startup configuration starts (profile, rc file, system
  startup file) are trusted like that configuration, which already runs as the user before the
  kernel exists. A kernel that cannot keep the channel from programs started by runs is not
  adopted at Full level.

### Mechanism per shell (summary; details in K.md "Mechanism per shell")

- **PowerShell:** `<pwsh|powershell> [kept user switches] -NoLogo -NoExit -Command <text>`
  (`kernel.ps1` without comment lines, about 9 KB); no `-NoProfile`, no policy switch, no
  encoded command, no file. The kernel replaces the `PSConsoleHostReadLine` function (the hook
  PSReadLine uses) to return the next `run` text, so PowerShell executes it as a typed line:
  global scope, engine history, `$?`/`$LASTEXITCODE`, parse errors, Ctrl-C stopping only that
  line. The end marker is the return value of the kernel's `prompt` function.
- **bash:** `--rcfile` wrapper; the loop sits first in `PROMPT_COMMAND`; every call into user code
  runs with descriptors 62 and 63 closed; history expansion as for a typed line.
- **zsh:** `ZDOTDIR` chain; the loop drives ZLE through `zle-line-init`, because zsh has no
  top-level hook; the first `preexec` writes `O`, the last `precmd` writes the end marker.
- **fish (not adopted):** `vendor_conf.d` through `XDG_DATA_DIRS`; the hand-over goes through a
  key binding fed by `CSI 5 n` because fish applies a `commandline` change made in an event
  handler only around key bindings. Its kernel stays in the tree with its tests.

## Consequences

- **Threat model.** The channel and tokens protect against programs the user runs inheriting the
  channel by accident, and against output (a file printed with `cat`, a program's own escape
  sequences) forging run boundaries. They do **not** protect against hostile code running as the
  same user: it can open the shell's descriptors through `/proc/<pid>/fd` (Linux) or duplicate
  its handles with the user's own rights (Windows), read the pipes and write markers. Code that
  runs inside the shell (runs, prompt hooks, completion functions, a DEBUG trap) can read the
  current run's token; a token dies with its run, which limits what that code can forge.
- **Known gaps, each pinned by a test or stated in K.md:**
  - **Git Bash at Prompt level.** The product needs a §13.6 entry (proposed; not yet in the spec).
    The relay alternative stays rejected.
  - **fish is not adopted at Full.** Both channel tests pin the gap (a program fish starts holds
    both pipes; fish has no `exec` redirections and no close-on-exec). Next step to adopt it, not
    yet run: wrap each run as `begin; …; end N<&- M>&-`, with costs to verify (history records
    the wrapper, `set -l` becomes block-local, `return` and `break` act as in a block). Also in
    fish: no `add-history` before fish 4; type-ahead is dropped only where GNU `dd` exists
    (Linux); the terminal must answer `CSI 5 n`. Planned before M3 (STATUS).
  - **pwsh on Linux:** programs a profile starts keep the channel's descriptors (no rebind on
    POSIX; the profile runs before the kernel). Accepted under the principle above.
  - **PowerShell 7 under `AllSigned`:** it stops at "Do you want to run software from this
    untrusted publisher?" for PSReadLine's own format file, so the kernel never runs; the host
    times out on `hello` and falls back to Prompt, where the user sees the question
    (Windows Server 2025, EC2, process-scope policy set by the test). Windows PowerShell 5.1
    starts the kernel under `Restricted` and `AllSigned` (the profile is refused, as it should
    be); PowerShell 7 does under `Restricted`. Under `RemoteSigned` (this PC) both run.
  - **PSReadLine history** (its file, read by other terminals' up-arrow) gets neither runs nor
    `add-history`, because PSReadLine creates its history only inside its own `ReadLine`. Engine
    history (`Get-History`) has every run. Follow-up for M1: the kernel appends to
    `(Get-PSReadLineOption).HistorySavePath` in PSReadLine's format, tested only on EC2 or with a
    test-local path.
  - **First completion misses the 150 ms deadline** (PowerShell 7: 0.58–1.13 s, then 22–33 ms;
    5.1: 1.0–1.3 s, then 17–18 ms; with oh-my-posh on a loaded EC2 builder 21 s). Follow-up: one
    warm-up `complete` after `hello`.
  - **Removing both `prompt` and `PSConsoleHostReadLine` in one run** hangs the session until
    the host interrupts or ends it; removing either alone is survived.
  - **In-box ConPTY cannot place output** (ADR-111): on Windows Server 2025 EC2 through the
    in-box ConPTY, 21 of 66 PowerShell tests fail, all on output placement (markers and exit
    status arrive, the run's text is not between them). The kernel itself works.
  - Other differences from typing at a prompt (bash `$LINENO`, DEBUG trap, `HISTCONTROL`
    handling; zsh `HIST_VERIFY`; incomplete text ending with exit 1 or 2 instead of waiting;
    unterminated here-document in bash) are listed in K.md "Known differences".
- **Proposed spec changes** (K.md "Deviations", for the product owner; STATUS Q3): add `init`
  and the hello marker (§4.3); add `rebind`; add the output marker `O`; add Git Bash and other
  MSYS2 shells at Prompt level to §13.6; the kernel adds each run's text to history itself;
  type-ahead is counted in the start marker; `Complete` carries text before and after the cursor
  instead of an index and `Completions` returns the replaced text; `env_delta` is not in K-0 (no
  consumer; a later minor version can append it); `Interrupted` is decided by the host.
- **Rule for security software (carried from ADR-008 Amendment B; now §12.3):** Console's launch
  lines and scripts are never tuned against an antivirus. A launch that security software refuses
  stops the run at the first refusal; no variant is tried and the design is reconsidered. A
  PowerShell bootstrap that loaded the profiles itself was classified as malware by Microsoft
  Defender (`Trojan:Win32/ClickFix.ZZI!MTB`) in the earlier architecture and was withdrawn; the
  kernel never does that, because PowerShell loads its own profiles.
- **Windows PowerShell text is built per platform** so the kernel text does not contain words
  that script-block logging flags: 4104 warning events went from 108 to 0 on this PC.
- **Secrets:** nothing secret appears on a command line or in any environment (§4.4 item 8);
  tested for every shell (`nothing_secret_in_environments_or_command_lines`, also under `set -a`).

## Validation

Spike K (`docs/progress/spikes/K.md`), contract suite of 33 tests per shell (§15.1, §4.4 items
1–9): startup output, markers enclose exactly the output, state persists, exit statuses,
type-ahead discard and count, interrupt (including late Ctrl-C), `exit` and `exec`, completion,
history, background output, multi-line, secrets, wrong-token marker, programs cannot reach the
channel, code page, optional requests, incomplete and empty text.

- **Windows 10 22H2, pinned ConPTY, PowerShell 7.5 and 5.1** (this PC, test profile, no release build; elevated test
  processes, Defender on, `RemoteSigned`): 66 of 66 at `bfb1f03`, 2026-11-16, 20:55–20:56;
  `Get-MpThreatDetection` empty over ten hours; about 150 PowerShell sessions with the kernel
  across rounds, no detection. Channel hygiene: after `exit`, while a child the shell started
  runs, the host's pipe from the shell ends within 12–16 µs and writing fails; both tests fail
  with the rebind off.
- **Linux arm64 (EC2), test profile:** bash, zsh, fish, pwsh: 270 of 270 at `20e6b65`, 2026-11-16, with
  starship, oh-my-zsh, bash-preexec 0.7.0, heavy `.bashrc` with `set -u` (hello after 197 ms).
- **Windows Server 2025 (EC2), in-box ConPTY:** 21 of 66 PowerShell tests fail (above); not a
  kernel defect.
- **M-05 (submit to running), p50 / p95, 30 runs, indicative** (shared machines, test profile):

  | Shell and platform | p50 | p95 |
  |---|---|---|
  | PowerShell 7.5, Windows 10 | 0.31–0.40 ms | 0.44–0.74 ms |
  | Windows PowerShell 5.1, Windows 10 | 0.73–0.97 ms | 0.85–1.21 ms |
  | bash 5.2, Linux arm64 | 1.66–1.74 ms | 1.91–2.39 ms |
  | zsh 5.9, Linux arm64 | 0.28–0.29 ms | 0.33–0.35 ms |
  | fish 3.7, Linux arm64 (not adopted) | 2.6–3.2 ms | 2.8–3.3 ms |
  | pwsh 7.6.9, Linux arm64 | 0.57–0.74 ms | 3.7–3.8 ms |

- **Not run:** macOS; Linux x86_64 sessions (compile and clippy only); Windows 11; the pinned
  ConPTY on EC2 (not on the image); Windows on ARM64; WSL2; system startup files that start a
  background program (needs root on a builder); fish's block wrapping; PowerShell 7 with
  PSReadLine's history file. STATUS still lists "kernel contract suite through pinned and in-box
  ConPTY" (Spike E part 1 follow-up) as open; the results above are Spike K's own runs.

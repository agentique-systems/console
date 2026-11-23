# ADR-116: WSL2 kernels through `console-wsl-agent` and protocol A-1

Status: Proposed 2026-11-22 (M3-13, Spike E part 2, half 1), revised after the security review
of half 1 (`M3-13.review.md`, F1–F11); validated end to end in a real distribution 2026-11-23
(half 2). D-12 (spec §19.1).
Spec: §4.2, §4.4, §6.1, §6.3, §6.7, §6.8, §6.10, §7.1, §9.1, §12.1, §12.2, §13.4, §13.5, §14.2
Code: `crates/console-wsl/src/protocol.rs` (A-1), `crates/console-wsl/src/install.rs` (start,
install, cleanup, fallback arguments), `apps/console-wsl-agent/` (the agent), `crates/console-pty/
src/wsl.rs`, `wsl_launch.rs` (the session host's side), `apps/console-host/src/kernel.rs`
(`spawn_wsl`, `start_wsl`), `xtask/src/wsl.rs` (`cargo xtask wsl-agent`)
Evidence: `docs/progress/spikes/E2.md`

## Context

A WSL2 kernel must have every feature of a native one (spec §6.10): a real Linux
pseudoterminal (`SIGWINCH`, process groups, termios), Full-level integration through the POSIX
scripts (§4.4), interrupt, terminate, and kill (§6.7), CROP (§9.1), and paths translated inside
the distribution (§13.4). Emulation, marker scanning, and key encoding stay in the Windows
session host (§6.3: one engine for native and WSL2 sessions). The distribution's file system is
writable by the user, other Linux users may exist in it, and its default user may be root.

## Decision

### 1. The agent

`console-wsl-agent` is a small, static, pure-Rust binary (`x86_64`/`aarch64-unknown-linux-musl`,
§13.5) that serves **one kernel session** and keeps no durable state:

- It refuses to run as root (effective user ID 0): it says `Refused(Root)` and exits.
- It reads its user, home, and default shell from `/etc/passwd` (§6.10), by its effective user
  ID, directly (a static musl binary has no name service, and WSL2 users are local).
- Before its hello it creates the kernel channel's two pipes (their descriptor numbers go into
  the hello, so the host can compute the bootstrap plan with them), and a private session
  directory in the first per-user place that passes its checks: `$XDG_RUNTIME_DIR/console/`
  (the runtime directory owned by the user, no group or other bits), `$HOME/.cache/console/`
  (`.cache` not a link, the user's, writable by neither group nor others), `/tmp/console-<uid>/`.
  The directory is made `0700` or opened with `O_NOFOLLOW` and checked by `fstat` (directory,
  owner, no group/other bits); inside it, `s-<pid>-<16 hex>/`, again `0700` and checked, holds
  `files/` (the integration scripts) and the CROP socket. Each place passed over is said in the
  hello (`directory_note`), so the host can show why (`Kernel::wsl_note`). If none passes there
  is no directory: no Full level for shells that need files, no CROP; nothing falls back to a
  weaker place. The directory is removed when the agent exits normally.
- On `Spawn` it writes the files, starts the kernel with `console_pty` (new session and process
  group, the PTY as controlling terminal, default signal dispositions, only the channel's two
  descriptors inherited), and relays. Interrupt is Ctrl-C through the terminal (the line
  discipline signals the foreground process group, as for native POSIX sessions), terminate is
  `SIGHUP` and kill `SIGKILL` to the kernel's process group (§6.7 WSL2 row).
- When its standard input ends (the host closed it, `wsl.exe` was ended, the host is gone) it
  kills the kernel's process group, removes its directory, and exits. Nothing listens except
  the CROP socket. Its diagnostics go to standard error and never make it fail.

The agent may run `wslpath` for translations and nothing else. It depends on `console-wsl`
(A-1) and, on Linux, `console-pty`, `rustix`, and `subtle`: no C code, no async runtime.

### 2. Protocol A-1 (`console_wsl::protocol`)

Over the standard streams of `wsl.exe` (§7.1: inherited handles only, nothing listens). Host
and agent ship as one build: one A-1 revision per build, and the host refuses an agent whose
revision or build ID differs, or whose hello names user 0 or another user than the start
reported.

- **Stream:** an 8-byte preamble per direction (`\x89A-1\r\n\x1a\n` from the agent, `\x8a…`
  from the host), so that a `wsl.exe` error message (UTF-16 or UTF-8 text) or a text-mode
  translation is recognised before any frame is read. Then frames: `length:u32le type:u8
  payload`, little-endian integers, length-prefixed byte strings and lists, `0|1` options.
- **Agent → host:** `Hello` (revision, build ID, uid, user, home, shell, the agent's
  environment as the distribution gave it, channel descriptors, files directory, CROP socket,
  directory note) or `Refused`; `Spawned`/`SpawnFailed`; `PtyOutput`, `PtyEnd`,
  `ChannelOutput`, `ChannelEnd`; `Exited` (code, signal, unknown); `Credit`;
  `CropOpen`/`CropData`/`CropClose`; `Translated`.
- **Host → agent:** `Spawn` (argv, complete environment, cwd, size, files, channel yes/no,
  expected user, CROP token); `PtyInput`, `ChannelInput`, `CloseChannel`; `Resize`; `Signal`
  (interrupt, terminate, kill); `Credit`; `CropData`/`CropClose`; `Translate` (a path, to
  Linux or to Windows).
- **Bounds:** a frame ≤ 1 MiB + 4 KiB; data ≤ 64 KiB per frame; texts ≤ 4 KiB, the directory
  note ≤ 256 bytes of printable ASCII (the agent replaces anything else by `?`; the host
  refuses a hello with anything else before it logs or keeps the note), the build ID ≤ 128
  bytes of printable ASCII (the host logs one that is not its own), environment values
  ≤ 128 KiB, ≤ 4,096 variables, ≤ 1,024 arguments, ≤ 32 files of ≤ 256 KiB; token 16–128
  bytes; ≤ 16 CROP connections; ≤ 16 translations in flight; terminal size
  1–32,767. File paths are relative with plain components; paths to translate are absolute
  (never an option). Encoding refuses what decoding would refuse.
- **Flow control:** every data stream has its own credit window, fixed by the protocol
  (terminal output 256 KiB, terminal input 64 KiB, kernel channel 64 KiB each way, each CROP
  connection 64 KiB each way). A sender keeps at most the window in flight; the receiver returns
  credit as it consumes; data beyond the window is a protocol violation. The agent reads each
  stream ahead of its credit, at most 224 KiB read but not yet sent (a queue of 8 chunks of
  16 KiB, the chunk being handed over, a 64 KiB frame waiting for credit, and one chunk carried
  to the next frame), and joins the chunks waiting
  into frames of up to 64 KiB (half 2: a pseudoterminal gives a few KiB per read, and one frame
  per read held a flood to 18 MiB/s), so a program that floods its terminal while the host
  takes nothing (no daemon credit, §6.5) blocks inside the distribution. A flood on one stream
  never holds up another.
- **The host never waits on the agent's pipe** (review F1). One thread per session reads the
  agent's frames; one thread writes every frame to it from a queue: credit is summed per stream
  instead of queued, data is bounded by the agent's windows and merged per stream, a resize or
  an interrupt replaces or joins one still waiting, and at most 256 other control frames may
  wait (more means the agent reads nothing: it is ended). Resize, interrupt, terminate, kill,
  and the terminal's reader return at once whatever the agent does. A terminate or kill that is
  not written within 3 s, or a kill after which the kernel's exit does not arrive within 5 s
  (whatever became of its write), ends the agent's process (`wsl.exe`), and the session ends.
  Terminates and kills are watched separately, so a kill during a terminate's watch is watched
  too. Ending the agent records why it ended and closes the writer's queue first (neither
  waits on the agent), so that what the kill causes (a failed write, the end of the agent's
  stream) is not taken for another end; then it kills the process, before anything could wait
  on its pipes.
- **CROP is bounded** (review F2). A producer connection is a violation unless the `Spawn` gave
  a token and the host has a consumer for it (`CropRelay`; dropping it refuses further
  connections). Connection numbers only increase; data or a close after the agent's close, or
  a second close, is a violation; data of one connection is merged in the queue, which holds at
  most 64 events. A frame that crossed the host's own close of a connection is dropped.
- **Errors:** a truncated, oversized, unknown, or malformed frame, bytes left over, or a
  violation ends the session with an error (the agent exits with status 1 and kills its
  kernel; the host ends the agent). No input makes either side panic.

### 3. Install, checksum, and start (`console_wsl::install`, `console_pty::wsl::launch`)

The host ships the agent next to itself (`<host dir>/wsl-agent/<arch>/console-wsl-agent`;
`cargo xtask wsl-agent` puts development builds there) and installs it as
`$HOME/.local/share/console/console-wsl-agent-<version>-<arch>-<first 16 hex of SHA-256>`
(file `0700`): versioned and content-addressed, never overwritten with other content (§6.8).
Every distribution-side command is `wsl.exe --distribution <name> [--user <user>] --exec
/bin/sh -c <constant script> sh <file name>`, an argument list; the scripts contain no quote,
backslash, or line break, start with `set -f; IFS=`, and take the file name as `$1`. Each first
checks `id -u` and exits 96 for 0 or anything not a number.

**Verification and start are one invocation** (review F3, replacing a check followed by a
separate `--exec <agent path>`). The start prints `uname -m`, `id -u`, and `$HOME`; opens the
installed file on descriptor 3; **checks the opened file** through `/proc/self/fd/3` (`find -H`
and `ls -L` follow it): a regular file, owned by `id -u`, no group or other write bit, no ACL
(GNU `ls` shows one as `+`; and under a POSIX ACL the group bits are its mask, so no group write
bit means no ACL entry can write). Otherwise it exits 93 before a byte is read, and the session
falls back with `AgentFileNotPrivate`. Then it prints the file's size and its bytes, each read
through that descriptor, and waits for one line. The host hashes the bytes itself and answers `go` only for
a byte-exact copy of the agent it ships; the start then executes **the descriptor it read**
(`exec /proc/self/fd/3`), and the same pipes carry A-1. Anything else, or the end of input,
exits 94 and runs nothing. Missing or different: the **install** (binary on standard input,
temporary file, `chmod 700`, atomic rename), then the start again; still different: fallback.
After an install, a **cleanup** removes older copies that no process executes.

**The install directory must be private** (review F3; the install writes through paths). The
install checks `$HOME`, `.local`, `.local/share`, and `.local/share/console` from the top: each
must be a directory, not a symbolic link, owned by `id -u`, and never writable by others; a
missing one is created `0700`. `.local/share/console` must be writable by nobody else (no group
or other write bit, no ACL). The three above it may be group-writable only by the user's own
private group: the directory's group is the user's primary group, the group's name is the
user's name, `/etc/group` lists no members for it, no other `/etc/passwd` entry has it as its
primary group, the directory has no ACL, and `ls` is GNU's (so that an ACL shows). Both files
are read to their last line, with or without its line break; a line whose group ID is empty,
not decimal, or has a leading zero (an NIS `+` line, a number the system reads differently)
takes the relaxation away. Every check passes only on a positive answer from its tool.
Otherwise the install exits 99 and the session falls back with `InstallDirNotPrivate`.

**What remains between the check and the execution.** Replacing the file (rename, delete and
recreate, a link) changes nothing, because the descriptor still names the file that was hashed.
What remains is a write into that same file in place, after it was read and before it runs.
The check of the opened file makes sure only the user can do that, whatever became of the
directory since the install (another user who can write there may put in a genuine copy of
their own, but it is refused before it is read). A process of the same user already controls
the kernel (it can edit the shell's rc files, which the kernel
runs), and spec §12.1 places the agent in exactly that zone, "trusted relay in a user-writable
environment", treating everything it reports as untrusted. The checksum guarantees that a
corrupt, truncated, stale, or foreign copy at rest is never started, and that a copy changed at
rest is replaced before the next start.

This deviates from the letter of §6.10 (`--exec <agent path>`): the agent is started through
`/bin/sh` and the descriptor instead. The lead chose it in the review; the spec should say
"starts the verified agent through `wsl.exe --distribution <name> --exec …`".

### 4. The launch in the session host (`console_host::kernel`)

1. The start runs on a thread of its own (review F4): `kernel::spawn` returns
   `Spawned::Starting` for a WSL2 launch, the host's loop goes on, and `Starting::finished`
   gives the result. Until then the loop reads none of the kernel's output, lines, or events,
   so none comes ahead of it. A terminate, kill, or stop meanwhile cancels the start and ends
   the `wsl.exe` it waits for; a cancelled start never falls back; a kernel that a cancelled
   start still delivers is killed at once and its exit reported as any kernel's; a kernel that
   nobody takes any more (the host dropped the start) is killed by the start's thread. The
   terminal may be resized meanwhile (the engine resizes while the kernel is spawning): the
   kernel, started with its launch's size, takes the last such size when it is handed over.
2. Read the shipped agent for this machine's architecture (WSL2 runs distributions of the
   machine's architecture); start, install if needed, start again (bounded: check 60 s,
   install 30 s, hello 30 s).
3. From the hello: the kernel's program is the launch spec's (a path in the distribution, or a
   name on the distribution's `PATH`), or the user's default shell when it names none. Its
   environment is the agent's environment (the distribution's own), Console's variables, and
   the launch spec's overrides (§6.7 WSL2). A Windows working directory is translated inside
   the distribution through the agent (`wslpath -u`); a path of the same distribution is used
   as it is.
4. The bootstrap plan (`console_kernel::plan`) is computed by the host as for a POSIX host
   (`windows: false`), with the agent's channel descriptors and its files directory (it ends in
   `/`, so the plan's joins give POSIX paths on a Windows host): bash, zsh, and fish run at Full
   level with their POSIX scripts, which travel in `Spawn` and are written by the agent. No
   `rebind`.
5. The kernel's threads are the native ones over the agent's streams: the same engine, the
   same credit, the same markers.

### 5. Fallback

If the agent cannot be used (`NotShipped`, `ArchUnsupported`, `RootUser`, `CheckFailed`,
`InstallFailed`, `InstallDirNotPrivate`, `AgentFileNotPrivate`, `ChecksumMismatch`,
`LaunchFailed`), the host runs
`wsl.exe --distribution <name> [--cd <dir>] [--exec <program> <args>]` under ConPTY at **Raw**
level, with Console's variables passed into the distribution through `WSLENV`, and
`Kernel::wsl_fallback()` names the reason (logged at warn).

### 6. How a WSL2 kernel ends

The agent reports the kernel's exit (`Exited`). If its stream ends without one (`wsl
--shutdown`, a VM crash, the agent killed inside), the kernel is **lost**: `Kernel::lost()`
returns `WslStopped` (§6.8 "WSL VM shutdown"). A protocol violation or a failed write found by
the host is not a lost VM: it is logged and reported as an exit of unknown status (review F10).
An agent ended by the host for a terminate or kill that did not reach it, or for no exit after
a kill, is reported as killed (signal 9). The first end the host sees decides: when the VM
stops, the agent's stream usually ends first (lost), but a write to the gone agent may fail
first, and the kernel is then reported as an exit of unknown status, not as lost; after a
kill the VM stop is reported as killed. A lost kernel ends the session with host 1.3
`kernel_lost {WSL_STOPPED}` (host.md "A lost kernel (1.3)", amendment below): the daemon records
`Lost(WslStopped)` and the surface says "Session ended — WSL stopped"; to a daemon below 1.3 it
is an exit of unknown status.

### 7. CROP and paths

The CROP socket is `crop` in the session directory (ADR-115 point 5 and its amendment). A
connection is relayed only if its peer has the agent's UID (`SO_PEERCRED`) and its first line,
within 10 s of connecting, is the token the host gave in `Spawn`, compared in constant time;
the agent strips that line and relays what follows, with the producer's PID, and the host
treats the relayed connection as authenticated. A wrong token is closed after 250 ms; at most
16 connections exist (counting those presenting their token and those the host has not
released). In the session host each relayed connection goes to the session endpoint's
`crop::serve_submissions`: the same validation, answers, and limits
as a native producer's, among them the 16 open connections, shared with the native endpoint. A
relayed connection's data is passed to it before its A-1 credit goes back
(`CropRelay::next_event_held`, `consumed`), so a connection whose submissions wait holds at most
its 64 KiB window and slows only its own producer. One call takes the endpoint and gives
both the spawn's token and the serving (`kernel::offer_wsl_crop`, then `WslCropOffer::serve`),
so the agent's token and the endpoint its producers reach are always the same one's. A
connection the endpoint ends is forgotten at once (the agent sends no close for it); a producer
that takes nothing gets 2 s to take what is left once the endpoint has ended its connection,
then the connection is closed; dropping the returned `WslCropServing` (with the endpoint, when
the kernel ends) closes every relayed connection. The session host offers the endpoint to every
WSL2 kernel whose agent has a socket: the spawn's `crop_token` is the endpoint's token, the
kernel's environment names the agent's socket in `CONSOLE_CROP_ENDPOINT` and the same token in
`CONSOLE_CROP_TOKEN`, and the returned `WslCropServing` is kept with the endpoint and dropped
with it when the session ends. The fallback has no CROP: `console show` there says so.
Translations run `wslpath -u|-w -- <path>` found on the agent's `PATH`, 2 s each, at most
16 at a time, output ≤ 4 KiB on one line; the daemon's `translate_path` and `resolve_link` for a
distribution reach them through a live kernel session of it (host 1.3 `translate_path`,
`resolve_link`), and a `\\wsl$\` answer is given as `\\wsl.localhost\`.

### 8. Build

`cargo xtask wsl-agent` builds both musl targets with `-C linker=rust-lld -C
linker-flavor=ld.lld -C link-self-contained=yes` (the musl objects the Rust targets ship; no C
cross toolchain) and prints each SHA-256. It builds the Linux `console` command line beside the
agent (`wsl-agent/<arch>/console`; amendment below), and a development build of both carries no
debug information and is stripped.

## Amendment 2026-11-23 (M3-14): WSL2 in the product

- **Contract (host 1.3, amended before it shipped).** `kernel_hello` carries how a WSL2 kernel
  runs: the agent's `wsl` identity, or `fallback {mode WSL_EXE, reason}`; `kernel_lost
  {reason}` ends a lost session (§6). The daemon keeps both in `KernelSessionInfo.wsl` and
  `Lost(reason)`; the pane shows "bash (raw) · WSL fallback: <reason>" and the "Session ended —
  WSL stopped" notice. WSL profiles are offered: "<distribution> (WSL)", Full level, no program
  (the user's default shell), detected through `wsl.exe --list --verbose` (5 s) with the `Lxss`
  key as fallback.
- **The Linux `console` command line in the distribution** (spec §9.2). It ships beside the agent
  and is installed by the agent's install, right after the agent, under its own versioned,
  content-addressed name (`console-cli-<version>-<arch>-<16 hex digits of its SHA-256>`, mode
  0700, same private-directory checks as the agent's, §3). The agent's installed name then
  carries the SHA-256 of both checksums, so a new command line comes with a new agent name and
  is installed with it; an install of the command line that fails is logged and the agent runs
  without it. Older installed copies are removed like older agents; no session runs an
  installed copy (below), so a removal never takes away what a live session uses. At every
  `Spawn` that names it (A-1 `Spawn.cli`: its file name and SHA-256) the agent opens the
  installed file (below the `$HOME` the install used) without following a symbolic link,
  checks through that descriptor that it is a regular file of the user that neither its group
  nor others may write (under a POSIX ACL the group bits are its mask) and that its bytes have
  the SHA-256 the host gave, and writes those same bytes to a new file `bin/console` of its
  private session directory (mode 0700, created new, never through a link). The host puts that
  `bin` first on the kernel's `PATH`. The kernel so runs the bytes that were checked for its
  whole life, whatever happens to the installed file later, as the agent itself runs the
  descriptor it checked (§2); nothing dangles when older copies are removed. (Security review:
  an earlier version linked the installed file, re-resolved at every run.)
- **M-08.** Under a sustained flood the agent joins the reads of the pseudoterminal behind a
  frame: a frame waits for further reads, at most 2 ms, only when it and the frame before it
  are each at least 2 KiB. An echo, a prompt, and the first frame of any burst go out at once;
  a flood's last frame is late by at most 2 ms. Every frame is a write through `wsl.exe`'s relay
  out of the VM, so fewer frames carry a flood faster. M-03 key → echo through the agent, p50 /
  p95: 1.0–1.2 / 1.2–3.4 ms without joining (half 2), 0.93 / 1.38 ms with a 2 ms join of every
  frame of 2 KiB, 1.05 / 1.86 ms with this rule (an echo is never held; the differences are
  the builders'). Results in E2.md "M3-14".

## Alternatives

- **Check, then start with `--exec <agent path>`** (half 1 before the review). Two `wsl.exe`
  runs per start, and a file replaced between them would run unverified. Replaced by the
  descriptor start.
- **Hash through `\\wsl.localhost\<distro>\…`** instead of a start command. Needs the 9P
  redirector in the host's logon session and leaves the same window. Not taken.
- **The agent computes the bootstrap plan itself.** It would carry a second copy of the
  integration scripts and of the plan logic in every distribution. The host computes it once;
  the agent writes what it is given.
- **One agent per distribution serving several kernels** (§6.10 allows it if start-up is too
  slow). Not needed: half 2 measured about 160 ms per start.
- **v1's daemon-side relay (`console-wsl-host`).** The daemon must not own pseudoterminals
  (§6.3, §14.2); replaced by this design.

## Consequences

- Contract change requests (host protocol): a host → daemon "kernel lost" event with a reason
  (or `kernel_exited` with a loss), and a fallback/transport field in `kernel_hello`, so that
  `Lost(WslStopped)`, fallback mode, and the directory note reach the surface (review F5, next
  WSL product work). The engine needs `kernel_lost`, and `KernelHello.wsl` needs the identity
  the kernel already has (`Kernel::wsl_identity`).
- `LaunchSpec` has no WSL user; kernels run as the distribution's default user (`--user` is
  supported by `WslTarget` when the profile gets one).
- Each WSL2 kernel costs one `wsl.exe` run before its agent runs (about 160 ms to `ready`); the
  first start of a version adds an install, a second start, and a cleanup (about 0.4 s in all),
  and a stopped VM about 8 s.
- A group-writable parent of the install directory is accepted only for a user private group
  as defined in §3; anything else makes the session fall back with `InstallDirNotPrivate`, by
  design. The farm's fresh Ubuntu passed (its user has a private group); how common a refusal is
  on users' machines is still unknown.
- A killed agent leaves its small session directory behind; a later agent does not clean it up.
- Prompt-level fallback for bash (rcfile through the automount path) is not implemented.

## Validation

Half 1 (no WSL2): `docs/progress/spikes/E2.md` "Half 1" and "Review fixes". Half 2: E2.md "Half
2", `apps/console-host/tests/wsl_live.rs` on the farm's `--wsl` builders: install and checksum,
Full bash and zsh, interrupt, terminate, kill, `wsl --shutdown` → `Lost(WslStopped)`, the
fallback, the security checks as root and as another user, CROP through the agent's socket to
the session's endpoint, `wslpath`; about 160 ms per start (one agent per kernel session stays);
M-05 2.6 ms p50 (bash); M-08 24 MiB/s through the agent against 15–17 MiB/s through the fallback
(the target, 50 MB/s, is not met; the agent's data path is to be profiled).

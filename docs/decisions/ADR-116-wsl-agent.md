# ADR-116: WSL2 kernels through `console-wsl-agent` and protocol A-1

Status: Proposed 2026-11-22 (M3-13, Spike E part 2, half 1). D-12 (spec §19.1). Half 2 (end to
end on a WSL2 builder, measurements) is pending; see Validation.
Spec: §4.2, §4.4, §6.1, §6.3, §6.7, §6.8, §6.10, §7.1, §9.1, §12.1, §12.2, §13.4, §13.5, §14.2
Code: `crates/console-wsl/src/protocol.rs` (A-1), `crates/console-wsl/src/install.rs` (install,
check, start, fallback arguments), `apps/console-wsl-agent/` (the agent), `crates/console-pty/
src/wsl.rs`, `wsl_launch.rs` (the session host's side), `apps/console-host/src/kernel.rs`
(`spawn_wsl`), `xtask/src/wsl.rs` (`cargo xtask wsl-agent`)
Evidence: `docs/progress/spikes/E2.md`

## Context

A WSL2 kernel must have every feature of a native one (spec §6.10): a real Linux
pseudoterminal (`SIGWINCH`, process groups, termios), Full-level integration through the POSIX
scripts (§4.4), interrupt, terminate, and kill (§6.7), CROP (§9.1), and paths translated inside
the distribution (§13.4). Emulation, marker scanning, and key encoding stay in the Windows
session host (§6.3: one engine for native and WSL2 sessions). The distribution's file system is
writable by the user, and its default user may be root.

## Decision

### 1. The agent

`console-wsl-agent` is a small, static, pure-Rust binary (`x86_64`/`aarch64-unknown-linux-musl`,
§13.5) that serves **one kernel session** and keeps no durable state:

- It refuses to run as root (effective user ID 0): it says `Refused(Root)` and exits.
- It reads its user, home, and default shell from `/etc/passwd` (§6.10), by its effective user
  ID, directly (a static musl binary has no name service, and WSL2 users are local).
- Before its hello it creates the kernel channel's two pipes (their descriptor numbers go into
  the hello, so the host can compute the bootstrap plan with them), and a private session
  directory: `$XDG_RUNTIME_DIR/console/` when that is absolute, owned by the user, and has no
  group or other bits, else `/tmp/console-<uid>/`, made `0700` or opened with `O_NOFOLLOW` and
  checked by `fstat` (directory, owner, no group/other bits), then `s-<pid>-<16 hex>/` inside
  it, again `0700` and checked. It holds `files/` (the integration scripts) and the CROP socket.
  If a check fails there is no directory: no Full level for shells that need files, no CROP;
  nothing falls back to a weaker place. The directory is removed when the agent exits.
- On `Spawn` it writes the files, starts the kernel with `console_pty` (new session and process
  group, the PTY as controlling terminal, default signal dispositions, only the channel's two
  descriptors inherited), and relays. Interrupt is Ctrl-C through the terminal (the line
  discipline signals the foreground process group, as for native POSIX sessions), terminate is
  `SIGHUP` and kill `SIGKILL` to the kernel's process group (§6.7 WSL2 row).
- When its standard input ends (the host closed it, `wsl.exe` was ended, the host is gone) it
  kills the kernel's process group, removes its directory, and exits. Nothing listens except
  the CROP socket.

The agent may run `wslpath` for translations and nothing else. It depends on `console-wsl`
(A-1) and, on Linux, `console-pty`, `rustix`, and `subtle`: no C code, no async runtime.

### 2. Protocol A-1 (`console_wsl::protocol`)

Over the standard streams of `wsl.exe --distribution <name> --exec <agent>` (§7.1: inherited
handles only, nothing listens). Host and agent ship as one build: one A-1 revision per build,
and the host refuses an agent whose revision or build ID differs.

- **Stream:** an 8-byte preamble per direction (`\x89A-1\r\n\x1a\n` from the agent, `\x8a…`
  from the host), so that a `wsl.exe` error message (UTF-16 or UTF-8 text) or a text-mode
  translation is recognised before any frame is read. Then frames: `length:u32le type:u8
  payload`, little-endian integers, length-prefixed byte strings and lists, `0|1` options.
- **Agent → host:** `Hello` (revision, build ID, uid, user, home, shell, the agent's
  environment as the distribution gave it, channel descriptors, files directory, CROP socket) or
  `Refused`; `Spawned`/`SpawnFailed`; `PtyOutput`, `PtyEnd`, `ChannelOutput`, `ChannelEnd`;
  `Exited` (code, signal, unknown); `Credit`; `CropOpen`/`CropData`/`CropClose`; `Translated`.
- **Host → agent:** `Spawn` (argv, complete environment, cwd, size, files, channel yes/no,
  expected user, CROP token); `PtyInput`, `ChannelInput`, `CloseChannel`; `Resize`; `Signal`
  (interrupt, terminate, kill); `Credit`; `CropData`/`CropClose`; `Translate` (a path, to
  Linux or to Windows).
- **Bounds:** a frame ≤ 1 MiB + 4 KiB; data ≤ 64 KiB per frame; texts ≤ 4 KiB, environment
  values ≤ 128 KiB, ≤ 4,096 variables, ≤ 1,024 arguments, ≤ 32 files of ≤ 256 KiB; token 16–128
  bytes; ≤ 16 CROP connections; ≤ 16 translations in flight; terminal size 1–32,767. File paths
  are relative with plain components; paths to translate are absolute (never an option).
  Encoding refuses what decoding would refuse, so nothing invalid is ever sent.
- **Flow control:** every data stream has its own credit window, fixed by the protocol
  (terminal output 256 KiB, terminal input 64 KiB, kernel channel 64 KiB each way, each CROP
  connection 64 KiB each way). A sender keeps at most the window in flight; the receiver returns
  credit as it consumes; data beyond the window is a protocol violation. The agent reads the
  PTY only while it has credit, so a program that floods its terminal while the host takes
  nothing (no daemon credit, §6.5) blocks inside the distribution, and neither side's memory
  grows. A flood on one stream never holds up another (kernel channel lines keep flowing while
  the terminal is held back).
- **Errors:** a truncated, oversized, unknown, or malformed frame, bytes left over, or a
  violation ends the session with an error (the agent exits with status 1 and kills its
  kernel; the host ends the agent). No input makes either side panic.

### 3. Install and checksum (`console_wsl::install`, `console_pty::wsl::launch`)

The host ships the agent next to itself (`<host dir>/wsl-agent/<arch>/console-wsl-agent`;
`cargo xtask wsl-agent` puts development builds there) and installs it as
`$HOME/.local/share/console/console-wsl-agent-<version>-<arch>-<first 16 hex of SHA-256>`
(directory and file `0700`): versioned and content-addressed, never overwritten with other
content (§6.8). Every distribution-side command is `wsl.exe --distribution <name> [--user
<user>] --exec …`, an argument list; the scripts are constants with no quote, backslash, or
line break, start with `set -f; IFS=`, and take the file name as `$1`. Each script first
checks `id -u` and exits 96 for 0 or anything not a number.

Before **every** start the host runs the **check** (`/bin/sh -c <CHECK>`), which prints `uname
-m`, `$HOME`, and, if the file exists, its size and its bytes, both read through one open
descriptor. The host hashes the bytes itself; only a byte-exact copy of the agent it ships is
started. Missing or different: the **install** (binary on standard input, temporary file,
`chmod 700`, atomic rename), then the check again; still different: fallback. Then the
**start**: `wsl.exe --distribution <name> --exec <home>/.local/share/console/<file>`, the
absolute path, no shell (§6.10). After an install, a **cleanup** removes older copies that no
process executes.

**Between the check and the start the file is not locked.** A process running as the same user
inside the distribution could replace or rewrite it in the moments between the two `wsl.exe`
commands, and the start would then run that file. This is accepted, and stated in the code
(`console_wsl::install`): such a process already controls the kernel (it can edit the shell's
rc files, which the kernel runs; it can `ptrace` the agent where the distribution allows it),
and spec §12.1 places the agent in exactly that zone, "trusted relay in a user-writable
environment", treating everything it reports as untrusted. What the check guarantees is that a
corrupt, truncated, stale, or foreign copy at rest is never started, and that a copy changed at
rest is replaced before the next start. Other users of the distribution cannot write the
`0700` directory. A refusal of root by the scripts, the probe of the architecture, and the
agent's own refusal make sure nothing is installed or started as root.

### 4. The launch in the session host (`console_host::kernel::spawn_wsl`)

1. Read the shipped agent for this machine's architecture (WSL2 runs distributions of the
   machine's architecture); check, install, check, start (bounded: check 60 s, install 30 s,
   hello 30 s).
2. From the hello: the kernel's program is the launch spec's (a path in the distribution, or a
   name on the distribution's `PATH`), or the user's default shell when it names none. Its
   environment is the agent's environment (the distribution's own), Console's variables, and
   the launch spec's overrides (§6.7 WSL2). A Windows working directory is translated inside
   the distribution through the agent (`wslpath -u`); a path of the same distribution is used
   as it is.
3. The bootstrap plan (`console_kernel::plan`) is computed by the host as for a POSIX host
   (`windows: false`), with the agent's channel descriptors and its files directory (it ends in
   `/`, so the plan's joins give POSIX paths on a Windows host): bash, zsh, and fish run at Full
   level with their POSIX scripts, which travel in `Spawn` and are written by the agent. No
   `rebind` (POSIX kernels close their channel descriptors for every program they start).
4. The kernel's threads are the native ones over the agent's streams: the same engine, the
   same credit, the same markers.

### 5. Fallback

If the agent cannot be used (`NotShipped`, `ArchUnsupported`, `RootUser`, `CheckFailed`,
`InstallFailed`, `ChecksumMismatch`, `LaunchFailed`), the host runs `wsl.exe --distribution
<name> [--cd <dir>] [--exec <program> <args>]` under ConPTY at **Raw** level, with Console's
variables passed into the distribution through `WSLENV`, and `Kernel::wsl_fallback()` names the
reason (logged at warn). Prompt level in fallback would need the integration file inside the
distribution without the agent; not done (see Consequences).

### 6. Lost

The agent reports the kernel's exit (`Exited`). If its stream ends without one (`wsl
--shutdown`, a VM crash, the agent killed), the kernel is **lost**: `Kernel::lost()` returns
`WslStopped` (§6.8 "WSL VM shutdown"). Until the host protocol can carry a loss (contract change
request in the report), the host reports the exit as unknown, and the daemon records `Ended
(Unknown)` instead of `Lost(WslStopped)`.

### 7. CROP and paths

The CROP socket is `crop` in the session directory (ADR-115 item 5). A connection is relayed only
if its peer has the agent's UID (`SO_PEERCRED`) and its first line, within 10 s, is the token the
host gave in `Spawn`, compared in constant time; what follows the line is relayed as
`CropData`, the token is not. A wrong token is closed after 250 ms; at most 16 connections exist
(counting those presenting their token and those the host has not released). The host's
endpoint (M3-11) consumes `CropRelay`; until it exists, no token is given and the agent serves
no socket. Translations run `wslpath -u|-w -- <path>` found on the agent's `PATH`, 2 s each, at
most 16 at a time, output ≤ 4 KiB on one line.

### 8. Build

`cargo xtask wsl-agent` builds both musl targets with `-C linker=rust-lld -C
linker-flavor=ld.lld -C link-self-contained=yes` (the musl objects the Rust targets ship; no C
cross toolchain) and prints each SHA-256.

## Alternatives

- **Verify and start in one command** (v1: the check opens the file on descriptor 3, streams
  it, waits for `go`, then `exec /proc/self/fd/3`). It closes the replace-by-rename window but
  not a rewrite in place, needs a shell as the start command, and is not the `--exec <agent
  path>` of spec §6.10. Not taken; it can be revisited if the review wants the rename window
  closed.
- **Hash through `\\wsl.localhost\<distro>\…`** instead of a check command. Needs the 9P
  redirector in the host's logon session and still leaves the same window. Not taken.
- **The agent computes the bootstrap plan itself.** It would carry a second copy of the
  integration scripts and of the plan logic in every distribution. The host computes it once;
  the agent writes what it is given.
- **One agent per distribution serving several kernels** (§6.10 allows it if start-up is too
  slow). Half 2 measures the start-up cost first.
- **v1's daemon-side relay (`console-wsl-host`).** The daemon must not own pseudoterminals
  (§6.3, §14.2); replaced by this design.

## Consequences

- Contract change requests (host protocol): a host → daemon "kernel lost" event with a reason
  (or `kernel_exited` with a loss), and a fallback/transport field in `kernel_hello`, so that
  `Lost(WslStopped)` and "fallback mode" reach the surface. The engine needs `kernel_lost`,
  and `KernelHello.wsl` needs the identity the kernel already has (`Kernel::wsl_identity`).
- `LaunchSpec` has no WSL user; kernels run as the distribution's default user (`--user` is
  supported by `WslTarget` when the profile gets one).
- Each WSL2 kernel costs two `wsl.exe` runs before its start (check, start), three more on
  the first start of a version (install, check, cleanup).
- A killed agent leaves its small session directory behind (in `/tmp/console-<uid>/` when the
  distribution has no `XDG_RUNTIME_DIR`); a later agent does not clean it up.
- Prompt-level fallback for bash (rcfile through the automount path) is not implemented.

## Validation

Half 1 (no WSL2): `docs/progress/spikes/E2.md` "Half 1". Half 2 (WSL2 builder): end to end,
`wsl --shutdown`, measurements — pending.

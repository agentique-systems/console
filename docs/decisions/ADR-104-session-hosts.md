# ADR-104: One session host process per kernel session

Status: Recorded 2026-11-18 (D-04, spec §19.1), from Spike H (M0-10, merged), which proposes
adopting D-04 as written. Spec §6.3's in-process fallback is not needed.
Spec: §2.2, §5.2–§5.5, §6.1–§6.3, §6.5, §6.7, §6.8, §7.1, §10.2, §10.3, §12.2, §12.4, §13.5,
§14.2, §16 F-013, §1.5 M-03, M-04, M-09
Evidence: `docs/progress/spikes/H.md`; contract: `docs/protocols/host.md` (host protocol 1.0)

## Context

A daemon crash or upgrade must not end any kernel session (§6.8). A defect triggered by one
program's output must affect only that session. Native and WSL2 sessions should be served by one
engine (§6.3). The daemon must never parse terminal output (§5.1).

## Options

1. **PTYs in the daemon** (rejected in §19.1): a daemon crash ends every kernel.
2. **Handing PTY handles to a new daemon at upgrade** (rejected in §19.1).
3. **One session host process per kernel session (chosen)**, owning the PTY, containment,
   emulator and kernel channel; the daemon owns structure and history.
4. Fallback, if the host cannot meet M-04 or the memory budget (§6.3): the same engine inside
   the daemon, kernel sessions lost with a daemon crash, upgrades keep the old daemon running
   until its kernels end. **Not needed.**

## Decision

One session host process per kernel session (§6.3, §2.2):

- The engine is a library, `console-session` (`Engine<S: VtScreen>`, sans I/O): PTY bytes in
  order → emulator → output lines as reliable, sequenced `output` messages held until
  acknowledged; live-screen updates only while watched; input to bytes; resize; interrupt,
  terminate, kill; kernel exit; the host half of host protocol 1.0.
- `apps/console-host` is the process: it binds its own endpoint (first instance), registers
  itself, serves one daemon at a time (a new connection replaces the old), owns the PTY and
  containment (`console-pty`: ConPTY plus Job Object; POSIX session and process group), runs
  reader, writer and waiter threads with no polling, stops reading the PTY when the engine takes
  no output, and exits when the session ended and everything is acknowledged. `--foreground` for
  a debugger. It contains no `cfg(windows)` or `cfg(unix)`.
- The daemon side lives in `apps/consoled/src/hosts/` (`Link`, `HostConnection`, `spawn_host`,
  `discover`), because consoled must not depend on `console-session` (§14.2).
- Endpoint and registry: `HostEndpoint` (`host-<32 hex of the kernel session>`) with
  `Listener::bind_host` and `connect_host`: the §7.1 named pipe (user-only DACL, first instance)
  or a `0700` Unix socket, with the daemon's peer check. Registration files
  `<kernel session>.host` in `<runtime>/hosts/<channel>` (POSIX) or `<data>\hosts` (Windows),
  published atomically, removed on exit.
- Reliability and flow control are in `docs/protocols/host.md`: reliable messages with sequence
  numbers acknowledged only when durable; credit windows in both directions; the daemon sends no
  `submit_run` before it has received every reliable message below `status.next_seq`; a repeated
  `submit_run` for the handed-over run is ignored.
- Environment: login environment (`procenv`), `TERM` and friends, the launch spec's overrides,
  then `CONSOLE_KERNEL_SESSION_ID` (§6.7; the earlier `CONSOLE_SESSION_ID` is gone).

## Consequences

- **Memory is bounded without a daemon.** Reading stops when anything reliable waits to be sent
  or when unacknowledged messages leave less than one emulator feed (`MAX_PENDING_BYTES`, 2 MiB)
  of the 8 MB budget, so a host without a daemon holds the messages in flight plus at most one
  feed (§6.5, §6.8, §10.3).
- **Screens** are produced at most every 4 ms (tunable), held while DEC 2026 is open up to 150 ms;
  a new `watch_screen` starts with a reset built from the whole screen.
- **Program-controlled text** is sanitized in the host: a control character in a cell becomes
  U+FFFD; a screen row longer than 16 KiB is cut for display only.
- **Raw level only so far:** `launch` hands over the run; no `run_finished` for Raw (the daemon
  ends the run on `kernel_exited`); Full and Prompt `launch` answer `spawn_failed(Other)` until
  M1.
- **Starting a Windows kernel costs ConPTY's start:** 170–190 ms p50 from `launch` to
  `run_started` through the in-box ConPTY and `cmd`, against 10–15 ms on Linux; the host itself
  listens within 16–32 ms. Single starts reached 0.4–1.0 s on a fresh builder.
- **Tests of detached processes** need `remote run --direct-nextest` on Windows (inside cargo's
  kill-on-close job, breakaway is refused and the tests print SKIP) and must end their hosts on
  every path: a runner timeout leaves detached hosts running and they lock `console_host.exe` on
  a reused builder slot (`LNK1104`).
- **Follow-ups (H.md):** release builds; M-09's 10-minute idle window (10 s measured); the pinned
  ConPTY (ADR-111; not on the EC2 image, so every Windows number is in-box ConPTY); macOS
  (compiles only); Full and Prompt levels and the key encoder (M1); a host starting its daemon
  (M1). For M1 (M0-09 review): byte-bounded client event queue; op-log limits.

## Validation

Spike H (`docs/progress/spikes/H.md`, 2026-11-17; runs on EC2 as the builders' standard user,
**debug builds**, libghostty-vt unless noted). Nothing here ran on the local PC.

| What | Windows (EC2 c6i.2xlarge, in-box ConPTY) | Linux arm64 (EC2 c6g.4xlarge) |
|---|---|---|
| Survival: 20 busy hosts, daemon hard-killed (Windows: kill-on-close job closed; Linux: process group SIGHUP then SIGKILL), new daemon resumes via registry; every line once and in order | pass (10.1 s) | pass (17.6 s; 53.4 s in another run) |
| Lines the killed daemon had stored per kernel, p50 / max | 12,840 / 21,480 | 25,291 / 28,037 |
| Output a host held with no daemon, max | 199 KiB | 267 KiB (8 MB budget) |
| Reconnect to `status` per host, p50 / max | 0.42 / 0.64 ms | 0.70 / 1.01 ms |
| Detachment from kill-on-close job or killed process group (`host.rs`) | pass | pass |
| Version skew: 2.0+1.0 daemon accepts a 1.0 host; 2.0-only refused with `IncompatibleVersion`, host keeps serving | pass (simulated; only 1.0 exists today) | pass (same) |
| **Console's share of a typed character's round trip (input → PTY write, PTY read → screen update), p50 / p95** vs M-04 p95 ≤ 1 ms | 0.199 / 0.251 ms (max 0.560) | 0.197 / 0.225 ms (max 0.352) |
| Same, default backend (`alacritty_terminal`) | not run | 0.308 / 0.351 ms |
| End to end through the real host process, including the terminal's own echo, p50 / p95 | 0.239 / 0.310 ms | 0.204 / 0.242 ms |
| Host memory without a kernel | 7,864 KiB working set, 5 threads | 4,708 KiB RSS, 2 threads |
| Host memory with an idle shell (host only; not the shell or ConPTY's `conhost.exe`) | 9,264 KiB | 7,132 KiB |
| Idle over 10 s with an idle shell | 0 ms CPU time, 0 cycles | 0 context switches per second |
| Start-up, child process: spawn → listening / kernel running, p50 (n = 10) | 32.3 / 189.7 ms | 7.1 / 10.6 ms |
| Start-up, `spawn_detached`: spawn → listening / kernel running, p50 | 15.6 / 171.3 ms | 11.1 / 14.5 ms |

A second Windows load run (B at `537c23d`) and second Linux run gave the same results within the
spread (Windows share p95 0.225 ms; Linux 0.269 ms). Windows run B's survival test hung on a bug
of the test's own daemon (fixed in `ee005ea`), not on the host.

Gates: Linux clippy clean, nextest 825 of 825 (run `20261117-230142-e9cb` at `6e967d4`).
Windows clippy clean, nextest 859 of 862 (run `20261117-233728-7ce7` at `e7a86af`): the 2 known
`procenv_windows` failures of batch logons, and `consoled::daemon
a_daemon_with_a_client_does_not_exit_idle`, which passed in two other runs. Compile checks for
`x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` pass for `console-session`, `console-host`,
`consoled`, `console-platform`, `console-client`; `console-store` for macOS is prevented by its C
dependency (`libsqlite3-sys`: `cc: error: unrecognized command-line option
'-mmacosx-version-min=11.0'`). Clippy on `xtask` fails on `main` (not in files this work touched).

The load figures are for the Windows in-box ConPTY and **debug builds**; the 10-minute idle
window of M-09 is **pending** (10 s measured). Earlier evidence agrees on the hop: the v1
named-pipe echo hop p95 was 28–32 µs (`docs/progress/salvage.md` §8.4).

# Spike H — session hosts (spec §19.2, D-04)

Date: 2026-11-17 · WP M0-10 · Spec: §2.2, §5.2–§5.5, §6.1–§6.3, §6.5–§6.8, §7.1, §10.2,
§10.3, §12.2, §12.4, §13.5, §14.1–§14.2, §16 F-013, §19.1 D-04, §19.2 Spike H, §1.5 M-03/M-04/M-09.

**Status: built, not yet run.** The AWS SSO session of profile `agentique-lab` expired before
the first EC2 run (`remote run` stopped with "the AWS SSO session … has expired"); per
COMMON.md nothing was retried and no login was attempted. This PC may not build these crates
(brief, "Facts added on 2026-11-17"), so **nothing below has been compiled or run except the
`xtask` change** (one local build through the build slot, as the brief allows). Every
measurement is **pending**; Windows and Linux are both "pending" in the sense of spec §13.1
rule 6.

## What was built

| Part | Where | What it is |
|---|---|---|
| Session engine | `crates/console-session/src/engine.rs` | `Engine<S: VtScreen>`, sans I/O: PTY bytes in order → `console_terminal::Emulator` → output lines as reliable, sequenced `output` messages held until acknowledged; live-screen updates only while watched; `input` (text, paste) → bytes; resize; interrupt/terminate/kill as actions; kernel exit; the host half of host protocol 1.0 (handshake, `status`, reliability, both credit windows). |
| Conversions | `convert.rs` | Emulator lines → `LogicalLine` segments of ≤ 16 KiB cut at cluster boundaries; screen changes → `ScreenUpdate` parts of ~64 KiB (`more`); control characters → U+FFFD. |
| Input | `input.rs` | Text and pastes (sanitized, CR line ends across parts, bracketed when mode 2004 is on). Keys write only their text without Ctrl/Alt/Super; the key encoder moves into `console-terminal` in M1 (spec §5.5, D-05). |
| Host endpoint, registry | `crates/console-platform/src/ipc/mod.rs`, `registry.rs` | `HostEndpoint` (`host-<32 hex of the kernel session>`) with `Listener::bind_host` and `connect_host`: the §7.1 named pipe (user-only DACL, first instance) or `0700` socket, with the same peer check as the daemon's endpoint. Registration files `<kernel session>.host` in `<runtime>/hosts/<channel>` (POSIX) or `<data>\hosts` (Windows), published atomically, removed on exit. `FrameReader::read_counted`: a frame with its wire length, so credit counts what was sent even for fields a build does not know. |
| Daemon side | `apps/consoled/src/hosts/` | `Link` (sans I/O): answers `hello`, checks `status`, `ReliableReceiver`, output window, input credit and sequence; `HostConnection` (async); `spawn_host` (detached, `spawn_detached`); `discover` (the registry reader). The engine's and the host's tests use it as their daemon; consoled does not depend on the engine (§14.2). |
| Kernel environment | `crates/console-platform/src/procenv/mod.rs` | `session_environment` sets `CONSOLE_KERNEL_SESSION_ID` (§6.7), no longer v1's `CONSOLE_SESSION_ID`. |
| Session host | `apps/console-host` | The process: binds its endpoint (first instance), registers, serves one daemon at a time (a new connection replaces the old), owns the kernel's PTY and containment (`console-pty`: ConPTY + Job Object; POSIX session and process group), reader/writer/waiter threads (no polling), stops reading the PTY when the engine takes no output, exits when the session ended and everything is acknowledged. `--foreground` for a debugger. No `cfg(windows)`/`cfg(unix)`. |
| Remote option | `xtask/src/remote/{run,scripts}.rs` | `remote run --direct-nextest [--prepare "<cargo args>"] -- nextest run …` runs `cargo-nextest` directly (Windows `cargo-nextest.exe nextest run …`; Linux the same), outside cargo's kill-on-close job; `--prepare` runs one cargo command first (for `xtask vt`). Quoted like the existing path; unit tests added. |

## Tests (written; pending their first run)

* **Engine** (`crates/console-session/src/engine_tests.rs`): a deterministic world of one engine,
  one daemon `Link` at a time, and a fake PTY, with in-memory queues that a reconnect empties.
  Unit tests: a Raw kernel's whole life; nothing reliable before the daemon's `ack` after a
  reconnect, everything after it resent; a daemon that returns credit but never acknowledges
  stops the reading at the 8 MB budget; a daemon that returns no credit receives at most its
  window; screens only while watched, a reset first on every connection; DEC 2026 holds the
  screen until 150 ms; input written once and in order with credit always returned; a new
  input window waits for input of the old connection; bracketed paste; ending before and after
  launch; `submit_run` repeat ignored; bad acknowledgements; resize. **Property test**: random
  interleavings of feeds, deliveries, acks, credit returns, input (with repeated sequence
  numbers), resizes, watches, and reconnects at any point (resuming from what was acknowledged
  or from everything stored): every line once and in order, input at most once and in order,
  credit and budget never exceeded, screens only while watched.
* **Host binary** (`apps/console-host/tests/host.rs`): a Raw kernel's life and exit (300 lines,
  exit code 3, registration removed); a daemon that dies with stored-but-unacknowledged lines
  is replaced by one that resumes and ends with exactly 20,000 lines; paste reaches the kernel,
  kill reports signal 9; spawn failure; terminate before launch; a second host for one session
  exits with code 1; **version skew**; **detachment** (light).
* **Load and measurements** (`apps/console-host/tests/load.rs`, feature `load-tests`, EC2 only):
  survival of 20 busy hosts, hop cost, memory and idle cost, start-up time.

### Version skew: how it is simulated

`DAEMON_SUPPORTED` holds only 1.0 today, so there is no previous major to test against. The test
gives the daemon side an identity that serves major 2 with 1 as its previous major
(`supported = [2.0, 1.0]`) and connects it to the real host binary, which speaks 1.0 — the "old
host". It must be accepted at 1.0. A daemon that serves only 2.0 must be refused with
`IncompatibleVersion`, and the host must keep serving a compatible daemon afterwards.

### Survival and detachment: the method

A test daemon (the test binary re-executed in role `daemon`) starts in a kill-on-close job
**with** breakaway (Windows) or in its own process group (POSIX), waits for `go`, starts 20 hosts
with `spawn_host` (`spawn_detached`), launches a flooding kernel in each (numbered lines as fast
as the terminal takes them), and stores every line before it acknowledges it (its store persists
the acknowledged sequence number with the data, as host.md requires). When every kernel has
delivered 2,000 lines it reports; two seconds later the test kills it the hard way (closes the
job; or SIGHUP then SIGKILL to the group), waits three seconds, and then, as the new daemon:
finds every host through the registry; resumes each from the dead daemon's store; receives
everything the host held (asserted ≤ 8 MB + one feed: the kernel blocked) and 2,000 new lines
(the kernel kept running); checks every line once and in order (counters from 0, and resent
lines identical to stored ones); checks that screens resume with a reset after `watch_screen`;
kills each kernel and waits for each host to exit. On Windows inside cargo's job the start is
refused with `BreakawayRefused` and the test prints SKIP; it needs `--direct-nextest`.

## Measurements

All pending. Each is printed by `tests/load.rs` as `MEASURE <name> …` (n, p50, p95, max).

| Measurement | Windows (EC2, in-box ConPTY) | Linux arm64 (EC2) | Backend |
|---|---|---|---|
| Survival: 20 busy hosts, daemon killed, resume, no loss/duplicate | pending | pending | libghostty-vt |
| Detachment from a kill-on-close job / killed process group | pending | pending | both |
| Version skew (2.0+1.0 daemon accepts 1.0 host; 2.0-only refused) | pending | pending | default |
| Hop: input sent → bytes written (in-process host), p50/p95 | pending | pending | libghostty-vt |
| Hop: bytes read → screen update received, p50/p95 | pending | pending | libghostty-vt |
| Hop: Console share (sum of both), p50/p95 vs M-04 ≤ 1 ms | pending | pending | libghostty-vt |
| End to end through the host process (includes the terminal's echo) | pending | pending | libghostty-vt |
| Memory per idle host (working set / RSS), without and with an idle `cmd`/`bash` | pending | pending | both |
| Start-up: spawn → registered → listening → kernel running (child, detached) | pending | pending | libghostty-vt |
| Idle CPU over 10 s; context switches per second (Linux) / cycles (Windows) | pending | pending | libghostty-vt |

The Windows EC2 image has only the in-box ConPTY (brief): the host falls back to it with a
warning in its log (`PtyBackend::os_builtin`), so every Windows number will be in-box ConPTY.

### Commands to run (once AWS works again)

```
# gates, default backend
xtask remote run --os linux-arm64 --wp M0-10 -- clippy -p console-session -p console-host -p xtask --all-targets --features console-host/load-tests -- -D warnings
xtask remote run --os windows     --wp M0-10 -- clippy -p console-session -p console-host -p xtask --all-targets --features console-host/load-tests -- -D warnings
xtask remote run --os linux-arm64 --wp M0-10 -- nextest run -p console-session -p console-host -p xtask -p console-platform -p console-pty -p console-terminal -p console-protocol
xtask remote run --os linux-arm64 --wp M0-10 -- check -p console-session -p console-host --target x86_64-unknown-linux-gnu
xtask remote run --os linux-arm64 --wp M0-10 -- check -p console-session -p console-host --target aarch64-apple-darwin
# Windows outside cargo's job (detachment, survival), with libghostty-vt (built xtask copy)
xtask-m0-10 remote run --os windows --wp M0-10 --direct-nextest --prepare "xtask vt" -- nextest run -p console-session -p console-host --features console-host/load-tests,console-host/ghostty --no-capture
# Linux measurements and survival with libghostty-vt
xtask remote run --os linux-arm64 --wp M0-10 -- xtask vt --then "nextest run -p console-session -p console-host --features console-host/load-tests,console-host/ghostty --no-capture"
# memory per host with the default backend, for comparison
xtask remote run --os linux-arm64 --wp M0-10 -- nextest run -p console-host --features load-tests --no-capture -E test(memory_and_idle)
```

## Design choices (inside the brief; listed for review)

1. **Reading stops** when anything reliable waits to be sent, or when unacknowledged messages
   leave less than one emulator feed (`MAX_PENDING_BYTES`, 2 MiB) of the 8 MB budget. So a host
   without a daemon holds the messages in flight plus at most one feed's output, and a host with
   a slow daemon at most 8 MB plus one library piece (spec §6.5, §6.8, §10.3; host.md "Flow
   control").
2. **Screens** are produced at most every 4 ms (tunable), at once after a quiet moment; held
   while DEC 2026 is open, up to 150 ms; a new `watch_screen` supersedes parts of an older
   update and starts with a reset built from the whole screen.
3. **Raw level only**: `launch` hands over the run; `run_started` follows the spawn; no
   `run_finished` (the domain forbids it for Raw: the run ends with the kernel); `kernel_exited`
   is sent once the output has ended *and* the exit is known. `submit_run` repeating the raw run
   is ignored; any other is a protocol error. Full/Prompt `launch` → `spawn_failed(Other)`.
4. **Input credit across connections**: a new connection's input window opens only when input
   of earlier connections has been written (host.md "Reconnect").
5. **One daemon at a time**: a new connection replaces the current one.
6. **Program-controlled text**: a control character in a cell becomes U+FFFD; a pathological
   screen row longer than 16 KiB is cut for display only.
7. **Environment** (§6.7): the login environment (`procenv`), `TERM` and friends via
   `session_environment`, the launch spec's overrides, then `CONSOLE_KERNEL_SESSION_ID`.
   Programs must be absolute paths (resolution belongs to profile detection).

## Proposed decision

**Not yet decidable on evidence.** The proposal for the lead, conditional on the pending runs:
adopt D-04 (one host process per kernel session) if, on both Windows and Linux arm64, (a) the
survival test passes for 20 busy hosts with the daemon killed by job or process-group
teardown, (b) the Console share of the hop is within M-04 (p95 ≤ 1 ms), and (c) an idle host
with libghostty-vt stays within a few MiB of working set. Earlier evidence suggests (b) and (c)
will hold (v1: a named-pipe keypress echo hop p95 28–32 µs, salvage §8.4; Spike V: an 80×24
libghostty-vt instance +17 to +172 KiB), but it is not this design's evidence. If (b) or (c)
fails, the engine already runs in-process (the hop test runs `console_host::run` on a thread),
so the fallback of §6.3 needs no new engine.

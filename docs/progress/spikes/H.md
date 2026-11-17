# Spike H — session hosts (spec §19.2, D-04)

Date: 2026-11-17 · WP M0-10 · Spec: §2.2, §5.2–§5.5, §6.1–§6.3, §6.5–§6.8, §7.1, §10.2,
§10.3, §12.2, §12.4, §13.5, §14.1–§14.2, §16 F-013, §19.1 D-04, §19.2 Spike H, §1.5 M-03/M-04/M-09.

**Status: run on EC2, Windows Server (x86_64, in-box ConPTY) and Linux arm64 (Graviton), as the
builders' standard user, debug builds.** Nothing here was built or run on the local PC (brief,
"Facts added on 2026-11-17"); the local PC ran `cargo fmt --all --check` and the one `xtask`
build. macOS: compiles only (§13.1 rule 6).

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
| Remote option | `xtask/src/remote/{run,scripts}.rs` | `remote run --direct-nextest [--prepare "<cargo args>"] -- nextest run …` runs `cargo-nextest` directly (Windows `cargo-nextest.exe nextest run …`; Linux the same), outside cargo's kill-on-close job; `--prepare` runs one cargo command first (for `xtask vt`, or clippy). Unit tests added. |

## Tests

* **Engine** (`crates/console-session/src/engine_tests.rs`): a deterministic world of one engine,
  one daemon `Link` at a time, and a fake PTY, with in-memory queues that a reconnect empties.
  Unit tests: a Raw kernel's whole life; nothing reliable before the daemon's `ack` after a
  reconnect, everything after it resent; a daemon that returns credit but never acknowledges
  stops the reading at the 8 MB budget; a daemon that returns no credit receives at most its
  window; screens only while watched, a reset first on every connection; DEC 2026 holds the
  screen until 150 ms; input written once and in order with credit always returned; a new
  input window waits for input of the old connection; bracketed paste; ending before and after
  launch; `submit_run` repeat ignored; bad acknowledgements; resize. **Property test** (48
  cases): random interleavings of feeds, deliveries, acks, credit returns, input (with repeated
  sequence numbers), resizes, watches, and reconnects at any point (resuming from what was
  acknowledged or from everything stored): every line once and in order, input at most once
  and in order of its sequence numbers, credit and budget never exceeded, screens only while
  watched. Its one failure so far was in the model, not the engine; the seed is kept in
  `proptest-regressions/engine_tests.txt`.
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
with `spawn_host` (`spawn_detached`), then launches a flooding kernel in each (numbered lines as
fast as the terminal takes them), and stores every line before it acknowledges it (its store
persists the acknowledged sequence number with the data, as host.md requires). When every
kernel has delivered 2,000 lines it reports; two seconds later the test kills it the hard way
(closes the job; or SIGHUP then SIGKILL to the group), waits three seconds, and then, as the new
daemon: finds every host through the registry; resumes each from the dead daemon's store;
receives everything the host held (asserted ≤ 8 MB + one feed: the kernel blocked) and 2,000
new lines (the kernel kept running); checks every line once and in order (counters from 0, and
resent lines identical to stored ones); checks that screens resume with a reset after
`watch_screen`; kills each kernel and waits for each host to exit. On Windows inside cargo's
job the start is refused with `BreakawayRefused` and the test prints SKIP; it needs
`--direct-nextest`. The light detachment test in `host.rs` does the same for one host started
from a launcher in a kill-on-close job (Windows) or a process group that is killed (POSIX).

## Results

WINDOWS_RESULTS

### Linux arm64 (EC2 c6g.4xlarge, Ubuntu 24.04, `runner`, debug build)

Two load runs: **A** = 20261117-225749-0c50 at 70b3f4d (the current survival test), **B** =
20261117-223831-d3a6 at e93a686; both with libghostty-vt (`--prepare "xtask vt"`, `--features
load-tests,ghostty`). **D** = 20261117-224927-47ac at e93a686, default backend
(alacritty_terminal). Functional tests: run 20261117-230142-e9cb at d3c3d77.

| What | Result (A; B in brackets) | Backend |
|---|---|---|
| Survival: 20 busy hosts, daemon's process group killed, resume, no loss or duplicate | **pass** in A (17.6 s) and B (53.4 s) | libghostty-vt |
| Detachment (host outlives a killed process group) | **pass** (`host.rs`) | default |
| Version skew (2.0+1.0 daemon accepts the 1.0 host; 2.0-only refused, host serves on) | **pass** (`host.rs`) | default |
| Hop: input sent → bytes written (in-process host) | p50 0.075, p95 0.091 ms [0.083, 0.103] | libghostty-vt |
| Hop: bytes read → screen update received | p50 0.121, p95 0.142 ms [0.135, 0.170] | libghostty-vt |
| **Console share** (sum of both hops) vs M-04 p95 ≤ 1 ms | **p50 0.197, p95 0.225 ms**, max 0.352 [0.218, 0.269, max 0.386] | libghostty-vt |
| Console share, default backend (run D) | p50 0.308, p95 0.351 ms | default |
| The terminal's own echo (written → read; not Console's) | p50 0.015, p95 0.017 ms | — |
| End to end through the real host process (includes the echo) | p50 0.204, p95 0.242 ms [0.217, 0.267] | libghostty-vt |
| Memory: host without a kernel (RSS) | 4,708 KiB, 2 threads, 11 fds [4,704 KiB] | libghostty-vt |
| Memory: host with an idle `bash` (host RSS only, not `bash`) | 7,132 KiB, 6 threads [7,312 KiB] | libghostty-vt |
| Memory, default backend (run D): without / with idle `bash` | 4,504 / 4,920 KiB | default |
| Idle: host's context switches over 10 s with an idle `bash` | 0.00 per second (A, B, D) | both |
| Start-up, child: spawn → registered / listening / kernel running (n = 10) | p50 6.5 / 7.1 / 10.6 ms; p95 10.7 / 11.8 / 15.3 ms [p50 4.5 / 4.9 / 8.5] | libghostty-vt |
| Start-up, detached (`spawn_detached`, n = 10) | p50 6.9 / 11.1 / 14.5 ms; p95 21.3 / 30.9 / 34.3 ms [p50 4.9 / 6.5 / 10.2] | libghostty-vt |
| Survival: spawn → listening, 20 detached hosts one after the other | p50 4.3, p95 4.6 ms | libghostty-vt |
| Survival: `launch` → `run_started` while the other kernels start and flood | p50 154, p95 854 ms | libghostty-vt |
| Survival: reconnect → `status` per host | p50 0.70, p95 0.79, max 1.01 ms [0.82, 0.93, 1.49] | libghostty-vt |
| Survival: output a host held while no daemon was connected | p50 260 KiB, max 267 KiB [262, 267] | libghostty-vt |
| Survival: lines the killed daemon had stored per kernel | p50 25,291, max 28,037 (≥ 2 s of flooding) | libghostty-vt |

Hop: 195 typed characters (`a`, in lines of 39, each line ended by an unmeasured Enter) into a
Raw kernel that reads lines, so the terminal echoes what is typed; 80×24, screen watched; a
sample ends when a screen update shows the cursor moved. "In-process" runs `console_host::run` on a thread of the test so that one clock sees
the host's `hop` trace events and the daemon side; the end-to-end figure uses the real binary.
Idle: Linux has no per-process CPU time worth quoting at 10 s granularity, so it is context
switches (`/proc/<pid>/status`); M-09 asks for no timer wakeups above 1 Hz, and the host has
none (all its threads block). The measurement window is 10 s, not M-09's 10 minutes (accepted
deviation).

### Gates

| Gate | Result |
|---|---|
| `cargo fmt --all --check` (local) | pass |
| Linux clippy `-D warnings`, nextest | **pass**: clippy clean; nextest 825 passed, 0 failed (run 20261117-230142-e9cb at d3c3d77) |
| Windows clippy `-D warnings`, nextest (`--direct-nextest`) | GATES_WINDOWS |
| `check --all-targets --target x86_64-unknown-linux-gnu --target aarch64-apple-darwin` (Linux builder) | **pass** for `console-session`, `console-host`, `consoled`, `console-platform`, `console-client` (run 20261117-230800-4d72 at 1964de6); `console-store` x86_64 pass (run 20261117-230800-7255); `console-store` for macOS is prevented by its C dependency: `libsqlite3-sys v0.40.0`: `cc: error: unrecognized command-line option '-mmacosx-version-min=11.0'` (run 20261117-230142-3786) |

Clippy covers `console-session`, `console-host` (with `load-tests`), `consoled`,
`console-platform`, and the other direct dependents of `console-platform` (`console-client`,
`console-store`). `xtask` is tested but not linted: clippy on it fails on `main` already
(`hygiene/policy.rs`: variant `Lines` never constructed; `deps.rs:504`, `policy.rs:1216`: for
loop over a single element; run 20261117-215943-7bba at 31db423), none of it in files this
package touched.

## Findings

1. **Raw runs get no `run_finished`**: the domain forbids it for Raw; the run ends with the
   kernel, so the daemon ends it on `kernel_exited`.
2. **Input credit must reach the daemon side on its own**: a host returns input credit while no
   event is due; `consoled::hosts` surfaces it as `FromHost::InputCredit` (the detachment test
   hung on its second paste before that).
3. **A host without a daemon holds little**: reading stops once anything reliable is unsent, so
   a host whose daemon died holds what was in flight plus one emulator feed (at most 267 KiB on
   Linux), far below the 8 MB budget, and its kernel blocks on a full PTY within seconds.
4. **Tests of detached processes leave them behind when the test runner kills the test** (its
   timeout): the hosts are detached by design. On a reused Windows builder they then lock
   `console_host.exe` for the next run in that slot (`LNK1104`, run 20261117-225722-bb72; the
   builder powered off after 20 idle minutes and the next run got a fresh one). The survival test
   now bounds its first wait (60 s) and, on failure, ends every registered host before it
   panics, and the load runs use nextest's `ci` profile (180 s).
5. **Windows needs `--direct-nextest` for detachment tests**: inside cargo's kill-on-close job
   breakaway is refused (`BreakawayRefused`), so the tests print SKIP there.
6. **First start-ups on a fresh Windows builder are slow** (see the Windows table: the p95 of ten
   start-ups is one early outlier); the steady-state start is tens of milliseconds.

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
   `run_finished`; `kernel_exited` is sent once the output has ended *and* the exit is known.
   `submit_run` repeating the raw run is ignored; any other is a protocol error. Full/Prompt
   `launch` → `spawn_failed(Other)`.
4. **Input credit across connections**: a new connection's input window opens only when input
   of earlier connections has been written (host.md "Reconnect").
5. **One daemon at a time**: a new connection replaces the current one.
6. **Program-controlled text**: a control character in a cell becomes U+FFFD; a pathological
   screen row longer than 16 KiB is cut for display only.
7. **Environment** (§6.7): the login environment (`procenv`), `TERM` and friends via
   `session_environment`, the launch spec's overrides, then `CONSOLE_KERNEL_SESSION_ID`.
   Programs must be absolute paths (resolution belongs to profile detection).

## Proposed decision

PROPOSED_DECISION

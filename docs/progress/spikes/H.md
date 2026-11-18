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
| Daemon side | `apps/consoled/src/hosts/` | `Link` (sans I/O): answers `hello`, checks `status`, `ReliableReceiver`, output window, input credit and sequence; `HostConnection` (async); `spawn_host` (detached, `spawn_detached`); `discover` (the registry reader; it deletes a registration whose endpoint is not served). The engine's and the host's tests use it as their daemon; consoled does not depend on the engine (§14.2). |
| Kernel environment | `crates/console-platform/src/procenv/mod.rs` | `session_environment` sets `CONSOLE_KERNEL_SESSION_ID` (§6.7), no longer v1's `CONSOLE_SESSION_ID`. |
| Session host | `apps/console-host` | The process: binds its endpoint (first instance), registers, serves one daemon of its channel at a time (a new connection replaces the old), owns the kernel's PTY and containment (`console-pty`: ConPTY + Job Object; POSIX session and process group), reader/writer/waiter/interrupter threads (no polling), stops reading the PTY when the engine takes no output, ends an exited kernel's output after a grace, exits when the session ended and everything is acknowledged. `--foreground` for a debugger. No `cfg(windows)`/`cfg(unix)`. |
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
`--direct-nextest`. Where `CONSOLE_REQUIRE_DETACHMENT` is set (`-- nextest run --config
env.CONSOLE_REQUIRE_DETACHMENT='1' …`), a refusal fails the detachment, survival, and detached
start-up tests instead, so a run meant to prove detachment cannot pass by skipping. The light
detachment test in `host.rs` does the same for one host started from a launcher in a
kill-on-close job (Windows) or a process group that is killed (POSIX).

## Results

### Windows (EC2 c6i.2xlarge, Windows Server, `console-runner` standard user, in-box ConPTY, debug build)

The image has no pinned ConPTY, so every Windows number is the **in-box ConPTY** (the host falls
back with a warning in its log). Load runs: **A** = 20261117-232113-f65a at 2886705 (code as
d3c3d77), **B** = 20261117-223547-b553 at 930cfbb (its survival test hung on a bug of the
*test* daemon, which dropped "flowing" reports of earlier hosts; fixed in e93a686). Both with
libghostty-vt, `--direct-nextest --prepare "xtask vt"`, outside cargo's kill-on-close job.
Functional tests: run 20261117-222508-a703 at 930cfbb (`--direct-nextest`).

| What | Result (A; B in brackets) | Backend |
|---|---|---|
| Survival: 20 busy hosts, daemon's kill-on-close job closed, resume, no loss or duplicate | **pass** in A (10.1 s) | libghostty-vt |
| Detachment (host outlives its launcher's closed kill-on-close job) | **pass** (`host.rs`) | default |
| Version skew (2.0+1.0 daemon accepts the 1.0 host; 2.0-only refused, host serves on) | **pass** (`host.rs`) | default |
| Hop: input sent → bytes written (in-process host) | p50 0.081, p95 0.108 ms [0.075, 0.091] | libghostty-vt |
| Hop: bytes read → screen update received | p50 0.119, p95 0.154 ms [0.113, 0.136] | libghostty-vt |
| **Console share** (sum of both hops) vs M-04 p95 ≤ 1 ms | **p50 0.199, p95 0.251 ms**, max 0.560 [0.186, 0.225, max 0.538] | libghostty-vt |
| ConPTY's own echo (written → read; not Console's) | p50 0.045, p95 0.061 ms, max 9.9 ms | — |
| End to end through the real host process (includes the echo) | p50 0.239, p95 0.310 ms [0.244, 0.296] | libghostty-vt |
| Memory: host without a kernel (working set) | 7,864 KiB, 5 threads, 104 handles [7,868 KiB] | libghostty-vt |
| Memory: host with an idle `cmd` (host only; not `cmd.exe` or ConPTY's `conhost.exe`) | 9,264 KiB, 8 threads, 115 handles [9,304 KiB] | libghostty-vt |
| Idle: host CPU time and CPU cycles over 10 s with an idle `cmd` | 0.000 ms, 0 cycles (A and B) | libghostty-vt |
| Start-up, child: spawn → registered / connected / kernel running (n = 10) | p50 31.6 / 32.3 / 189.7 ms; p95 137.8 / 138.5 / 572.6 ms [p95 543 / 544 / 1,015] | libghostty-vt |
| Start-up, detached (`spawn_detached`, n = 10) | p50 15.1 / 15.6 / 171.3 ms; p95 375.7 / 376.7 / 547.0 ms [p50 14.7 / 15.2 / 87.2] | libghostty-vt |
| Survival: spawn → connected, 20 detached hosts one after the other | p50 15.9, p95 127.9, max 775 ms | libghostty-vt |
| Survival: `launch` → `run_started` while the other kernels start and flood | p50 190, p95 190, max 199 ms | libghostty-vt |
| Survival: reconnect → `status` per host | p50 0.42, p95 0.47, max 0.64 ms | libghostty-vt |
| Survival: output a host held while no daemon was connected | p50 161 KiB, max 199 KiB | libghostty-vt |
| Survival: lines the killed daemon had stored per kernel | p50 12,840, max 21,480 (≥ 2 s of flooding) | libghostty-vt |

"Connected" is when the daemon has the host's `status` (connection, handshake, and status
done; the host's endpoint listens before it registers, so "registered" comes first). These
rows were named "listening" in the runs quoted here (`start.*.listening_ms`,
`survival.start_listening_ms`); the measurement is the same. "Kernel running" on Windows is
dominated by ConPTY and `cmd` start-up (in-box ConPTY starts a `conhost.exe` per session),
about 170–190 ms at p50; a daemon is connected to the host within 16–32 ms. The p95 of ten
start-ups is one slow start (first starts of a new binary on a fresh builder). The default
backend was compared on Linux only.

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
| Start-up, child: spawn → registered / connected / kernel running (n = 10) | p50 6.5 / 7.1 / 10.6 ms; p95 10.7 / 11.8 / 15.3 ms [p50 4.5 / 4.9 / 8.5] | libghostty-vt |
| Start-up, detached (`spawn_detached`, n = 10) | p50 6.9 / 11.1 / 14.5 ms; p95 21.3 / 30.9 / 34.3 ms [p50 4.9 / 6.5 / 10.2] | libghostty-vt |
| Survival: spawn → connected, 20 detached hosts one after the other | p50 4.3, p95 4.6 ms | libghostty-vt |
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
| Windows clippy `-D warnings`, nextest (`--direct-nextest`) | clippy clean; nextest 859 of 862 passed (run 20261117-233728-7ce7 at 2886705): the 2 known `procenv_windows` failures of batch logons (STATUS.md) and `consoled::daemon a_daemon_with_a_client_does_not_exit_idle` (the daemon process was still alive 4 s after logging "daemon stopped"), which passed in run 20261117-222508-a703 and in the rerun 20261117-234239-f6f7 (`-p consoled -p console-platform`: 435 of 437, only the 2 known). Nothing this package changed runs after that log line. |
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
   Linux, 199 KiB on Windows), far below the 8 MB budget, and its kernel blocks on a full PTY within seconds.
4. **Tests of detached processes leave them behind when the test runner kills the test** (its
   timeout): the hosts are detached by design. On a reused Windows builder they then lock
   `console_host.exe` for the next run in that slot (`LNK1104`, run 20261117-225722-bb72; the
   builder powered off after 20 idle minutes and the next run got a fresh one). The survival test
   now bounds its first wait (60 s) and, on failure, ends every registered host before it
   panics; the last Windows load run used nextest's `ci` profile (180 s per test).
5. **Windows needs `--direct-nextest` for detachment tests**: inside cargo's kill-on-close job
   breakaway is refused (`BreakawayRefused`), so the tests print SKIP there (and fail where
   `CONSOLE_REQUIRE_DETACHMENT` is set).
6. **Starting a Windows kernel costs ConPTY's start**: 170–190 ms at p50 from `launch` to
   `run_started` (in-box ConPTY, `cmd`), against 10–15 ms on Linux; the host's own start is
   15–32 ms. Single starts reach 0.4–1.0 s on a fresh builder.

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
5. **One daemon at a time**: a new connection replaces the current one, at once. The host
   serves only a daemon of its own channel (its `hello_ack` names the channel); any other
   process of the user that connects still takes the host from its daemon (§12.1: same-user
   peers are trusted).
6. **Program-controlled text**: a control character in a cell becomes U+FFFD; a pathological
   screen row longer than 16 KiB is cut for display only.
7. **Environment** (§6.7): the login environment (`procenv`), then `TERM` and friends and
   `CONSOLE_KERNEL_SESSION_ID` via `session_environment`, then the launch spec's overrides,
   which win over all of it (`procenv` documents and tests that; spec §6.7 says nothing about
   the order). Programs must be absolute paths (resolution belongs to profile detection).
   Known gap for M4: on macOS each launch captures the login environment from a login shell in
   the host, where §6.7 says once when the daemon starts.

## Hardening after review (WP M0-13)

Fixes of the independent review, each with a test (EC2, debug builds, default backend unless
said; runs listed in `docs/progress/wp/M0-13.report.md`):

1. **Interrupt off the loop.** Ctrl-C is written by a `pty-interrupt` thread (one waiting
   request; more are merged), so a terminal whose input is full no longer stops the loop. Test
   `an_interrupt_while_the_terminal_takes_no_input_does_not_stop_the_host`: on Linux the input
   fills (about 1 MiB queued), interrupt then kill, the session ends; with the old code the test
   times out (control run). Windows' console host keeps taking input; the test passes there
   too. An idle host now has one more thread (7 with an idle `bash`).
2. **An exited kernel's output ends.** After the exit the host hangs up the group (as before)
   and gives the output `EXIT_GRACE` (5 s, §6.7) of time in which it takes output; then it kills
   the containment and treats the PTY as closed. Time without credit does not count, so a host
   whose daemon is away never cuts output the kernel wrote before it exited. Test: `bash -i`
   with `sleep 60 &` and `exit` ends after about 5 s (old code: control run times out at 30 s).
3. **Screen timing on a monotonic clock** (`Engine::tick`, `next_deadline` take the host's
   monotonic time; timestamps stay wall-clock). Test: a wall clock an hour back or ahead
   neither holds a screen nor ends a DEC 2026 hold early.
4. **Stale registrations**: `discover` probes each endpoint and deletes a registration that
   answers `NotRunning` (a host binds before it registers). It connects, so a daemon calls it
   before connecting to its hosts.
5. **Channel check**: the engine knows its channel and refuses a `hello_ack` of another
   (`ProtocolError::WrongChannel`); unit and host tests.
6. **Unacknowledged messages held encoded**: the engine keeps and yields complete frames
   (`Frame`), written as they are; a resend is the same bytes. Linux arm64, host at its full
   budget (6,147 KiB unacknowledged, flooding kernel): **13,412–13,440 KiB RSS** (+8.9 MiB over
   the bare host's 4,500 KiB), against **34,760 KiB** (+30.3 MiB) for the code before
   (11a100b with the same test).
7. **Property test**: reconnects that stop at each handshake stage (hanging or closing), the
   kernel's exit and the PTY's end at random points, and stores that forget what lies beyond
   the point they resume from.
8. **`CONSOLE_REQUIRE_DETACHMENT`** turns the SKIP of the detachment, survival, and detached
   start-up tests into a failure. Proven on Windows inside cargo's job: the detachment test
   fails with the reason.
9. **Accept errors** pause 10 ms doubling to 1 s; **at exit** the writer writes the frames
   already queued, each whole (at most `LAST_FRAMES_WAIT`, 5 s), instead of being aborted.
   Unit test: 16 queued 64 KiB frames all arrive although the daemon reads only afterwards
   (with the old code it fails; control run). Limit on Windows: a named-pipe write stays in
   flight until the daemon reads it, so the last frame handed to the transport can still be
   lost if the host process exits before the daemon reads it (the OS cancels the write); an
   in-process host whose runtime is dropped then never closes its pipe. Closing that needs a
   graceful close in `console_platform::ipc` (wait for the write in flight).
10. Docs: stale references, environment order (design choice 7), "connected" metric name,
    macOS capture gap.

## Proposed decision

**Adopt D-04 as written: one session host process per kernel session**, owning the PTY,
containment, emulator, and kernel channel, with the engine in `console-session` and the daemon
side in `consoled::hosts`. Spec §6.3's in-process fallback is not needed.

Evidence (Windows with in-box ConPTY, Linux arm64; debug builds; libghostty-vt):

1. **Survival** (§6.8, §19.2): 20 hosts with flooding kernels survived the hard kill of their
   daemon on both platforms (Windows: its kill-on-close job closed; Linux: its process group hung
   up and killed). A new daemon found every host through the registry, resumed each from the dead
   daemon's store, and received every line once and in order; each kernel had blocked with its
   host holding at most 267 KiB, then kept running; screens resumed with a reset. Reconnect to
   `status` took under 1.5 ms per host.
2. **M-04**: Console's share of a typed character's round trip (input → PTY write, plus PTY read
   → screen update at the daemon side) is **p95 0.23–0.27 ms** (Linux) and **0.23–0.25 ms**
   (Windows), a quarter of the 1 ms budget, in debug builds; through the real host process end to
   end, including the terminal's own echo, p95 0.24–0.31 ms. Earlier evidence agrees (v1
   named-pipe echo hop p95 28–32 µs, salvage §8.4).
3. **Memory** (§10.3): an idle host is 4.6 MiB RSS (Linux) / 7.7 MiB working set (Windows)
   without a kernel and 7.0–7.1 / 9.0–9.1 MiB with an idle shell, not counting the shell and (on
   Windows) ConPTY's `conhost.exe`, which exist in either design. A host whose daemon is gone
   holds little (≤ 267 KiB here), far within the 8 MB unacknowledged-output budget.
4. **M-09**: an idle host used no CPU time, no CPU cycles (Windows), and no context switches
   (Linux) in 10 s: every thread blocks; there is no timer.
5. **Start-up**: a daemon is connected to a host (its `status` received) 4–32 ms (p50) after
   the host's spawn; the kernel runs 10–15 ms (Linux) or 170–190 ms (Windows, ConPTY's start)
   after `launch`. A daemon can start hosts in parallel.
6. **Detachment and version skew** pass (`host.rs`): a host started from a kill-on-close job or a
   killed process group keeps running; a newer daemon serving the previous major accepts a 1.0
   host, and a daemon without 1.0 is refused while the host keeps serving.

Not covered here, for the ADR's follow-ups: release builds; M-09's 10-minute window (10 s
measured); the pinned ConPTY (D-11; the EC2 image has only the in-box one); macOS (compiles
only); Full and Prompt levels and the key encoder (M1); a host starting its daemon (M1). Tests
of detached processes need `--direct-nextest` on Windows and must end their hosts on every path,
or a runner timeout leaves them running (finding 4).

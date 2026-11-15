# Host protocol (daemon ↔ session host)

Spec §6.3. Authoritative schema: `crates/console-protocol/proto/console/host/v1/host.proto`,
with the shared messages in `proto/console/common/v1/common.proto`. Rust side:
`console_protocol::host`. Contract version C-2.0, protocol version **1.0**.

It is a subset of the client protocol's messages (the shared `console.common.v1` package:
launch specs, input events, output lines, screen updates, kernel exits) plus credit-based
flow control in both directions. Same framing and frame limit (1 MiB) as the client protocol.

## Connection

1. The session host exposes one private endpoint (spec §6.3) and registers it in the runtime
   directory. The daemon connects: when it started the host, and again after a daemon restart
   or upgrade (spec §6.8, §10.4).
2. The host sends `hello` (client kind `host`); the daemon answers `hello_ack` (version,
   channel, daemon instance ID) or `error`. A daemon serves the current and the previous host
   protocol major, so a new daemon reconnects to old hosts.
3. The host sends `status` (`host::HostStatus`): its kernel session ID, whether the kernel was
   launched, the next reliable sequence number, the terminal size, **the run handed to the
   kernel and not yet finished** (started or not), and **the last input sequence number
   applied**. Then it opens its input window with `credit`.
4. The daemon sends `ack` (everything its store holds) and opens its output window with
   `credit`. A fresh host then gets `launch`.

## Messages

| Daemon → host | Purpose |
|---|---|
| `launch` | Start the kernel from a launch spec and size; names the one run of a Raw-level kernel, which counts as handed over |
| `submit_run` | Hand the next run's exact text to an idle kernel |
| `input` | An input event for the running run, with its per-session input sequence number; the host encodes it with the current modes (spec §5.5) and drops it if that run is no longer running or the number is not above the last applied |
| `resize` | The terminal size in effect |
| `interrupt` (run) / `terminate` / `kill` | Spec §6.7 |
| `watch_screen` | Start or stop sending a run's live screen |
| `credit`, `ack` | Flow control and durability |

| Host → daemon | Purpose |
|---|---|
| `kernel_hello` * | Kernel ready, at the level achieved (Full or Prompt; spec §4.2 fallback) |
| `run_started` * / `run_finished` * | Run boundaries from verified markers; final status, cwd, alternate-screen use |
| `output` * | Lines (segments) appended to a stream (a run, startup output, or a numbered burst of background output), with the first line's index |
| `kernel_exited` * / `spawn_failed` * | Spec §6.6 final states |
| `screen` | Live-screen updates while watched |
| `status`, `credit` | Connection state and flow control |

\* reliable (see below).

## Reliability

Reliable messages carry `seq` 1, 2, 3, … for the host's whole lifetime; all others carry 0.
The daemon acknowledges `through_seq` only once everything up to it is durable (lines are
acknowledged after they are flushed, spec §10.2), and **its store persists the acknowledged
`through_seq` atomically with the data it covers**. The host keeps every unacknowledged
reliable message within its budget (8 MB, spec §10.3; beyond it the host stops reading the
pseudoterminal and the program blocks). After a reconnect the daemon acknowledges what its
store holds and the host resends the rest in order; the daemon ignores duplicates and treats
a gap as a protocol error (`host::ReliableReceiver`). Line indexes make resent output
idempotent.

## Resume after a daemon restart

Daemon → host commands are not resent by the protocol. The rules that make a restarted daemon
safe:

- The daemon **commits a queued run to its store before it sends `submit_run`** for it, so a
  daemon crash never loses a run the kernel may execute.
- The daemon sends no `submit_run` before it has received every reliable message below
  `status.next_seq`, so it knows which runs started and finished meanwhile.
- `submit_run` for the run the host handed over last is **ignored**: a daemon may repeat it
  for the run it believes is in progress, and the run never executes twice (spec §3.6 "No
  hidden replay"). `submit_run` for another run while one is in progress is a **protocol
  error** (`host::HandedRun`).
- Input sequence numbers **continue from `status.last_input_seq`** (spec §4.6, one monotonic
  order per kernel session); the host ignores a number that is not above the last applied, so
  no event is typed twice (`host::InputSequence`).
- After a (re)connection the host sends **no `screen` until it receives `watch_screen`**
  (`host::ScreenWatch`).

## Program-controlled text

Working directories (the shell's, OSC 7) and titles (OSC 0/2) come from the programs in the
session and are untrusted; a POSIX directory name may even hold a newline. Before encoding a
reliable message or a screen update the host **drops a path that fails validation** (it becomes
unknown) and **sanitizes a title** (control characters removed, at most 1,024 characters,
`limits::sanitize_title`). `From<&HostEvent>` and `From<&ScreenUpdate>` do this, so the daemon
never has to refuse a reliable message, and a program cannot wedge its session.

## Flow control

Credit bounds data, never control, and is a **bounded window** per connection.

- **Counted:** `output` and `screen` against the window the daemon grants the host; `input`
  against the window the host grants the daemon. A message counts its encoded length (frame
  header excluded).
- **Exempt:** everything else — `launch`, `submit_run`, `resize`, `interrupt`, `terminate`,
  `kill`, `watch_screen`, `credit`, `ack`, `hello`, `hello_ack`, `error`, `status`, and the
  reliable run events. An interrupt or kill therefore reaches a program that reads no input.
- **Window.** The first `credit` on a connection opens the window, at least the frame limit
  (`host::MIN_WINDOW`, 1 MiB): the daemon opens 1 MB for output and screens (its §10.3 budget
  of unflushed output per kernel session, `DAEMON_UNFLUSHED_BUDGET`), the host 1 MiB for input
  (`HOST_INPUT_WINDOW`: the most unwritten input it holds). The host opens its window right
  after `status`, the daemon right after its `ack`.
- **Returns.** Every later `credit` returns exactly the bytes the receiver has consumed since,
  promptly and in any size. A grant that would raise the sender's credit above the window, or
  data beyond it, is a protocol error (`host::Credit`, `host::Window`).
- **Consumed** means, per kind (`host::Consumption`, `host_data_consumption`,
  `input_consumption`):
  - `output`: flushed to the store, or discarded as a duplicate resent after a reconnect;
  - `screen`: applied to the relay's screen state, on receipt;
  - `input`: written to the pseudoterminal, or dropped because its run is not running or its
    sequence number is not above the last applied.

  So screens and resent duplicates never wait for a flush, and never exhaust the window.
- **Bounded and live.** Outstanding credit never exceeds the window, so the receiver never
  holds more than its budget; and a blocked sender always gets its whole window back, which
  fits any frame, so it never stalls forever (property test
  `credit_stays_within_its_window_and_never_stalls`: random message sizes up to a frame,
  random consumption, reconnects).
- **Reconnect.** Credit starts at zero on every connection; a receiver opens a new window only
  once it holds nothing from an earlier connection.
- **Store failure.** A daemon whose store fails reports it and exits; it never keeps a host
  waiting for acknowledgements or credit it cannot give. A new daemon holds nothing and opens
  its window at once, and the host resends what was not acknowledged.
- A host without credit stops reading the pseudoterminal (output is never dropped) and keeps
  only the latest screen state; a daemon without credit holds its input. A reliable control
  message still waits for the reliable messages before it (their order matters), which wait
  only for credit the daemon returns as it flushes.

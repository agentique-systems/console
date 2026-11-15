# Host protocol (daemon ↔ session host)

Spec §6.3. Authoritative schema: `crates/console-protocol/proto/console/host/v1/host.proto`,
with the shared messages in `proto/console/common/v1/common.proto`. Rust side:
`console_protocol::host`. Contract version C-2.0, protocol version **1.0**.

It is a subset of the client protocol's messages (the shared `console.common.v1` package:
launch specs, input events, output lines, screen updates, kernel exits) plus credit-based
flow control in both directions. Same framing and frame limit as the client protocol.

## Connection

1. The session host exposes one private endpoint (spec §6.3) and registers it in the runtime
   directory. The daemon connects: when it started the host, and again after a daemon restart
   or upgrade (spec §6.8, §10.4).
2. The host sends `hello` (client kind `host`); the daemon answers `hello_ack` (version,
   channel, daemon instance ID) or `error`. A daemon serves the current and the previous host
   protocol major, so a new daemon reconnects to old hosts.
3. The host sends `status`: its kernel session ID, whether the kernel was launched, the next
   reliable sequence number, the terminal size.
4. The daemon sends `ack` (everything it has stored) and `credit`. A fresh host then gets
   `launch`.

## Messages

| Daemon → host | Purpose |
|---|---|
| `launch` | Start the kernel from a launch spec and size; names the one run of a Raw-level kernel |
| `submit_run` | Hand the next run's exact text to an idle kernel |
| `input` | An input event for the running run, with its per-session input sequence number; the host encodes it with the current modes (spec §5.5) and drops it if that run is no longer running |
| `resize` | The terminal size in effect |
| `interrupt` (run) / `terminate` / `kill` | Spec §6.7 |
| `watch_screen` | Start or stop sending a run's live screen |
| `credit`, `ack` | Flow control and durability |

| Host → daemon | Purpose |
|---|---|
| `kernel_hello` * | Kernel ready, at the level achieved (Full or Prompt; spec §4.2 fallback) |
| `run_started` * / `run_finished` * | Run boundaries from verified markers; final status, cwd, alternate-screen use |
| `output` * | Lines appended to a stream (a run, startup output, or a numbered burst of background output), with the first line's index |
| `kernel_exited` * / `spawn_failed` * | Spec §6.6 final states |
| `screen` | Live-screen updates while watched |
| `status`, `credit` | Connection state and flow control |

\* reliable (see below).

## Reliability and resume

Reliable messages carry `seq` 1, 2, 3, … for the host's whole lifetime; all others carry 0.
The daemon acknowledges `through_seq` only once everything up to it is durable (lines are
acknowledged after they are flushed, spec §10.2). The host keeps every unacknowledged reliable
message within its budget (8 MB, spec §10.3; beyond it the host stops reading the
pseudoterminal and the program blocks). After a reconnect the daemon acknowledges what its
store holds and the host resends the rest in order; the daemon ignores duplicates and treats
a gap as a protocol error (`host::ReliableReceiver`). Line indexes make resent output
idempotent. Lost daemon → host commands are not resent: the new daemon decides from the
host's replayed events.

## Flow control

Each side grants the other credit in bytes; grants add up (`host::Credit`). Every message
after the handshake counts its encoded length against the receiver's credit, except `hello`,
`hello_ack`, `error`, `status`, `credit`, and `ack`. A host without credit stops reading the
pseudoterminal (output is never dropped) and keeps only the latest screen state; a daemon
without credit holds its input. The daemon grants at most what it may hold unflushed per
kernel session (1 MB, spec §10.3).

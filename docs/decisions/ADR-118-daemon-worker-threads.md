# ADR-118: The daemon's tasks run on worker threads on Windows; the hub stays one locked owner

Status: Proposed 2026-11-24 (M3-19); the threads per platform decided by the lead (M3-19).
Spec: §1.5 M-04, M-08, M-09; §6.4, §6.5, §7.4, §10.2, §10.3; Scenario H
Code: `apps/consoled/src/lib.rs` (the runtime), `crates/console-platform/src/ipc/mod.rs`
(`SERVER_THREADS`), `apps/consoled/src/hosts/supervisor.rs` (a host
task), `apps/consoled/src/hosts/connection.rs` (`HostConnection::next`), `apps/consoled/src/hub.rs`
(the lock), `apps/consoled/src/executor.rs`, `apps/consoled/src/storage.rs`
Related: ADR-112 (write order), ADR-114 (credit on write, acknowledgements after durability)

## Context

Until now the daemon ran every task on one Tokio thread (`new_current_thread`): the accept
loop, two tasks per client connection, one task per session host, and the executor. The hub
(`Arc<Mutex<Hub>>`) is locked briefly by each of them and never across an `.await` (spec §6.4).

Under a flood that thread does, for every host message: read the frame, decode its protobuf
(`FrameReader::read_counted`), check and convert it to domain types (`Link::receive`,
`HostEvent::try_from`), take a place in the store's queue, and plan it under the hub's lock.
A 64 KiB `output` message takes about 0.24 ms to decode alone on the Windows reference builder
(M2-16: 271 MB/s). M3-07 made the host task yield after each message, so a keystroke waits for
one flood message per pass through the thread; it passes twice (the key in, its echo out). The
live cell's p95 during M-08's flood stayed at 4.6–5.5 times its idle p95 on Linux (10,000
messages of 4.8 KiB a second) and 1.8–2.8 times on Windows (M3-07). Under twenty floods a
client's fetch waited p50 220 ms (Linux) and 348 ms (Windows) behind the host messages
(Spike S). Spec §1.5 M-08 asks that other surfaces stay within M-03 × 2 during a flood.

Options:

1. **A decode thread per host connection** feeding the host task: frames are read and decoded
   there, the rest stays on the one thread. The `Link` (the protocol's state: received
   sequence, the output window, input credit, what is due to the host) is used by reading and
   writing alike, so it would be split across threads or its decoding duplicated; the
   conversion and the planning (a few to tens of microseconds per message, ten thousand
   messages a second) would still queue on the one thread in front of a keystroke.
2. **A multi-thread runtime with the hub kept as one locked owner.** Every task runs on the
   runtime's worker threads. A host task reads, decodes and converts its messages on whichever
   worker runs it, outside the hub's lock; the hub is locked only to plan and to queue (a store
   job, a client frame, a host request). A keystroke waits at most for one planning section,
   never for another session's decoding.
3. **The hub as an actor** fed by a channel. Every request and host event becomes a message;
   the hub's synchronous API, its tests, and every caller change. More change than the problem
   needs.

## Decision

1. **Option 2 on Windows; one thread elsewhere** (`console-platform` `ipc::SERVER_THREADS`,
   which `lib.rs` `RUNTIME_WORKERS` takes) *(tunable, per platform)*. On Windows the daemon runs on a multi-thread Tokio runtime with two worker
   threads: the accept loop runs on the main thread (`block_on`); connections, host tasks, the
   executor, and the short tasks they spawn run on the workers. On Linux and the other
   platforms it keeps one thread (a current-thread runtime, as before): there a second worker
   cost M-08 5-10 % and barely moved the live cell (Consequences). The rest of this decision
   holds on both: the code is the same, and nothing in it relies on a second thread. Work that blocks (store
   writes, `fsync`, profile detection, host start) stays off them as before (spec §6.4): the
   store thread, its flush thread, and `spawn_blocking`.
2. **With workers, a host task handles its host's messages back to back**, without the yield
   after each message that the one thread needs (M3-07): a client's request runs on the other
   worker, and the runtime's cooperative budget makes the task yield after a batch, so hosts are
   served in turn (spec §6.5: "round-robin per batch"). On one thread it still yields after each
   message, so that a keystroke waits for one flood message, not a budget of them.
3. **The hub stays one owner behind its mutex**, held only for synchronous work: never across
   an `.await` or I/O (spec §6.4). What a host message needs before the lock (its frame read,
   its protobuf decoded, its events converted and checked) happens in the host task, outside
   it. Planning stays inside: it is what orders the daemon's state.
4. **Every ordering guarantee is kept by structure, not by the thread:**
   - *Per kernel session, in order* (output lines, items, run boundaries; spec §7.4, §10.2):
     one host task serves one host connection and hands its messages to the hub one at a time,
     in the order they arrived; it plans the next only after the previous one is planned.
   - *The store's order is the plan's order* (ADR-112): a place in the store's queue is a
     capacity permit (`StoreHandle::reserve`); the job takes its place when it is sent, which
     happens under the hub's lock in the same section that planned it. So two sessions that
     reserved in one order and planned in the other are queued in the order they were planned.
   - *Acknowledgements after durability* (ADR-114): an `ack` is an effect of a commit, carried
     out by the one executor task in the order the store thread reports commits, and sent on
     the host task's one request channel (FIFO). Unchanged.
   - *Credit within the window*: each connection's `Link` counts its window; only its own host
     task touches it. Unchanged.
   - *Per client, in order*: stream frames are queued under the hub's lock; a client's outlet
     serializes every queueing (replies built off the hub included) under its own lock
     (`outlet.rs`). Unchanged.
5. **No section relies on running alone between two locks.** Code that locks the hub twice
   without an `.await` between could rely on nothing running in between on one thread; each
   such pair in the daemon reads a value that only the same task changes (a host's stored
   sequence), one whose later changes reach the task as requests (the clipboard verdict), or
   checks again under the second lock (the first run). An `.await` already let other tasks run
   in between on one thread, so nothing else changes.
6. **Idle cost (M-09).** Idle workers park on the runtime's driver or a condition variable with
   no timeout; the daemon's only idle timer stays the idle exit's (`server.rs`). Each worker
   is a thread with its stack, a few hundred KiB resident.

## Consequences

- Decoding scales with the sessions that print, up to the number of workers; the hub's lock
  is the serial part. A keystroke and a client fetch wait for at most one planning section
  (microseconds), not for another session's decoding.
- Measured (M-08, `docs/progress/bench.md` "M3-19"), and why the threads differ per platform:
  with four workers and the yield after
  each message, the Windows reference builder's daemon moved 52.6 and 53.7 MB/s, 0.78-0.81 of
  its host stage, below M-08's 55 (every message changed worker); with two workers back to
  back, 56.2-59.9 MB/s (median 57.7), and the live cell's flood p95 stayed within 1.3-1.8 times
  its idle p95 (M3-07: 1.8-2.8). On Linux the live cell's flood p95 fell from 0.58-0.72 ms to
  0.49-0.57 ms, still 3.9-4.5 times its idle 0.12-0.13 ms, while M-08 fell to a median of
  49.4 MB/s (target 50); the six Linux runs with workers have a median of 49.8 MB/s against
  54.9 for five runs on one thread (M3-07, M3-17), so Linux keeps one thread. The Linux runs on
  one thread at this decision's code are in `bench.md` "M3-19".
- A hand-off between threads costs, most on Windows: there the idle live cell takes 0.35-0.57
  ms on worker threads against 0.25-0.46 ms on the one thread (M3-07, M3-17, and 0.28 ms
  in the one-thread experiment of M3-19).
- Lock contention replaces queueing on one thread. The lock is not fair: a task that releases
  and takes it again may go first. Host tasks spend most of their time outside it (reading,
  decoding) and take it once per message; the runtime's budget makes a busy one yield after a
  batch, so none keeps the others from it.
- A panic in one task while holding the lock poisons it; `hub::lock` uses the state as it is,
  as before.
- The daemon's tests keep running the hub sans I/O; the integration tests (real daemon, real
  hosts) run on the platform's runtime, and a scenario floods four sessions at once, kills the
  daemon while all four are in flight (checked in the store at the kill), and checks that every
  session's lines are stored once each, in order (`integration-tests/tests/kernels.rs`). The
  worker path is exercised on Windows only, and there only outside a job that forbids
  breakaway (`remote run --direct-nextest`; inside `xtask ci` the scenario prints SKIP, as every
  scenario that starts a session host does): the daemon has no switch to choose its runtime, so
  on Linux the scenario runs the one-thread daemon.
- Tokio's `rt-multi-thread` feature for `consoled` (`Cargo.toml`).

# ADR-113: A flush grows past 256 KB while the previous acknowledgement is on its way

Status: Proposed 2026-11-20 (M2-06, review 1).
Spec: §6.3, §6.5, §10.2, §10.3, §1.5 M-08, Scenario H
Code: `apps/consoled/src/notebook/kernels.rs` (`OutputBook`, `Notebook::durable_carried_out`),
`apps/consoled/src/hub.rs` (`Hub::execute`), `apps/consoled/src/storage.rs` (store thread);
evidence `docs/progress/bench.md` "M-08: the output flood"

## Context

§10.2: "Output lines are appended to the run's current chunk as the session host delivers them,
and flushed every 1 s or 256 KB *(tunable)*, whichever comes first. The daemon acknowledges
lines to the host only after they are flushed." A flush is one store commit: a new chunk file
written, flushed, renamed, and flushed again, then the rows and the acknowledged sequence
committed with a WAL flush (§10.2, ADR-108). On the Windows reference builder that costs about
9.3 ms whatever the commit carries, plus about 10.9 ms per MiB (M2-06 run c159). With one
commit per 256 KB, a flood reaches about 20 MB/s and queues commits behind each other on the
store thread; 1 GB took 76 s (run 1, 13.2 MB/s end to end).

## Decision

A kernel session has at most one acknowledgement on its way at a time. Output that reaches the
flush size (256 KB of host messages) while the session's previous acknowledgement is still
queued behind its commit waits for it; when the hub carries that acknowledgement out
(`Notebook::durable_carried_out`), the flush is due at once and carries everything that waited
meanwhile. The 1 s flush is unchanged, and so is everything else that makes a commit (a run's
end, a new output cell, a reconnect).

## What stays bounded, and why durability holds

- **Memory.** What waits is bounded by the output credit the daemon grants the host: 1 MB of
  unflushed output per kernel session (§10.3, `DAEMON_UNFLUSHED_BUDGET`). A flush therefore
  carries at most that, and the store writer's own bound (`WRITER_BUDGET`, twice the credit in
  chunk-file bytes) and the largest chunk file the reader accepts (4 MiB) still hold. The host
  stops reading the pseudoterminal when its credit runs out (§6.5); its unacknowledged lines
  stay within its 8 MB (§10.3).
- **Durability.** Nothing is acknowledged earlier than before: every acknowledgement still
  follows the commit that holds its lines (`acked_seq` in the same transaction, ADR-108,
  ADR-112), and the host resends whatever was not acknowledged after a daemon crash (§10.4).
  Waiting longer before a flush only means more unacknowledged lines on the host, within its
  credit.
- **Latency of the last lines.** A flush waits for at most one queued commit of the same
  session; the 1 s flush still bounds how long a line stays unflushed when output stops.
- **Other sessions.** Each session's flushes wait only for its own acknowledgements; nothing of
  one session's flood holds another's commits or input back (input ordering: `consoled` hub,
  `Core::host_order`, the same round).

## Consequences

- Under a flood the commits alternate around half the credit window instead of 256 KB: the
  flood went from 13.2 to 29–30 MB/s end to end (runs f629, c159), the store stage at 256 KB
  commits staying at 22 MB/s.
- §10.2's "256 KB" reads as the size at which a flush is due, not the size of every flush: the
  spec text should say so ("or more, while the session's previous flush is still being
  written").
- M-08's 50 MB/s is not reached by this alone; the levers left (M2-11) are a cheaper commit
  (fewer file flushes per commit, overlapping chunk flushes with the row commit) and returning
  credit before the commit while acknowledging after it (the host keeps unacknowledged lines
  within its 8 MB).

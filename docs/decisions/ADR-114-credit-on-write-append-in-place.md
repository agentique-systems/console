# ADR-114: Output credit returns when lines are written; chunk files grow by appending

Status: Proposed 2026-11-20 (M2-11). Built and checked (clippy); tests and the M-08 measurement
are pending on EC2.
Spec: §1.5 M-08, §6.3, §6.5, §10.1, §10.2, §10.3, §10.4, §15.1
Code: `crates/console-store/src/output/` (`mod.rs` writer and publish, `chunk.rs` format,
`cache.rs`, `crc.rs`), `crates/console-store/src/store.rs` (`Store::write_output`),
`apps/consoled/src/storage.rs` (`Step::Write`), `apps/consoled/src/notebook/kernels.rs`
(`OutputBook`, `Notebook::write_out`), `apps/consoled/src/notebook/mod.rs`
(`HostRequest::Credit`), `apps/consoled/src/hosts/supervisor.rs`; `docs/protocols/host.md`
"Flow control"; evidence `docs/progress/bench.md` "M-08: the output flood"

## Context

M-08 asks for 1 GB of plain text in one cell at 50 MB/s or more. M2-06 reached 29–30 MB/s end
to end; the session host alone moves 47–48 MB/s. On the Windows reference builder a store
commit cost about 9.3 ms whatever it carried plus 10.9 ms per MiB: a new chunk file written to
`output/tmp/`, flushed, renamed, flushed again, then the rows and the WAL flush (ADR-108). The
daemon returned output credit only after that commit, so the host could run at most one credit
window (1 MB) ahead of the last commit: stop and wait, commits averaging half the window
(ADR-113), a ceiling of about 35 MB/s.

Two things set that ceiling: credit tied to the acknowledgement, and a fixed cost of two file
flushes and a rename per commit because every commit wrote a new file (or rewrote the open
one).

## Decision

1. **Credit is separate from the acknowledgement.** For `output`, *consumed* means its lines
   are written to their chunk files and out of the daemon's memory (or the message was a
   duplicate). The daemon writes a session's lines every flush size (256 KB) of host messages
   and before every flush (`Step::Write`, `Store::write_output`: unflushed, unrecorded) and
   returns their credit once that is done (`HostRequest::Credit`). It acknowledges them, as
   before, only after the commit that makes them durable, with `acked_seq` in the same
   transaction. The window (1 MB, `DAEMON_UNFLUSHED_BUDGET`) now bounds the lines in the
   daemon's memory, which is what §10.3 budgets; lines written and not yet committed are in
   their chunk file, and the host keeps their messages unacknowledged within its 8 MB and
   resends them after a crash. ADR-113's rule (at most one acknowledgement on its way per
   session) is unchanged; a flush now carries everything written since the commit before.
2. **Chunk files grow by appending (format version 2).** A header, then frames: line count,
   records length, offsets, records, and a CRC-32 chained to the frame before (the header's
   CRC seeds the chain). A row records a prefix of whole frames; bytes inside a recorded
   prefix are never written again. A write appends a frame to the writer's open chunk while
   that chunk is smaller than `OPEN_CHUNK_BYTES` (2 MiB, *tunable*) and the frame fits the
   reader's 4 MiB limit; otherwise it starts a new chunk under a temporary name. A commit
   flushes the frames appended in place (one data flush per chunk touched) and publishes a new
   chunk atomically as before (flush, rename, flush the rename): a new file only at rollover.
   A writer never appends to a chunk of an earlier writer: after a restart the stream goes on
   in a new chunk.
3. **Lines written to a chunk that retention or a clear removed before they were recorded** are
   read back through the handle the writer still holds and recorded in a new chunk at the next
   publish: never lost, never served from a removed file.
4. **Readers extend.** A cached chunk that its row has since grown is extended by the frames
   appended since (the chain continues), so following a growing stream reads each byte once.
5. Version 1 chunk files (written whole, rewritten in place by earlier builds) stay readable,
   whole. The CRC computes eight bytes per step (slicing-by-8), since every byte of output is
   checksummed on write and on read.

## Why durability holds

- **Nothing is acknowledged before it is durable.** Credit is no acknowledgement: the host
  drops a message only on `ack`, which still follows the commit that holds its lines.
  `acked_seq` is written in that commit (ADR-108, ADR-112, ADR-113).
- **Every row describes a flushed prefix of its file.** Frames are flushed (appended ones with
  one data flush, a new chunk through `publish_atomic`) before the row that records them is
  committed, and nothing inside a recorded prefix is written again. A crash after a write or
  an append leaves frames after the recorded prefix, which are never read; a crash after the
  publish of a new chunk leaves an orphan, which `Store::open` removes; a new chunk only
  written is a temporary file, which `Store::open` removes. A row without its file is never
  produced.
- **Tests** (pending on EC2): the write path's property test with writes that are never
  committed, a failpoint after an in-place append, rolled-back publishes, removals of the chunk
  a writer appends to, and crashes anywhere (`output/tests.rs`); the kill test, which kills a
  real writer process twenty times while it writes ahead of commits and appends in place, and
  checks after every kill that each row records whole frames of its file and that the
  acknowledged sequence equals the lines stored (`tests/kill.rs`); the store thread's write
  step; the notebook's credit and acknowledgement order.

## What stays bounded

- **Daemon memory:** the credit window (1 MB) of lines not yet written; `WRITER_BUDGET` is the
  backstop. A writer holds open handles only of the chunk files it may still append to or read
  back.
- **A commit's work:** everything written since the commit before, at most the host's 8 MB of
  unacknowledged output, so at most a few chunk files to flush.
- **Disk not counted by the budgets:** frames after a recorded prefix (after a crash) are at
  most the rest of one 4 MiB chunk per stream, and go with their chunk when retention removes
  it.
- **Reads:** a chunk is up to 4 MiB (it was up to about 1.1 MiB): reading one line of distant
  history loads up to 4 MiB into the 64 MB cache (Spike S measures fetch latency, M3).

## Deviations from the spec text (proposed wording)

- §10.2, second bullet, now: "A chunk file is published atomically ... **before** the metadata
  row that references it is committed." Proposed: "A new chunk file is published atomically
  (...) **before** the metadata row that references it is committed. A chunk grows by appending
  frames; appended frames are flushed before the row that records them is committed, and a row
  records only a flushed prefix of whole frames."
- §10.2, first bullet: "the host keeps unacknowledged lines within its credit (§6.8)" →
  "within its 8 MB (§10.3); their output credit returns once they are written to their chunk
  file, before they are flushed."
- §10.3, daemon per kernel session: "Tail of the current run's lines not yet flushed, up to
  1 MB" → "not yet written to their chunk file".
- `docs/protocols/host.md` "Flow control" is amended accordingly (what *consumed* means for
  `output`). No message changes; a host of any version is served unchanged. The doc comment of
  `console_protocol::host::Consumption::WhenFlushed` (contract C-2.2) still says "flushed": a
  wording change is requested in the M2-11 report.

## Consequences

- Under a flood the host runs a window ahead of the last *write*, not of the last commit;
  commits carry whatever was written while the one before was flushed, and cost one data flush
  per chunk touched plus the WAL flush, with a publish (two flushes and a rename) once per new
  chunk (about every 2 MiB).
- Measured effect: pending (`cargo xtask bench --os windows --metric M-08`, three runs for the
  spread). If 50 MB/s is still not reached, the next levers are an I/O thread that overlaps
  the flushes with the next writes, and the session host's own 47–48 MB/s (parser follow, row
  conversion; M2-11 step 4).

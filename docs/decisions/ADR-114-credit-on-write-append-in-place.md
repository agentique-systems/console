# ADR-114: Output credit returns when lines are written; chunk files grow by appending

Status: Proposed 2026-11-20 (M2-11; review 1 APPROVE_WITH_FOLLOWUPS, round 1 applied); decision
7 added 2026-11-21 (M2-14), with the measurements below ("Measured"); credit per written
message added 2026-11-23 (M3-07, "Addendum" at the end). The spec text changes below wait for
the human's approval (STATUS question 6).
Spec: §1.5 M-08, §6.3, §6.5, §10.1, §10.2, §10.3, §10.4, §15.1
Code: `crates/console-store/src/output/` (`mod.rs` writer, publish, and `truncate_tails`,
`chunk.rs` format, `cache.rs`, `crc.rs`), `crates/console-store/src/store.rs`
(`Store::write_output`, `Store::prepare_publish`, recovery), `crates/console-store/src/txn.rs`
(`Txn::record`), `apps/consoled/src/storage.rs` (`Step::Write`, the flush thread),
`apps/consoled/src/notebook/kernels.rs` (`OutputBook`, `Notebook::write_out`),
`apps/consoled/src/notebook/mod.rs` (`HostRequest::Credit`), `apps/consoled/src/hosts/supervisor.rs`;
`docs/protocols/host.md` "Flow control"; evidence `docs/progress/bench.md` "M-08: the output
flood"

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
   returns their credit once that is done (`HostRequest::Credit`); a commit that publishes
   lines not written yet (a new output cell, a run event) returns their credit with its
   acknowledgement, so credit returns at the latest with the flush. The acknowledgement is
   unchanged: only after the commit that makes the lines durable, with `acked_seq` in the same
   transaction. The window (1 MB, `DAEMON_UNFLUSHED_BUDGET`) bounds the lines in the daemon's
   memory, which is what §10.3 budgets; lines written and not yet committed are in their chunk
   file, and the host keeps their messages unacknowledged within its 8 MB and resends them
   after a crash. ADR-113's rule (at most one acknowledgement on its way per session) is
   unchanged.
2. **Chunk files grow by appending (format version 2).** A header, then frames: line count,
   records length, offsets, records, and a CRC-32 chained to the frame before (the header's
   CRC seeds the chain). A row records a prefix of whole frames; bytes inside a recorded
   prefix are never written again, and bytes after it are never read or counted. A write
   appends a frame to the writer's open chunk while that chunk is smaller than
   `OPEN_CHUNK_BYTES` (2 MiB, *tunable*) and the frame fits the reader's 4 MiB limit;
   otherwise it starts a new chunk under a temporary name. A commit flushes the frames
   appended in place (one data flush per chunk touched) and publishes a new chunk atomically
   as before (flush, rename, flush the rename): a new file only at rollover. The publish
   refuses to write a row for a chunk that is not under its final name with every written
   byte flushed (`ChunkFile::check_durable`). A chunk that cannot be opened again after its
   publish (a scanner holding it past every retry) is closed, not a failure: it is durable,
   and the next write starts a new chunk (§10.2: a scanner cannot fail a publish).
3. **A writer never appends to a chunk an earlier writer left**: after a restart the stream
   goes on in a new chunk, and `Store::open` cuts the last chunk of every unsealed stream back
   to what its row records (`truncate_tails`; version 2 only), so lines written after the last
   commit of a process do not stay on disk uncounted.
4. **Lines written to a chunk that retention or a clear removed before they were recorded**
   are read back through the handle the writer still holds and recorded in a new chunk at the
   next publish: never lost, never served from a removed file.
5. **Readers extend.** A cached chunk that its row has since grown is extended by the frames
   appended since (the chain continues), so following a growing stream reads each byte once.
6. Version 1 chunk files (written whole, rewritten in place by earlier builds) stay readable,
   whole, and are never cut. The CRC computes eight bytes per step (slicing-by-8), since every
   byte of output is checksummed on write and on read.
7. **Chunk files are flushed on a thread of their own (M2-14).** A publish has three steps:
   `Store::prepare_publish` (store thread: the lines in memory written, chunks started since
   the last commit published atomically, as before) returns a `Publication` of exactly what
   is written at that moment; `Publication::make_durable` flushes the frames appended in place
   through a handle of its own of each chunk file (the file opened again: on Windows a
   duplicated handle shares the writer's file object, whose writes would wait for the flush),
   on the daemon's flush thread (`consoled::storage`); `Txn::record` (store thread) checks that every byte a row will record
   is durable, writes the rows, and the commit adds the acknowledged sequence number as before
   (`Txn::publish` does the three at once). While a commit waits for its flush, the store
   thread runs the steps after it that need only the writers' memory and their file handles:
   `Step::Write`, `Step::Append` to a writer it has and that commit keeps open, and effects that
   only return output credit, each only where nothing it would overtake depends on it (no lines
   and no commit wait before an append, no lines before a write, no lines and no write before
   a credit: credit returns the lines before it, so they must be written when it goes). Every
   other step (a commit, a read, a reply, an acknowledgement) waits, in order. A publication carries the writer's
   generation; one that is not the writer's last is refused. Lines written after a
   publication was prepared stay the writer's, unrecorded, for its next publication.

## Why durability holds

- **Nothing is acknowledged before it is durable.** Credit is no acknowledgement: the host
  drops a message only on `ack`, which still follows the commit that holds its lines.
  `acked_seq` is written in that commit (ADR-108, ADR-112, ADR-113).
- **Every row describes a flushed prefix of its file.** Frames are flushed (appended ones with
  one data flush, a new chunk through `publish_atomic`) before the row that records them is
  committed, checked in code before every row, and nothing inside a recorded prefix is written
  again. With the flush thread (decision 7) a row records the extent prepared, never more: a
  flush covers every byte written before it started, and `Txn::record` takes only a
  `DurablePublication`, which only `make_durable` makes, and checks each extent against the
  flushed length the flush reported. Frames written while the flush runs lie after the
  recorded prefix, as after any write. A row also needs the row its chunk had when the
  publication was prepared: one removed meanwhile is refused (`StaleWriter`), never brought
  back. The kill tests cannot catch a row recorded before its flush: a killed process's
  written bytes stay in the operating system's cache and reach the file anyway, and only a
  power loss would lose them. The guard against that is the types and the check above:
  `Txn::record` takes only a `DurablePublication`, which only `make_durable` makes, and
  `check_durable` compares each extent with the flushed length before its row. A crash after a write or an append leaves frames after the recorded prefix, which are
  never read and which the next open cuts off; a crash after the rename of a new chunk leaves
  an orphan, which `Store::open` removes; a new chunk only written (also one a reclaim
  started) is a temporary file, which `Store::open` removes. A row without its file is never
  produced.
- **Tests** (pending on EC2): the write path's property test with writes that are never
  committed, failpoints after an in-place append, after a rename, for a failed reopen, and
  inside a reclaim, rolled-back publishes, removals of the chunk a writer appends to, and
  crashes anywhere (`output/tests.rs`); the refusal of a row for bytes that are not durable;
  the kill test, which kills a real writer process twenty times while it writes ahead of
  commits, appends in place, and (with 4 KiB open chunks) rolls over and renames, and checks
  after every kill that each row records whole frames of its file and that the acknowledged
  sequence equals the lines stored (`tests/kill.rs`); the store thread's write step; the
  notebook's credit and acknowledgement order. For decision 7: publications prepared, then
  written past, flushed on another thread, and recorded, among the property test's operations
  with every failpoint; a publication that is not the writer's last refused; the store thread
  with its flush held (`consoled::storage` tests: a write and its credit go ahead, a read and
  the acknowledgement wait, the commit holds only the lines prepared; a write and its credit
  wait behind lines that wait, so credit comes only once the writer holds no line; lines that
  wait behind a commit that waits are not part of it; a failed flush fails the store); a
  publication whose chunk was removed after it was prepared refused; and a kill test of the daemon's store thread itself, killed sixteen times while
  writes and credit go ahead of a commit being flushed (8 KiB chunks, a 64 KB budget, so kills
  land in rollovers and pruning too), which checks after every kill that the store opens, no
  row lacks its chunk, every kept line reads back exactly, and the acknowledged sequence number
  the child last saw carried out is stored with exactly the lines it covered.

## What stays bounded

- **Daemon memory:** the credit window (1 MB) of lines not yet written; `WRITER_BUDGET` is the
  backstop. A writer holds open handles only of the chunk files it may still append to or read
  back. Reading back the lines written to a removed open chunk takes at most that chunk's
  unrecorded part, under 4 MiB.
- **Written, not committed:** at most the host's 8 MB of unacknowledged output per session
  (beyond it the host stops reading), so a commit flushes at most a few chunk files.
- **While a commit is flushed:** one commit at a time is in flight; the steps that wait for it
  are at most `MAX_PARKED` (256), beyond which the store thread takes no further job and the
  queue holds callers back as before; lines among them return no credit, so the window bounds
  them too. The flush thread holds a handle of each chunk file of that one commit.
- **The write-ahead log:** checkpointed while the daemon is idle, as a step of its own, once it
  holds 32 frames; while a session prints, SQLite checkpoints it inside the commit that takes
  it to 256 frames (`wal_autocheckpoint`, 1,000 before round 1 of the review), so the first
  idle checkpoint after the output stops copies fewer than 256 frames and one commit's. A
  checkpoint that fails is reported and tried again after the next job; it never stops the
  daemon.
- **Disk not counted by the budgets:** none after an open. Until then, frames after a recorded
  prefix (a crash or a stop after a write) are at most the rest of one 4 MiB chunk per stream.
- **Reads:** a chunk is up to 4 MiB (it was up to about 1.1 MiB): reading one line of distant
  history loads up to 4 MiB into the 64 MB cache, which counts the bytes it holds by their
  allocation (Spike S measures fetch latency, M3).

## Expected gain, honestly

There is one store thread, and its jobs run in order: a `Step::Write` queued behind a commit
waits for that commit's flushes. So under a flood the host still runs about one window ahead of
the store thread's progress, and a commit still carries about what arrived while the one before
was flushed. What changes is the cost per commit: one data flush and the WAL flush instead of
two flushes, a rename, and a whole new file, with a new file only every 2 MiB; and lines are
encoded and written once instead of rewritten with the open chunk. That should lift the store
stage well above its 22 MB/s at 256 KB commits and the end-to-end flood above 30 MB/s; whether
it reaches 50 MB/s is unknown until measured, and the session host alone runs at 47–48 MB/s, so
50 MB/s end to end also needs the host side. The likely next lever after the measurement is an
I/O thread that flushes while the store thread keeps writing (M2-11 step 3), so that writes,
and with them credit, no longer wait behind a commit.

## Measured (M2-14; `docs/progress/bench.md`, "M2-14")

Windows reference builder (c7i.2xlarge, exclusive, `bench` profile). With decision 7 the
store's work for the flood through the store thread moves 80–84 MB/s (commits of about 2.2 MB,
the flush thread flushing while writes and credit go on); called in order on one thread it
moves 21–24 MB/s at 256 KB commits and 51–53 MB/s at 1 MiB ones. The store is no longer what
limits M-08. The session host is: 45–48 MB/s through the host stage, of which its own work on
one thread (emulator, logical lines, wire encoding) would allow 74–78 MB/s. End to end the flood
reached 33.2 MB/s on a volume that was not slow (quarters 39.9, 32.6, 24.7, 40.9; the third is
where retention starts removing chunk files), and 45.1 and 43.5 MB/s in the last quarters of a
run whose volume recovered during the flood (the host stage alone: 48.9). On new builders whose
volume was still restored
lazily from its image, chunk-file flushes of 1 MB took 150–900 ms and the flood fell to 4 MB/s,
whatever the code did: M-08 needs a reference builder whose volume is not restored lazily.

After review 1: a write through the writer's handle while 4 MiB of the file were flushed
through a duplicate of that handle took as long as the flush (p50 9.6 ms; on Windows the
duplicate shares the file object), and 0.06 ms with the file opened again, which the flush now
uses. With `wal_autocheckpoint` at 256 the first idle checkpoint after the store stage copied
181 frames in 13.4 ms (with 1,000: 732–993 frames, 99–545 ms), and the stage's commits cost the
same. End to end 34.8 MB/s (run 20261121-140121-551a), still limited by the session host.

## Deviations from the spec text (proposed wording; the text changes after approval)

- §10.2, second bullet, now: "A chunk file is published atomically ... **before** the metadata
  row that references it is committed." Proposed: "A new chunk file is published atomically
  (...) **before** the metadata row that references it is committed. A chunk grows by appending
  frames; appended frames are flushed before the row that records them is committed, and a row
  records only a flushed prefix of whole frames. Bytes after a row's recorded part are never
  read or counted, and a writer never appends to a chunk an earlier writer left."
- §10.2, first bullet: "the host keeps unacknowledged lines within its credit (§6.8)" →
  "within its 8 MB (§10.3); their output credit returns once they are written to their chunk
  file, at the latest with the flush."
- §10.3, daemon per kernel session: "Tail of the current run's lines not yet flushed, up to
  1 MB" → "not yet written to their chunk file".
- `docs/protocols/host.md` "Flow control" is amended accordingly (what *consumed* means for
  `output`). No message changes; a host of any version is served unchanged. The doc comment of
  `console_protocol::host::Consumption::WhenFlushed` (contract C-2.2) now says "written to
  their chunk files (not necessarily durable, ADR-114)": a doc change only, signed off by the
  lead, with no wire change.

## Addendum (M3-07, 2026-11-23): credit per written message

Status: Accepted 2026-11-23 (lead, after M3-07's review: durability, credit and ordering checked). Code: `apps/consoled/src/notebook/kernels.rs`
(`WRITE_BYTES`, `Notebook::host_event`); evidence `docs/progress/bench.md`, "M3-07".

**What changed.** The daemon writes a kernel session's lines to their chunk files, and returns
their output credit, once the `output` messages whose lines are still in its memory add up to
`WRITE_BYTES` (32 KiB, half a full message, `STREAM_TARGET_LEN`), instead of the flush size
(256 KB). So every full message of a flood is written and its credit returned as it arrives,
and the host gets its window back in steps of one message instead of a quarter of the window.
Short interactive output still stays in memory until its flush (spec §10.2: 1 s or 256 KB) and
is written once. Decision 1's "every flush size (256 KB) of host messages" now reads "every
`WRITE_BYTES` of host messages"; nothing else of the decision changes.

**Why it is still correct.**

- *Credit still means written.* The credit effect follows the `Step::Write` in the same plan,
  as before; the store thread's rules for what runs while a commit is flushed (decision 7) are
  unchanged: a credit-only effect never overtakes a line or a write before it.
- *The window is unchanged:* 1 MB (`DAEMON_UNFLUSHED_BUDGET`), and with it the bound on lines
  in the daemon's memory (spec §10.3). Writing sooner only shortens the time lines stay there.
- *Acknowledgement is unchanged:* after the commit that makes the lines durable, with
  `acked_seq` in the same transaction.
- *Chunk files:* a write appends one frame, so a chunk holds frames of 32–64 KiB instead of
  256 KB: a frame's header and CRC per frame more, nothing else. Decisions 2–5 (append in place,
  recorded prefixes, cut tails, extending readers) hold for any frame size; the kill tests and
  the write path's property test already write frames of every size.
- *Tests:* `consoled::storage::tests::credit_and_acknowledgements_hold_under_random_timings`
  drives the notebook's plans for a Raw session through the store thread, with random message
  sizes, random completion of the flush thread, random delivery of what the store thread
  reported, and time passing: credit never comes back for more than was spent (the host's credit
  never exceeds the window), never for lines still in the daemon's memory, and no
  acknowledgement is reported before the commit that stores its sequence number and lines.

**The text of `docs/protocols/host.md` "Flow control"** that says the daemon writes the lines of
every 256 KB changes accordingly (requested in the M3-07 report; no message changes).

**Measured.** See `docs/progress/bench.md`, "M3-07".

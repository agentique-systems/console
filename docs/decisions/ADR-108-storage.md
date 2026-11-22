# ADR-108: SQLite (WAL) for metadata; append-only chunk files for output; content-addressed assets

Status: Recorded 2026-11-18 (D-08, spec §19.1), from the store skeleton (M0-08, merged 2fb8f55,
2026-11-16). A dedicated Linux run of the store is **pending** (the records disagree, see
Validation); Spike S (scale) runs in M3.
Spec: §2.2, §3.6, §10.1–§10.5, §13.4, §15.1 (storage tests), §19.2 Spike S
Evidence: `docs/progress/wp/M0-08.report.md`; `docs/progress/STATUS.md` (M0-08 row)

## Context

Metadata is small, relational and transactional; output is large, append-only and immutable
(ADR-106). The daemon is the only writer (§2.2) and must survive being killed at any instant
without a metadata row pointing to a missing chunk (§10.2).

## Options

1. **Everything in SQLite** (rejected in §19.1): large append-only blobs in a database that also
   holds revisioned metadata.
2. **Everything in files** (rejected in §19.1): no transactions or constraints for metadata.
3. **SQLite (WAL) for metadata, append-only chunk files with a line index for output,
   content-addressed files for assets (chosen).** Search index: rebuildable files, may be deleted
   at any time (§10.1).

## Decision

As built in `console-store` (schema v1, contract C-2.0 wire-form bodies):

- **Schema:** workspaces, views, layouts, panes, surfaces, documents, cells, runs, kernel session
  records, profiles, `output_chunks`, and `blobs`, with constraints and triggers that enforce
  invariants in the database (for example, a chunk row never shrinks). `Txn` operations run in
  savepoints, so a failed `publish` leaves its writer unchanged and may be retried with the same
  writer.
- **Chunk file format:** magic `CNSLOUT\x01`; first line (u64); N lines (u32); R (u32); N
  record-end offsets (u32); N `common.v1.Line` records; CRC-32.
- **Line index:** `output_chunks(stream, seq, first_line, lines)`, then the offset table in the
  chunk. Line indexes count 16 KiB segments (ADR-106).
- **Size decisions count chunk-file bytes**, not text bytes, so that blank lines also close
  chunks (found in review: blank lines grew one chunk without bound until unreadable).
- **Publish before reference:** a chunk file is written to a temporary file, flushed, renamed,
  and only then is the metadata row that references it committed (§10.2). On Windows
  (`console-platform` `publish_atomic`), one handle of the temporary file is flushed, renamed
  through `SetFileInformationByHandle` (`FileRenameInfoEx`, replace with POSIX semantics,
  falling back to `FileRenameInfo`), and flushed again, with no reopen after the rename.
  **This differs from the spec text** (§10.2 names `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING |
  MOVEFILE_WRITE_THROUGH` after `FlushFileBuffers`); the reason recorded is that, per Microsoft,
  replaced files' existing handles "continue to be valid", which lets a reader keep its handle
  through a publish.
- **Writer budget:** `WRITER_BUDGET` is twice the host output window in chunk-file bytes (tested
  bound), within §10.3's 1 MB of unflushed output per kernel session on the daemon side.
- **The store persists the acknowledged `through_seq` atomically with the data it covers**
  (`docs/protocols/host.md`), and a queued run before `submit_run`.

## Consequences

- Rules for the daemon (M0-08 review; STATUS "Facts for every brief"): publish a run's pending
  lines before the delta that finishes it; publish every writer of a kernel session before
  `set_acked_seq`; commit a queued run before `submit_run`; keep one `PasteOrder` per kernel
  session; one writer per stream.
- Contract request open: `KernelSession::restore(record, queued runs)` (C-2.1 candidate).
- Known limits: search index, pruning and retention budgets (§10.3) are not built; a parsed-chunk
  cache (§10.3) is a follow-up. Content-addressed assets: the `blobs` table exists, but no
  asset path has been exercised in M0.
- `libsqlite3-sys` compiles C, which prevents `console-store` from being checked for
  `aarch64-apple-darwin` on the Linux builder (`cc: error: unrecognized command-line option
  '-mmacosx-version-min=11.0'`, run `20261117-230142-3786`, 2026-11-17; and `failed to find tool
  "x86_64-linux-gnu-gcc"` / `"cc"` from Windows).

## Validation

Windows only so far (the Windows PC, debug builds; M0-08 report and STATUS):

- `console-store` 119 tests, `console-platform` 317, `console-mux` 191 (then, the latter since
  deleted): all pass; fmt and clippy `-D warnings` clean. New test: a reader without write
  sharing holds the destination through a publish.
- **Kill test (§15.1 "kill during writes"): 80 kills, clean** (STATUS). Schema constraints and
  chunk-row trigger: tested.
- **Write speed:** 100,000 lines written in 218 ms (the report) or 219 ms (STATUS), debug build;
  1,000-line reads 627 ms (as reported; the report does not say how many reads).
- Review: CHANGES_REQUIRED (blank lines grew one chunk without bound; a failed op could still
  commit) → fixed → APPROVE_WITH_FOLLOWUPS → round 2 (Windows publish through one handle).

**Linux (records disagree).** The M0-08 report and STATUS's M0-08 row say the Linux run is
pending. STATUS's "Gates on main" table says the first Linux arm64 run (commit `8cb2672`,
2026-11-16, listed as "after M0-02, M0-03, M0-08") found `console-store` clean, with no test
count. Treat Linux as **not separately verified** until a run names `console-store` and its
counts; `console-store` for `x86_64-unknown-linux-gnu` passes `check` (Spike H, run
`20261117-230800-7255`).

**Pending:** Spike S (10,000 cells, 1,000,000 lines in one surface; 20 surfaces of 100 MB; pruning
under budget; fetch latency for distant history; §19.2); migration tests from released schemas
(none released yet); quota pruning; the 4 GB total budget.

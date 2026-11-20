//! Output streams through the public API (spec §7.4 kind 2, §10.1, §10.2): lines round-trip
//! exactly by range across chunk boundaries and a reopen, only a running run takes lines, and
//! the acknowledged sequence commits with the lines it covers.

mod common;

use anyhow::Result;
use common::{
    assert_chunk_files_match_rows, chunk_file, line, notebook, publish_lines, record, start_run,
};
use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use console_store::output::{FLUSH_BYTES, MAX_CHUNK_FILE_BYTES, WRITER_BUDGET};
use console_store::{Store, StoreError};

#[test]
fn lines_round_trip_by_range_across_chunk_boundaries_and_a_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "cargo test");
    let source = OutputSource::Run(run);
    // One writer: publishes append to its open chunk until it reaches 2 MiB (about 15,000 of
    // these lines take 1.5 MB), then a new chunk starts.
    let mut writer = store.output_writer(source)?;
    let mut end = 0;
    for count in [1, 2, 40, 15_000, 3, 15_000, 7, 7, 15_000, 15_000, 900] {
        let lines: Vec<LogicalLine> = (end..end + count).map(|i| line(5, i)).collect();
        writer.append(end, &lines)?;
        let mut txn = store.begin()?;
        let size = txn.publish(&mut writer)?;
        let grown = nb.document.grow_output(source, size)?;
        txn.apply_delta(&grown)?;
        txn.commit()?;
        end += count;
        assert_eq!(size.lines, end);
    }
    // A writer created later continues the stream in a new chunk.
    let size = publish_lines(&mut store, &mut nb, source, 5, end..end + 11);
    end += 11;
    assert_eq!(size.lines, end);
    drop(store);
    assert_chunk_files_match_rows(&root);
    assert!(chunk_file(&root, source, 3).is_file(), "several chunks were written");
    assert!(!chunk_file(&root, source, 4).exists(), "publishes shared chunks");

    let store = Store::open(&root)?;
    assert_eq!(store.output_size(source)?, nb.document.run(run).unwrap().output);
    let all: Vec<LogicalLine> = (0..end).map(|i| line(5, i)).collect();
    let read = store.read_lines(source, 0..u64::MAX)?;
    assert_eq!((read.first, read.lines.len() as u64), (0, end));
    assert!(read.lines == all, "every line reads back exactly");
    for start in (0..end).step_by(997) {
        for len in [1, 2, 63, 1_000] {
            let got = store.read_lines(source, start..start + len)?;
            let stop = (start + len).min(end);
            assert_eq!(got.first, start);
            assert!(got.lines[..] == all[start as usize..stop as usize], "{start}+{len}");
        }
    }
    let beyond = store.read_lines(source, end + 10..end + 20)?;
    assert_eq!((beyond.first, beyond.lines.len()), (end, 0));
    assert_eq!(store.document(nb.surface.document)?, nb.document);
    Ok(())
}

/// `yes ''`: an empty line has no record byte but takes an offset entry, and every size
/// decision counts it, so chunks close and no chunk file outgrows what the reader accepts.
#[test]
fn two_million_blank_lines_keep_every_chunk_within_the_limit_and_read_back() -> Result<()> {
    const TOTAL: u64 = 2_000_000;
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "yes ''");
    let source = OutputSource::Run(run);
    let mut writer = store.output_writer(source)?;
    let blank = LogicalLine::default();
    let mut publishes = 0u32;
    while writer.next_line() < TOTAL {
        // First a trickle flushed every "second" (appended to the open chunk), then a flood
        // flushed at 256 KB (spec §10.2), in host-message-sized batches.
        let trickle = publishes < 100;
        let batch: u64 = if trickle { 500 } else { 4_096 };
        let next = writer.next_line();
        let count = batch.min(TOTAL - next);
        writer.append(next, &vec![blank.clone(); count as usize])?;
        if trickle || writer.pending_bytes() >= FLUSH_BYTES || writer.next_line() == TOTAL {
            assert!(writer.pending_bytes() >= 4 * writer.pending_lines(), "blank lines count");
            let mut txn = store.begin()?;
            let size = txn.publish(&mut writer)?;
            let grown = nb.document.grow_output(source, size)?;
            txn.apply_delta(&grown)?;
            txn.commit()?;
            publishes += 1;
        }
    }
    drop(store);

    let chunks = common::files_under(&root.join("output"));
    let largest = chunks.iter().map(|c| std::fs::metadata(c).unwrap().len()).max().unwrap_or(0);
    assert!(largest <= MAX_CHUNK_FILE_BYTES, "a chunk file of {largest} bytes");
    // 8 MB of offset entries alone: chunks close at 2 MiB, blank lines count.
    assert!(chunks.len() >= 3, "{} chunk files for {publishes} publishes", chunks.len());
    assert_chunk_files_match_rows(&root);

    let store = Store::open(&root)?;
    let size = store.output_size(source)?;
    assert_eq!((size.lines, size.bytes, size.longest_line_cells), (TOTAL, 0, 0));
    let mut read = 0;
    for start in (0..TOTAL).step_by(250_000) {
        let range = store.read_lines(source, start..start + 250_000)?;
        assert_eq!(range.first, start);
        assert!(range.lines.iter().all(|line| *line == blank));
        read += range.lines.len() as u64;
    }
    assert_eq!(read, TOTAL, "every acknowledged line reads back");
    Ok(())
}

/// The schema refuses a chunk row that would describe less of its file, or another part of
/// the stream: frames appended to an open chunk only ever extend it.
#[test]
fn a_chunk_row_never_shrinks_or_moves() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "ls");
    publish_lines(&mut store, &mut nb, OutputSource::Run(run), 0, 0..10);
    drop(store);

    let conn = common::connection(&root);
    for change in [
        "UPDATE output_chunks SET lines = lines - 1",
        "UPDATE output_chunks SET first_line = first_line + 1",
        "UPDATE output_chunks SET seq = seq + 1",
    ] {
        let err = conn.execute(change, []).unwrap_err();
        assert!(err.to_string().contains("an output chunk changed"), "{change}: {err}");
    }
    assert_eq!(conn.execute("UPDATE output_chunks SET lines = lines + 5", [])?, 1, "growth");
    Ok(())
}

#[test]
fn only_a_running_run_takes_lines() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(&dir.path().join("store"))?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "make");
    let source = OutputSource::Run(run);

    // A queued run has no output yet (spec §3.4).
    let (cell, queued) = (CellId::new(), RunId::new());
    let delta =
        nb.document.append_command(cell, queued, nb.kernel.id(), "next".into(), RunOrigin::User)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&delta)?;
    txn.commit()?;
    let mut early = store.output_writer(OutputSource::Run(queued))?;
    early.append(0, &[line(0, 0)])?;
    let mut txn = store.begin()?;
    let err = txn.publish(&mut early).unwrap_err();
    assert!(matches!(err, StoreError::OutputClosed { .. }), "{err:?}");
    drop(txn);

    // A finished run never gains lines (spec P-06, §7.4).
    let mut writer = store.output_writer(source)?;
    writer.append(0, &[line(0, 0), line(0, 1)])?;
    nb.kernel.run_finished(run)?;
    let done = nb.document.finish_run(run, RunStatus::Succeeded, Timestamp(9), None, false)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&done)?;
    txn.update_kernel_session(&record(&nb.kernel))?;
    txn.commit()?;
    let mut txn = store.begin()?;
    let err = txn.publish(&mut writer).unwrap_err();
    assert!(matches!(err, StoreError::OutputClosed { .. }), "{err:?}");
    drop(txn);
    let err = store.output_writer(source).unwrap_err();
    assert!(matches!(err, StoreError::OutputClosed { .. }), "{err:?}");

    // Unknown streams.
    let err = store.output_writer(OutputSource::Run(RunId::new())).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    let err = store.read_lines(OutputSource::Cell(CellId::new()), 0..1).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    Ok(())
}

#[test]
fn the_acknowledged_sequence_is_stored_with_the_lines_it_covers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "ping");
    let source = OutputSource::Run(run);
    let kernel = nb.kernel.id();
    let mut writer = store.output_writer(source)?;

    writer.append(0, &(0..10).map(|i| line(1, i)).collect::<Vec<_>>())?;
    let mut txn = store.begin()?;
    let size = txn.publish(&mut writer)?;
    txn.set_acked_seq(kernel, 7)?;
    assert_eq!(size.lines, 10);
    drop(txn); // the daemon died before the commit
    assert_eq!(writer.durable().lines, 0, "nothing is durable without the commit");
    assert_eq!((store.acked_seq(kernel)?, store.output_size(source)?.lines), (0, 0));

    let mut txn = store.begin()?;
    txn.publish(&mut writer)?;
    txn.set_acked_seq(kernel, 7)?;
    txn.commit()?;
    assert_eq!(writer.durable().lines, 10);
    drop(store);
    let store = Store::open(&root)?;
    assert_eq!((store.acked_seq(kernel)?, store.output_size(source)?.lines), (7, 10));
    assert_eq!(store.recovery().chunk_orphans_removed, 0);
    Ok(())
}

#[test]
fn the_writer_exposes_what_a_flush_policy_needs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(&dir.path().join("store"))?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "yes");
    let mut writer = store.output_writer(OutputSource::Run(run))?;
    assert_eq!((writer.pending_lines(), writer.pending_bytes(), writer.next_line()), (0, 0, 0));
    writer.append(0, &(0..100).map(|i| line(2, i)).collect::<Vec<_>>())?;
    assert_eq!((writer.pending_lines(), writer.next_line()), (100, 100));
    assert!(writer.pending_bytes() > 0 && writer.pending_bytes() < WRITER_BUDGET);
    let mut txn = store.begin()?;
    txn.publish(&mut writer)?;
    txn.commit()?;
    assert_eq!((writer.pending_lines(), writer.pending_bytes()), (0, 0));
    assert_eq!(writer.durable().lines, 100);
    Ok(())
}

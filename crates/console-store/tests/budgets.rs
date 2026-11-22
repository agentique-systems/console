//! Disk budgets and retention (spec §10.3), and the read cache of chunk files: the oldest
//! output goes first, kept output last, a running run loses its oldest lines while it runs,
//! the total budget takes the oldest surfaces first, the database's byte counts stay exact
//! through deletes, migrations, and reopens, and reads hold no more than the cache's budget.

mod common;

use anyhow::Result;
use common::{
    Notebook, assert_chunk_files_match_rows, chunk_file, connection, line, notebook, publish_lines,
    record, start_run,
};
use console_domain::ids::{DocumentId, RunId};
use console_domain::output::{LogicalLine, OutputRemoval, OutputSource};
use console_domain::run::{RunMarks, RunStatus};
use console_domain::time::Timestamp;
use console_store::{Budgets, Pruned, Store};

/// Lines of one publish; each publish of a fresh writer is one chunk file.
const LINES_PER_CHUNK: u64 = 200;
/// Chunks of each finished run.
const CHUNKS_PER_RUN: u64 = 3;

/// A run of `notebook` with [`CHUNKS_PER_RUN`] chunks of output, finished.
fn finished_run(store: &mut Store, nb: &mut Notebook, stream: u64) -> RunId {
    let run = start_run(store, nb, &format!("make {stream}"));
    let source = OutputSource::Run(run);
    for chunk in 0..CHUNKS_PER_RUN {
        let start = chunk * LINES_PER_CHUNK;
        publish_lines(store, nb, source, stream, start..start + LINES_PER_CHUNK);
    }
    nb.kernel.run_finished(run).unwrap();
    let done =
        nb.document.finish_run(run, RunStatus::Succeeded, Timestamp(20), None, false).unwrap();
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&done).unwrap();
    txn.update_kernel_session(&record(&nb.kernel)).unwrap();
    txn.commit().unwrap();
    run
}

/// Enforces the budgets in a transaction of its own and applies what was removed to the
/// notebooks' documents, as the daemon does.
fn enforce(store: &mut Store, notebooks: &mut [&mut Notebook]) -> Vec<Pruned> {
    let mut txn = store.begin().unwrap();
    let pruned = txn.enforce_budgets().unwrap();
    for p in &pruned {
        let nb = notebooks
            .iter_mut()
            .find(|nb| nb.surface.document == p.document)
            .expect("a document of the test");
        let delta =
            nb.document.remove_output_by(p.source, p.first_line, OutputRemoval::Retention).unwrap();
        txn.apply_delta(&delta).unwrap();
    }
    txn.commit().unwrap();
    pruned
}

fn held(store: &Store, document: DocumentId) -> u64 {
    store.output_disk_bytes(Some(document)).unwrap()
}

fn kept_lines(store: &Store, run: RunId) -> (u64, u64) {
    let size = store.output_size(OutputSource::Run(run)).unwrap();
    (size.first_line, size.lines)
}

/// What 15/16 of a budget is.
fn low_water(budget: u64) -> u64 {
    budget - budget / 16
}

/// The byte counts of the database against its chunk rows, recounted with a connection of the
/// test's own (the store must be closed): per stream, per document, and in total.
fn assert_counts_are_exact(root: &std::path::Path) {
    let conn = connection(root);
    let streams: i64 = conn
        .query_row(
            "SELECT count(*) FROM output_streams s WHERE s.disk_bytes <> \
             (SELECT coalesce(sum(file_len), 0) FROM output_chunks WHERE stream = s.id)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(streams, 0, "streams whose count differs from their chunk rows");
    let documents: i64 = conn
        .query_row(
            "SELECT count(*) FROM documents d WHERE d.output_bytes <> \
             (SELECT coalesce(sum(c.file_len), 0) FROM output_chunks c \
              JOIN output_streams s ON s.id = c.stream WHERE s.document = d.id)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(documents, 0, "documents whose count differs from their chunk rows");
    let (total, rows): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT bytes FROM output_usage), \
             (SELECT coalesce(sum(file_len), 0) FROM output_chunks)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(total, rows, "the total differs from the chunk rows");
}

#[test]
fn a_surface_over_its_budget_loses_its_oldest_runs_output_first() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let runs: Vec<RunId> = (0..4).map(|i| finished_run(&mut store, &mut nb, i)).collect();
    let document = nb.surface.document;
    let before = held(&store, document);
    assert!(before > 0);
    assert_eq!(store.output_disk_bytes(None)?, before, "one surface holds everything");

    // Within budget: nothing happens.
    store.set_budgets(Budgets { surface: before, total: u64::MAX });
    assert!(enforce(&mut store, &mut [&mut nb]).is_empty());

    let budget = before / 2;
    store.set_budgets(Budgets { surface: budget, total: u64::MAX });
    let pruned = enforce(&mut store, &mut [&mut nb]);
    let after = held(&store, document);
    let largest_chunk = 4 * 1024 * 1024;
    assert!(after <= low_water(budget), "{after} > 15/16 of {budget}");
    assert!(after + largest_chunk > low_water(budget), "removed more than needed: {after}");

    // Oldest first: the removed lines are a prefix of the runs in their order.
    let sizes: Vec<(u64, u64)> = runs.iter().map(|run| kept_lines(&store, *run)).collect();
    let touched = sizes.iter().take_while(|(first, _)| *first > 0).count();
    assert!(touched >= 1, "{sizes:?}");
    for (first, lines) in &sizes[..touched - 1] {
        assert_eq!(first, lines, "an older run lost everything before a newer one: {sizes:?}");
    }
    for (first, _) in &sizes[touched..] {
        assert_eq!(*first, 0, "a newer run lost lines while an older one kept some: {sizes:?}");
    }
    assert_eq!(pruned.len(), touched);
    for p in &pruned {
        let OutputSource::Run(run) = p.source else { panic!("{p:?}") };
        assert_eq!(p.document, document);
        assert_eq!(p.first_line, kept_lines(&store, run).0);
    }

    // A pruned run keeps its metadata; its removed lines read as nothing.
    let stored = store.document(document)?;
    assert_eq!(stored, nb.document, "the store's document is the notebook's");
    let first = stored.run(runs[0]).expect("the run is kept");
    assert_eq!(first.status, RunStatus::Succeeded);
    assert_eq!(first.output.first_line, first.output.lines, "output removed by retention");
    let read = store.read_lines(OutputSource::Run(runs[0]), 0..u64::MAX)?;
    assert!(read.lines.is_empty());
    assert!(!chunk_file(&root, OutputSource::Run(runs[0]), 0).exists(), "its files are gone");
    let newest = OutputSource::Run(runs[3]);
    let all: Vec<LogicalLine> = (0..CHUNKS_PER_RUN * LINES_PER_CHUNK).map(|i| line(3, i)).collect();
    assert!(store.read_lines(newest, 0..u64::MAX)?.lines == all, "the newest run reads back");

    drop(store);
    assert_chunk_files_match_rows(&root);
    assert_counts_are_exact(&root);
    let store = Store::open(&root)?;
    assert_eq!(held(&store, document), after, "the counts survive a reopen");
    Ok(())
}

#[test]
fn kept_output_is_removed_last() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let runs: Vec<RunId> = (0..3).map(|i| finished_run(&mut store, &mut nb, i)).collect();
    let document = nb.surface.document;
    let mut txn = store.begin()?;
    txn.set_output_kept(OutputSource::Run(runs[0]), true)?;
    txn.commit()?;
    let total = held(&store, document);
    let full = kept_lines(&store, runs[0]);

    // Room for the kept run alone: every other run goes, the kept one stays whole although it
    // is the oldest.
    let kept_bytes = total / 3 + 4096;
    let budget = kept_bytes * 16 / 15 + 64;
    store.set_budgets(Budgets { surface: budget, total: u64::MAX });
    enforce(&mut store, &mut [&mut nb]);
    assert_eq!(kept_lines(&store, runs[0]), (0, full.1), "the kept run is whole");
    for run in &runs[1..] {
        let (first, lines) = kept_lines(&store, *run);
        assert_eq!(first, lines, "an unkept run went first");
    }

    // With room for nothing, kept output goes too.
    store.set_budgets(Budgets { surface: 16, total: u64::MAX });
    enforce(&mut store, &mut [&mut nb]);
    let (first, lines) = kept_lines(&store, runs[0]);
    assert_eq!(first, lines);
    assert_eq!(held(&store, document), 0);

    // Unknown streams are refused.
    let mut txn = store.begin()?;
    assert!(txn.set_output_kept(OutputSource::Run(RunId::new()), true).is_err());
    drop(txn);
    drop(store);
    assert_counts_are_exact(&root);
    Ok(())
}

/// Spec §3.4, §10.3 (client 2.3 "Run marks"): a pinned or bookmarked run is pruned last. Its
/// marks are set on the finished run through the document's delta (the one change a finished
/// run allows besides losing output), survive a reopen, and the removal reads back as done by
/// retention; unmarking a run makes its output an ordinary candidate again.
#[test]
fn pinned_and_bookmarked_runs_are_pruned_last() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let runs: Vec<RunId> = (0..4).map(|i| finished_run(&mut store, &mut nb, i)).collect();
    let document = nb.surface.document;
    let marks = [
        (runs[0], RunMarks { pinned: true, bookmarked: false }),
        (runs[1], RunMarks { pinned: false, bookmarked: true }),
    ];
    let mut txn = store.begin()?;
    for (run, mark) in marks {
        let delta = nb.document.set_run_marks(run, mark)?.expect("a change");
        txn.apply_delta(&delta)?;
    }
    txn.commit()?;
    assert_eq!(store.document(document)?, nb.document, "the marks are stored");
    let total = held(&store, document);
    let full = kept_lines(&store, runs[0]).1;

    // Room for about two runs: the two unmarked ones go although they are newer.
    let budget = (total / 2 + 8192) * 16 / 15;
    store.set_budgets(Budgets { surface: budget, total: u64::MAX });
    enforce(&mut store, &mut [&mut nb]);
    for run in &runs[..2] {
        assert_eq!(kept_lines(&store, *run), (0, full), "a marked run is whole");
    }
    for run in &runs[2..] {
        let (first, lines) = kept_lines(&store, *run);
        assert_eq!(first, lines, "an unmarked run went first");
    }
    drop(store);
    let mut store = Store::open(&root)?;
    let stored = store.document(document)?;
    assert_eq!(stored, nb.document, "marks and removal reasons survive a reopen");
    assert_eq!(stored.run(runs[0]).unwrap().marks, marks[0].1);
    assert_eq!(stored.run(runs[3]).unwrap().output.removed, Some(OutputRemoval::Retention));

    // Unmarked, the oldest run is the first to go again.
    let mut txn = store.begin()?;
    let delta = nb.document.set_run_marks(runs[0], RunMarks::default())?.expect("a change");
    txn.apply_delta(&delta)?;
    txn.commit()?;
    store.set_budgets(Budgets { surface: held(&store, document) - 1024, total: u64::MAX });
    enforce(&mut store, &mut [&mut nb]);
    assert!(kept_lines(&store, runs[0]).0 > 0, "the unmarked run lost lines");
    assert_eq!(kept_lines(&store, runs[1]).0, 0, "the bookmarked run is whole");
    drop(store);
    assert_counts_are_exact(&root);
    Ok(())
}

#[test]
fn a_running_run_loses_its_oldest_lines_while_it_runs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "yes");
    let source = OutputSource::Run(run);
    let document = nb.surface.document;
    let budget = 256 * 1024;
    store.set_budgets(Budgets { surface: budget, total: u64::MAX });

    // One writer for the whole run, as the daemon holds it; every flush is followed by the
    // budget check in the same transaction.
    let mut writer = store.output_writer(source)?;
    let mut appended = 0u64;
    let mut first = 0u64;
    let mut prunes = 0;
    for _ in 0..40 {
        let lines: Vec<LogicalLine> =
            (appended..appended + LINES_PER_CHUNK).map(|i| line(0, i)).collect();
        writer.append(appended, &lines)?;
        appended += LINES_PER_CHUNK;
        let mut txn = store.begin()?;
        let size = txn.publish(&mut writer)?;
        let grown = nb.document.grow_output(source, size)?;
        txn.apply_delta(&grown)?;
        let pruned = txn.enforce_budgets()?;
        for p in &pruned {
            assert_eq!(p.source, source);
            assert!(p.first_line > first, "the first kept line only advances");
            first = p.first_line;
            let delta = nb.document.remove_output(source, first)?;
            txn.apply_delta(&delta)?;
            prunes += 1;
        }
        txn.commit()?;
        let size = store.output_size(source)?;
        assert_eq!((size.first_line, size.lines), (first, appended));
        assert!(held(&store, document) <= budget, "within the budget after every flush");
        // Every kept line reads back; earlier lines are clipped.
        let read = store.read_lines(source, 0..u64::MAX)?;
        assert_eq!(read.first, first);
        let expected: Vec<LogicalLine> = (first..appended).map(|i| line(0, i)).collect();
        assert!(read.lines == expected, "the kept lines read back");
    }
    assert!(prunes >= 2, "the run was pruned while it ran ({prunes} times)");
    assert!(first > 0, "earlier output removed");
    assert_eq!(nb.document.run(run).unwrap().output.first_line, first);
    assert_eq!(nb.document.run(run).unwrap().status, RunStatus::Running);
    drop(writer);
    drop(store);
    assert_chunk_files_match_rows(&root);
    assert_counts_are_exact(&root);
    Ok(())
}

#[test]
fn the_total_budget_takes_the_oldest_surfaces_first() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut older = notebook(&mut store);
    let mut newer = notebook(&mut store);
    // The newer surface's runs are written first: age is the surface's, not the output's.
    let new_runs: Vec<RunId> = (0..2).map(|i| finished_run(&mut store, &mut newer, i)).collect();
    let old_runs: Vec<RunId> =
        (0..2).map(|i| finished_run(&mut store, &mut older, 10 + i)).collect();
    let total = store.output_disk_bytes(None)?;
    assert_eq!(total, held(&store, older.surface.document) + held(&store, newer.surface.document));

    let budget = total * 2 / 3;
    store.set_budgets(Budgets { surface: u64::MAX, total: budget });
    let pruned = enforce(&mut store, &mut [&mut older, &mut newer]);
    assert!(store.output_disk_bytes(None)? <= low_water(budget));
    assert!(pruned.iter().all(|p| p.document == older.surface.document), "{pruned:?}");
    for run in &new_runs {
        assert_eq!(kept_lines(&store, *run).0, 0, "the newer surface keeps everything");
    }
    let (first, lines) = kept_lines(&store, old_runs[0]);
    assert_eq!(first, lines, "the older surface's oldest run went first");

    // The per-surface budget applies to each surface on its own.
    let newer_held = held(&store, newer.surface.document);
    store.set_budgets(Budgets { surface: newer_held - 1, total: u64::MAX });
    let pruned = enforce(&mut store, &mut [&mut older, &mut newer]);
    assert!(pruned.iter().any(|p| p.document == newer.surface.document));
    assert!(held(&store, newer.surface.document) <= low_water(newer_held - 1));
    drop(store);
    assert_counts_are_exact(&root);
    Ok(())
}

#[test]
fn a_large_excess_goes_down_over_several_calls_a_bounded_number_of_chunks_each() -> Result<()> {
    use console_store::output::MAX_PRUNED_CHUNKS;
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let runs: Vec<RunId> = (0..25).map(|i| finished_run(&mut store, &mut nb, i)).collect();
    let chunks = |root: &std::path::Path| common::files_under(&root.join("output")).len();
    let all = runs.len() * CHUNKS_PER_RUN as usize;
    assert_eq!(chunks(&root), all);
    assert!(all > MAX_PRUNED_CHUNKS);

    // Room for nothing: the first call removes the oldest chunks it may, the next one the rest.
    store.set_budgets(Budgets { surface: 16, total: u64::MAX });
    enforce(&mut store, &mut [&mut nb]);
    assert_eq!(chunks(&root), all - MAX_PRUNED_CHUNKS);
    let (first, lines) = kept_lines(&store, runs[0]);
    assert_eq!(first, lines, "the oldest went first");
    assert_eq!(kept_lines(&store, runs[24]).0, 0, "the newest is still whole");
    enforce(&mut store, &mut [&mut nb]);
    assert_eq!(chunks(&root), 0);
    assert_eq!(held(&store, nb.surface.document), 0);
    assert!(enforce(&mut store, &mut [&mut nb]).is_empty(), "nothing left to do");
    drop(store);
    assert_counts_are_exact(&root);
    Ok(())
}

#[test]
fn byte_counts_stay_exact_through_clears_deletes_and_rewrites() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let runs: Vec<RunId> = (0..3).map(|i| finished_run(&mut store, &mut nb, i)).collect();
    // An open chunk that small publishes of one writer append to.
    let running = start_run(&mut store, &mut nb, "tail -f");
    let source = OutputSource::Run(running);
    let mut writer = store.output_writer(source)?;
    for i in 0..5 {
        writer.append(i, &[line(9, i)])?;
        let mut txn = store.begin()?;
        let size = txn.publish(&mut writer)?;
        let grown = nb.document.grow_output(source, size)?;
        txn.apply_delta(&grown)?;
        txn.commit()?;
    }
    drop(writer);
    let document = nb.surface.document;
    let before = held(&store, document);

    // A clear in the middle of a run, then a deleted cell.
    let middle = OutputSource::Run(runs[1]);
    let mut txn = store.begin()?;
    txn.remove_output(middle, LINES_PER_CHUNK + 1)?;
    let delta = nb.document.remove_output(middle, LINES_PER_CHUNK + 1)?;
    txn.apply_delta(&delta)?;
    txn.commit()?;
    let cleared = held(&store, document);
    assert!(cleared < before);
    let cell = nb.document.run(runs[0]).unwrap().cell;
    let revision = nb.document.cell(cell).unwrap().revision;
    let deleted = nb.document.delete_cell(cell, revision)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&deleted)?;
    txn.commit()?;
    assert!(held(&store, document) < cleared);
    assert_eq!(store.output_disk_bytes(None)?, held(&store, document));
    drop(store);
    assert_counts_are_exact(&root);
    Ok(())
}

#[test]
fn reads_hold_no_more_chunks_than_the_cache_allows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let runs: Vec<RunId> = (0..4).map(|i| finished_run(&mut store, &mut nb, i)).collect();
    let first = OutputSource::Run(runs[0]);
    let all = store.read_lines(first, 0..u64::MAX)?;
    assert_eq!(all.lines.len() as u64, CHUNKS_PER_RUN * LINES_PER_CHUNK);
    let held_one_run = store.chunk_cache_held();
    assert!(held_one_run > 0);

    // A cached chunk is read from memory: its file may go (from outside the store) and the
    // lines still read the same.
    let file = chunk_file(&root, first, 0);
    let saved = std::fs::read(&file)?;
    std::fs::remove_file(&file)?;
    assert_eq!(
        store.read_lines(first, 0..LINES_PER_CHUNK)?,
        store.read_lines(first, 0..LINES_PER_CHUNK)?
    );
    assert!(store.read_lines(first, 0..u64::MAX)? == all);

    // A budget of about one run: reading the others pushes the first run's chunks out, and
    // the cache never holds more than its budget.
    store.set_chunk_cache_bytes(held_one_run);
    for run in &runs[1..] {
        store.read_lines(OutputSource::Run(*run), 0..u64::MAX)?;
        assert!(store.chunk_cache_held() <= held_one_run + 4 * 1024 * 1024);
    }
    let err = store.read_lines(first, 0..LINES_PER_CHUNK).unwrap_err();
    assert!(matches!(err, console_store::StoreError::ChunkMissing { .. }), "{err:?}");
    std::fs::write(&file, saved)?;
    assert!(store.read_lines(first, 0..u64::MAX)? == all);
    store.set_chunk_cache_bytes(0);
    assert!(store.chunk_cache_held() <= 4 * 1024 * 1024, "at most the chunk just read");
    Ok(())
}

/// The schema version that counts output bytes: the migration named `output_budgets`.
fn budgets_version() -> u32 {
    console_store::MIGRATIONS
        .iter()
        .find(|migration| migration.name == "output_budgets")
        .map(|migration| migration.version)
        .expect("a migration adds the output budgets")
}

#[test]
fn a_store_from_before_the_budgets_counts_its_output_when_it_migrates() -> Result<()> {
    use console_store::rusqlite::Connection;
    let version = budgets_version();
    let latest = console_store::MIGRATIONS.len() as u32;
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    // A store with output, written by this build, then taken back to the version before the
    // budgets: their columns, table, indexes, and triggers dropped, and what the versions after
    // them added (`output_search`, `client_2_3`).
    let document;
    {
        let mut store = Store::open(&root)?;
        let mut nb = notebook(&mut store);
        finished_run(&mut store, &mut nb, 0);
        finished_run(&mut store, &mut nb, 1);
        document = nb.surface.document;
    }
    {
        let conn: Connection = connection(&root);
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TRIGGER kernel_sessions_end_assets;
             DROP TABLE blob_garbage;
             DROP TABLE asset_uploads;
             DROP TABLE assets;
             DROP TABLE items;
             DROP TABLE run_batch_runs;
             DROP TABLE run_batches;
             DROP TABLE workspace_settings;
             DROP TABLE default_profile;
             DROP INDEX profiles_by_detected;
             ALTER TABLE profiles DROP COLUMN detected;
             DROP TRIGGER output_streams_removed;
             ALTER TABLE output_streams DROP COLUMN removed;
             ALTER TABLE runs DROP COLUMN pinned;
             ALTER TABLE runs DROP COLUMN bookmarked;
             DROP TABLE output_text;
             DROP TABLE output_search;
             DROP TABLE output_search_meta;
             DROP TRIGGER output_streams_document;
             DROP TRIGGER output_streams_document_fixed;
             DROP TRIGGER output_chunks_counted;
             DROP TRIGGER output_chunks_recounted;
             DROP TRIGGER output_chunks_uncounted;
             DROP TRIGGER output_streams_counted;
             DROP TRIGGER output_streams_uncounted;
             DROP INDEX output_streams_by_document;
             DROP INDEX output_streams_by_age;
             DROP INDEX documents_by_output_bytes;
             DROP TABLE output_usage;
             ALTER TABLE output_streams DROP COLUMN document;
             ALTER TABLE output_streams DROP COLUMN disk_bytes;
             ALTER TABLE output_streams DROP COLUMN kept;
             ALTER TABLE documents DROP COLUMN output_bytes;",
        )?;
        conn.execute("DELETE FROM schema_meta WHERE version >= ?1", [version])?;
        conn.pragma_update(None, "user_version", version - 1)?;
    }
    let store = Store::open(&root)?;
    assert_eq!((store.migration().from, store.migration().to), (version - 1, latest));
    let migrated = held(&store, document);
    assert!(migrated > 0);
    assert_eq!(store.output_disk_bytes(None)?, migrated);
    drop(store);
    assert_counts_are_exact(&root);
    Ok(())
}

/// Spec §10.2 "tested forward from every released schema": a database of version 3 holding
/// output (rows written as version 3 wrote them) migrates through every later version, and the
/// budgets count what it holds and keep counting afterwards.
#[test]
fn a_version_3_database_with_output_migrates_through_every_later_version() -> Result<()> {
    use console_store::rusqlite::{Connection, params};
    use console_store::{MIGRATIONS, migrate};
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("console.db");
    let backups = dir.path().join("backups");
    let mut conn = Connection::open(&db)?;
    migrate(&mut conn, &backups, &MIGRATIONS[..3])?;
    let id = |n: u8| [n; 16];
    let (profile, surface, document, kernel, command, output, run) =
        (id(1), id(2), id(3), id(4), id(5), id(6), id(7));
    conn.execute("INSERT INTO profiles (id, body) VALUES (?1, x'')", [profile])?;
    conn.execute(
        "INSERT INTO surfaces (id, document, profile, revision, body) VALUES (?1, ?2, ?3, 1, x'')",
        [surface, document, profile],
    )?;
    conn.execute(
        "INSERT INTO documents (id, surface, seq) VALUES (?1, ?2, 0)",
        [document, surface],
    )?;
    conn.execute(
        "INSERT INTO kernel_sessions (id, surface, live, runs_started, started_at_ms,          ended_at_ms, body) VALUES (?1, ?2, 0, 1, 1, 2, x'')",
        [kernel, surface],
    )?;
    conn.execute(
        "INSERT INTO cells (id, document, position, kind, revision, body)          VALUES (?1, ?3, 0, 1, 1, x''), (?2, ?3, 1, 3, 1, x'')",
        [command, output, document],
    )?;
    conn.execute(
        "INSERT INTO runs (id, cell, kernel_session, execution_number, status, body)          VALUES (?1, ?2, ?3, 1, 3, x'')",
        [run, command, kernel],
    )?;
    conn.execute(
        "INSERT INTO output_streams (id, run, lines, bytes, next_seq, sealed)          VALUES (1, ?1, 30, 300, 2, 1)",
        [run],
    )?;
    conn.execute(
        "INSERT INTO output_streams (id, cell, lines, bytes, next_seq, sealed)          VALUES (2, ?1, 10, 100, 1, 1)",
        [output],
    )?;
    conn.execute_batch(
        "INSERT INTO output_chunks (stream, seq, first_line, lines, file_len)          VALUES (1, 0, 0, 20, 1000), (1, 1, 20, 10, 500), (2, 0, 0, 10, 700);",
    )?;

    let report = migrate(&mut conn, &backups, MIGRATIONS)?;
    assert_eq!((report.from, report.to), (3, MIGRATIONS.len() as u32));
    let counted = |conn: &Connection| -> (u64, u64, u64, u64) {
        conn.query_row(
            "SELECT coalesce((SELECT disk_bytes FROM output_streams WHERE id = 1), 0), coalesce((SELECT disk_bytes FROM output_streams WHERE id = 2), 0), (SELECT output_bytes FROM documents WHERE id = ?1), (SELECT bytes FROM output_usage)",
            [document],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    };
    assert_eq!(counted(&conn), (1500, 700, 2200, 2200));
    let documents: u64 = conn.query_row(
        "SELECT count(*) FROM output_streams WHERE document = ?1",
        [document],
        |row| row.get(0),
    )?;
    assert_eq!(documents, 2, "every stream knows its document");
    // Version 7: the finished run has no marks and takes them, and nothing else; the output
    // removed before has no recorded reason.
    let marks: (i64, i64) =
        conn.query_row("SELECT pinned, bookmarked FROM runs WHERE id = ?1", [run], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    assert_eq!(marks, (0, 0));
    conn.execute("UPDATE runs SET pinned = 1, bookmarked = 1 WHERE id = ?1", [run])?;
    let changed = conn.execute("UPDATE runs SET body = x'00' WHERE id = ?1", [run]);
    assert!(changed.is_err(), "a finished run's body never changes");
    let removed: Option<i64> =
        conn.query_row("SELECT removed FROM output_streams WHERE id = 1", [], |row| row.get(0))?;
    assert_eq!(removed, None);
    // The triggers count from here on.
    conn.execute("DELETE FROM output_chunks WHERE stream = 1 AND seq = 0", [])?;
    assert_eq!(counted(&conn), (500, 700, 1200, 1200));
    conn.execute(
        "INSERT INTO output_chunks (stream, seq, first_line, lines, file_len)          VALUES (2, 1, 10, 5, 50)",
        params![],
    )?;
    assert_eq!(counted(&conn), (500, 750, 1250, 1250));
    conn.execute("DELETE FROM cells WHERE id = ?1", [output])?;
    assert_eq!(counted(&conn), (500, 0, 500, 500));
    Ok(())
}

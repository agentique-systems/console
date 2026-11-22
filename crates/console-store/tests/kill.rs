//! Kill during writes (spec §15.1 "Storage: ... kill during writes (no dangling
//! references)"), and one owner per store across processes.
//!
//! A child process opens the store and writes in a loop: blobs in one test, output lines with
//! their acknowledged sequence and retention in the other (lines written to their chunk files
//! before the commit, appended in place to open chunks, ADR-114). The parent kills it at a
//! random moment, twenty times over, on the same store: during startup, after the writer is
//! ready, or after its first committed write, so that every run kills writers that stored
//! something however slow the machine's disk is. After every kill the store must open,
//! no row may lack its file or record more of it than whole frames, and everything committed
//! must read back exactly.
//!
//! Every child is started by the test that holds its `Child` handle and is killed and reaped
//! through that handle (`KillOnDrop` also on failure), so nothing outlives the test.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use common::{
    assert_chunk_files_match_rows, assert_files_match_rows, assert_no_dangling_rows,
    assert_no_row_without_its_chunk, db_path, line, notebook, start_run,
};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::RunStatus;
use console_store::{BlobId, Store, StoreError};

const ROOT_ENV: &str = "CONSOLE_STORE_KILL_ROOT";
const SEED_ENV: &str = "CONSOLE_STORE_KILL_SEED";
const READY_ENV: &str = "CONSOLE_STORE_KILL_READY";
/// The file a writer creates once its first write is committed.
const WROTE_ENV: &str = "CONSOLE_STORE_KILL_WROTE";
const PROBE_ENV: &str = "CONSOLE_STORE_PROBE_ROOT";
const ROUNDS: u64 = 20;
/// The open-chunk size of the output writer child: a new chunk every few publishes.
const KILL_OPEN_CHUNK_BYTES: u64 = 4 * 1024;
/// Exit code of the probe child when the store is in use by another process.
const PROBE_BUSY: i32 = 3;

/// Small deterministic generator, so a failing run can be reproduced from its printed seed.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

/// Kills and reaps the child when dropped, so a failing assertion leaves nothing running.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_helper(helper: &str, envs: &[(&str, &Path)], seed: u64) -> Result<KillOnDrop> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", helper, "--nocapture", "--test-threads", "1"])
        .env(SEED_ENV, seed.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // Inherited, so that a panic in the child shows up in this test's output.
        .stderr(Stdio::inherit());
    for (name, value) in envs {
        command.env(name, value);
    }
    Ok(KillOnDrop(command.spawn().with_context(|| format!("starting {helper}"))?))
}

/// When a round kills its writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillAt {
    /// Without waiting for anything: during process start, `Store::open`, and recovery.
    Startup,
    /// A random delay after the writer is ready.
    AfterReady,
    /// A random delay after the writer's first committed write. On a builder whose volume is
    /// still being restored, a writer can spend the whole delay after ready before its first
    /// commit; these rounds make sure that every run kills writers that stored something.
    AfterFirstWrite,
}

impl KillAt {
    /// Every fourth round at startup; of the others, every second after the first write.
    fn of_round(round: u64) -> KillAt {
        match round % 4 {
            3 => KillAt::Startup,
            0 | 2 => KillAt::AfterFirstWrite,
            _ => KillAt::AfterReady,
        }
    }
}

/// Waits until `file` exists while the child runs, at most 30 s.
fn wait_for(child: &mut KillOnDrop, file: &Path, round: u64) -> Result<()> {
    let started = Instant::now();
    while !file.exists() {
        ensure!(child.0.try_wait()?.is_none(), "round {round}: the writer exited");
        ensure!(
            started.elapsed() < Duration::from_secs(30),
            "round {round}: {} never came",
            file.display()
        );
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Waits for what `at` names (the child's ready file, or its first-write file), then a random
/// delay, then kills it.
fn kill_at_random(
    child: &mut KillOnDrop,
    files: (&Path, &Path),
    rng: &mut XorShift,
    at: KillAt,
    round: u64,
) -> Result<()> {
    let (ready, wrote) = files;
    let delay = match at {
        KillAt::Startup => Duration::from_micros(rng.below(80_000)),
        KillAt::AfterReady => {
            wait_for(child, ready, round)?;
            Duration::from_micros(rng.below(150_000))
        }
        KillAt::AfterFirstWrite => {
            wait_for(child, wrote, round)?;
            Duration::from_micros(rng.below(150_000))
        }
    };
    thread::sleep(delay);
    // A writer that stopped by itself hit an error; its panic message is on stderr.
    ensure!(child.0.try_wait()?.is_none(), "round {round}: the writer died by itself");
    child.0.kill().context("killing the writer")?;
    let status = child.0.wait()?;
    ensure!(!status.success(), "round {round}: the writer was not killed: {status}");
    Ok(())
}

// --- blobs ---------------------------------------------------------------------------------

/// Not a test of its own: the body of the child process that
/// `killing_a_writer_never_leaves_a_row_without_its_file` starts. Run normally it returns at
/// once.
#[test]
fn helper_kill_writer() {
    let Some(root) = std::env::var_os(ROOT_ENV) else { return };
    let seed: u64 = std::env::var(SEED_ENV).unwrap().parse().unwrap();
    let ready = PathBuf::from(std::env::var_os(READY_ENV).unwrap());
    let mut wrote = Some(PathBuf::from(std::env::var_os(WROTE_ENV).unwrap()));
    let mut rng = XorShift(seed | 1);

    let mut store = Store::open(Path::new(&root)).unwrap();
    std::fs::write(&ready, b"ready").unwrap();

    // The parent kills this process. The deadline only matters if the parent itself dies.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut written: Vec<BlobId> = Vec::new();
    while Instant::now() < deadline {
        if !written.is_empty() && rng.below(5) == 0 {
            let victim = written.swap_remove(rng.below(written.len() as u64) as usize);
            store.delete_blob(&victim).unwrap();
        } else {
            // Mostly small blobs, with a 256 KiB one now and then.
            let len = if rng.below(8) == 0 { 256 * 1024 } else { 1 + rng.below(64 * 1024) };
            written.push(store.put_blob(&rng.bytes(len as usize)).unwrap());
            if let Some(wrote) = wrote.take() {
                std::fs::write(wrote, b"wrote").unwrap();
            }
        }
    }
}

#[test]
fn killing_a_writer_never_leaves_a_row_without_its_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let seed = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64 | 1;
    println!("seed {seed}");
    let mut rng = XorShift(seed);

    let (mut orphans, mut temps, mut leftover, mut most_rows) = (0, 0, 0, 0);
    for round in 0..ROUNDS {
        let ready = dir.path().join(format!("ready-{round}"));
        let wrote = dir.path().join(format!("wrote-{round}"));
        let mut child = spawn_helper(
            "helper_kill_writer",
            &[(ROOT_ENV, &root), (READY_ENV, &ready), (WROTE_ENV, &wrote)],
            seed.wrapping_add(round),
        )?;
        kill_at_random(&mut child, (&ready, &wrote), &mut rng, KillAt::of_round(round), round)?;
        drop(child);

        // The state exactly as the kill left it, read without the store's help. Skipped in
        // even rounds so that `Store::open` also gets to do the crash recovery itself, and in
        // round 0, where a database may not exist yet.
        if round % 2 == 1 {
            assert_no_dangling_rows(&root);
        }

        let store = Store::open(&root)
            .with_context(|| format!("round {round}: the store must open after a kill"))?;
        let recovery = store.recovery().clone();
        ensure!(
            recovery.missing == 0,
            "round {round}: {} rows without files, for example {:?}",
            recovery.missing,
            recovery.missing_sample
        );
        orphans += recovery.orphans_removed;
        temps += recovery.temps_removed;
        leftover += recovery.leftover;
        drop(store);

        // After the open: every row has its file with the right size and hash. Unless a
        // scanner kept the sweep from deleting something (harmless, retried at the next
        // open), there is also no file without a row.
        let rows = if recovery.leftover == 0 {
            assert_files_match_rows(&root)
        } else {
            assert_no_dangling_rows(&root)
        };
        most_rows = most_rows.max(rows.len());
        ensure!(db_path(&root).is_file());
    }

    println!(
        "{ROUNDS} kills: up to {most_rows} rows; collected {orphans} orphans and {temps} temp \
         files; {leftover} removals deferred"
    );
    ensure!(most_rows > 0, "the writers never stored anything, so nothing was tested");
    Ok(())
}

// --- output --------------------------------------------------------------------------------

/// The running runs of the store, each with its kernel session and its index in ID order (the
/// index selects the deterministic content of its lines).
fn running_streams(store: &Store) -> Vec<(u64, OutputSource, KernelSessionId)> {
    let mut runs: Vec<(RunId, KernelSessionId)> = Vec::new();
    for surface in store.surfaces().unwrap() {
        let document = store.document(surface.document).unwrap();
        for run in document.runs().filter(|r| r.status == RunStatus::Running) {
            runs.push((run.id, run.kernel_session));
        }
    }
    runs.sort();
    runs.into_iter()
        .enumerate()
        .map(|(i, (run, kernel))| (i as u64, OutputSource::Run(run), kernel))
        .collect()
}

/// Not a test of its own: the body of the child process that
/// `killing_an_output_writer_keeps_lines_index_and_acknowledgements_consistent` starts.
#[test]
fn helper_kill_output_writer() {
    let Some(root) = std::env::var_os(ROOT_ENV) else { return };
    let seed: u64 = std::env::var(SEED_ENV).unwrap().parse().unwrap();
    let ready = PathBuf::from(std::env::var_os(READY_ENV).unwrap());
    let mut wrote = Some(PathBuf::from(std::env::var_os(WROTE_ENV).unwrap()));
    let mut rng = XorShift(seed | 1);

    let mut store = Store::open(Path::new(&root)).unwrap();
    // Small open chunks: kills land in rollovers, renames, and reopens as well as in appends.
    store.set_open_chunk_bytes(KILL_OPEN_CHUNK_BYTES);
    let streams = running_streams(&store);
    let mut writers: Vec<_> =
        streams.iter().map(|(_, source, _)| store.output_writer(*source).unwrap()).collect();
    std::fs::write(&ready, b"ready").unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let pick = rng.below(streams.len() as u64) as usize;
        let (index, source, kernel) = streams[pick];
        let writer = &mut writers[pick];
        // Mostly a few lines (appended to the open chunk), sometimes a burst (chunks close).
        let count = if rng.below(6) == 0 { 300 + rng.below(700) } else { 1 + rng.below(30) };
        let start = writer.next_line();
        let lines: Vec<LogicalLine> = (start..start + count).map(|i| line(index, i)).collect();
        match writer.append(start, &lines) {
            Ok(_) | Err(StoreError::WriterFull { .. }) => {}
            Err(err) => panic!("append: {err}"),
        }
        if rng.below(2) == 0 {
            // As the daemon does when it returns output credit: the lines go to their chunk
            // file, unflushed and unrecorded, ahead of the commit.
            store.write_output(writer).unwrap();
        }
        if rng.below(3) != 0 {
            // The acknowledged sequence encodes the durable line count of the stream: it
            // must always equal it after any kill.
            let mut txn = store.begin().unwrap();
            let size = txn.publish(writer).unwrap();
            txn.set_acked_seq(kernel, size.lines).unwrap();
            txn.commit().unwrap();
            if let Some(wrote) = wrote.take() {
                std::fs::write(wrote, b"wrote").unwrap();
            }
        }
        if rng.below(25) == 0 {
            // Retention: drop the older half (spec §10.3: oldest lines go first).
            let size = store.output_size(source).unwrap();
            let mut txn = store.begin().unwrap();
            txn.remove_output(source, size.first_line.max(size.lines / 2)).unwrap();
            txn.commit().unwrap();
        }
    }
}

#[test]
fn killing_an_output_writer_keeps_lines_index_and_acknowledgements_consistent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    {
        let mut store = Store::open(&root)?;
        for i in 0..3 {
            let mut nb = notebook(&mut store);
            start_run(&mut store, &mut nb, &format!("job {i}"));
        }
    }
    let seed = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64 | 1;
    println!("seed {seed}");
    let mut rng = XorShift(seed);

    let (mut orphans, mut temps, mut most_lines) = (0, 0, 0);
    let mut first_lines: BTreeMap<u64, u64> = BTreeMap::new();
    for round in 0..ROUNDS {
        let ready = dir.path().join(format!("ready-out-{round}"));
        let wrote = dir.path().join(format!("wrote-out-{round}"));
        let mut child = spawn_helper(
            "helper_kill_output_writer",
            &[(ROOT_ENV, &root), (READY_ENV, &ready), (WROTE_ENV, &wrote)],
            seed.wrapping_add(round),
        )?;
        kill_at_random(&mut child, (&ready, &wrote), &mut rng, KillAt::of_round(round), round)?;
        drop(child);

        if round % 2 == 1 {
            // Exactly as the kill left it: no row without its chunk.
            assert_no_row_without_its_chunk(&root);
        }
        let store = Store::open(&root)
            .with_context(|| format!("round {round}: the store must open after a kill"))?;
        let recovery = store.recovery().clone();
        ensure!(recovery.chunks_missing == 0, "round {round}: {recovery:?}");
        orphans += recovery.chunk_orphans_removed;
        temps += recovery.temps_removed;
        for (index, source, kernel) in running_streams(&store) {
            let size = store.output_size(source)?;
            ensure!(
                store.acked_seq(kernel)? == size.lines,
                "round {round}: stream {index}: the acknowledgement and the lines disagree"
            );
            let previous = first_lines.insert(index, size.first_line).unwrap_or(0);
            ensure!(size.first_line >= previous, "round {round}: removed lines came back");
            let read = store.read_lines(source, 0..size.lines)?;
            ensure!(read.first == size.first_line, "round {round}: stream {index}");
            let expected: Vec<LogicalLine> =
                (size.first_line..size.lines).map(|i| line(index, i)).collect();
            ensure!(read.lines == expected, "round {round}: stream {index} reads back wrong");
            most_lines = most_lines.max(size.lines);
        }
        let clean = recovery.leftover == 0;
        drop(store);
        if clean {
            assert_chunk_files_match_rows(&root);
        } else {
            assert_no_row_without_its_chunk(&root);
        }
    }
    println!(
        "{ROUNDS} kills: up to {most_lines} lines per stream; collected {orphans} orphan chunks \
         and {temps} temp files"
    );
    ensure!(most_lines > 0, "the writers never published anything, so nothing was tested");
    Ok(())
}

// --- one owner -----------------------------------------------------------------------------

/// Not a test of its own: the body of the child process that
/// `a_store_open_in_another_process_is_refused` starts. Exits with [`PROBE_BUSY`] when the
/// store is in use, 0 when it opened.
#[test]
fn helper_open_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV) else { return };
    match Store::open(Path::new(&root)) {
        Ok(_) => std::process::exit(0),
        Err(StoreError::Busy { .. }) => std::process::exit(PROBE_BUSY),
        Err(err) => panic!("unexpected: {err}"),
    }
}

fn probe(root: &Path) -> Result<i32> {
    let mut child = spawn_helper("helper_open_probe", &[(PROBE_ENV, root)], 0)?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.0.try_wait()? {
            return status.code().context("the probe has no exit code");
        }
        ensure!(started.elapsed() < Duration::from_secs(60), "the probe did not finish");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_store_open_in_another_process_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let store = Store::open(&root)?;
    ensure!(probe(&root)? == PROBE_BUSY, "a second process must be refused while one owns it");
    drop(store);
    ensure!(probe(&root)? == 0, "the store opens once its owner has closed it");
    let _reopened = Store::open(&root)?;
    Ok(())
}

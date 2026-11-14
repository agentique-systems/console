//! Kill during writes (spec §14.1 "Storage: ... kill -9 during writes (no dangling
//! references)"; required test 9).
//!
//! A child process opens the store and writes and deletes blobs in a loop. The parent kills
//! it at a random moment, twenty times over, on the same store. After every kill the store
//! must open, and every row must have a file with the recorded size and hash.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use common::{assert_files_match_rows, assert_no_dangling_rows, db_path};
use console_store::{BlobId, Store};

const ROOT_ENV: &str = "CONSOLE_STORE_KILL_ROOT";
const SEED_ENV: &str = "CONSOLE_STORE_KILL_SEED";
const READY_ENV: &str = "CONSOLE_STORE_KILL_READY";
const ROUNDS: u64 = 20;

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

/// Not a test of its own: this is the body of the child process that
/// `killing_a_writer_never_leaves_a_row_without_its_file` starts. Run normally it returns at
/// once.
#[test]
fn helper_kill_writer() {
    let Some(root) = std::env::var_os(ROOT_ENV) else { return };
    let seed: u64 = std::env::var(SEED_ENV).unwrap().parse().unwrap();
    let ready = PathBuf::from(std::env::var_os(READY_ENV).unwrap());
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
            // Mostly small blobs, with a 256 KiB one now and then (the flush size of
            // spec §10.2).
            let len = if rng.below(8) == 0 { 256 * 1024 } else { 1 + rng.below(64 * 1024) };
            written.push(store.put_blob(&rng.bytes(len as usize)).unwrap());
        }
    }
}

fn spawn_writer(root: &Path, ready: &Path, seed: u64) -> Result<KillOnDrop> {
    let child = Command::new(std::env::current_exe()?)
        .args(["--exact", "helper_kill_writer", "--nocapture", "--test-threads", "1"])
        .env(ROOT_ENV, root)
        .env(SEED_ENV, seed.to_string())
        .env(READY_ENV, ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // Inherited, so that a panic in the writer shows up in this test's output.
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting the writer process")?;
    Ok(KillOnDrop(child))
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
        let mut child = spawn_writer(&root, &ready, seed.wrapping_add(round))?;

        // Every fourth round the kill lands during start-up: process start, `Store::open`,
        // migration, orphan collection. Otherwise it lands in the write loop.
        let during_startup = round % 4 == 3;
        let delay = if during_startup {
            Duration::from_micros(rng.below(80_000))
        } else {
            let started = Instant::now();
            while !ready.exists() {
                ensure!(child.0.try_wait()?.is_none(), "round {round}: the writer exited");
                ensure!(started.elapsed() < Duration::from_secs(30), "round {round}: no start");
                thread::sleep(Duration::from_millis(1));
            }
            Duration::from_micros(rng.below(120_000))
        };
        thread::sleep(delay);
        // A writer that stopped by itself hit an error; its panic message is on stderr.
        ensure!(child.0.try_wait()?.is_none(), "round {round}: the writer died by itself");
        child.0.kill().context("killing the writer")?;
        let status = child.0.wait()?;
        ensure!(!status.success(), "round {round}: the writer was not killed: {status}");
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
